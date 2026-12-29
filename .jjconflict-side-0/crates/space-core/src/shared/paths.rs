//! Three-way merge of the files in `artifacts/` and `shared/`.

use super::{fit, since, Agreed, Bases, Since};
use crate::{
    limits::FILE_NAME_BYTES_MAX,
    model::{InodeEntry, InodePayload, IrohEndpointId},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

/// Mode of a directory that no side has, but that a conflict copy needs.
const NEW_DIR_MODE: u32 = 0o755;

/// A file, symbolic link or directory by its path in the shared area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum SharedEntry {
    /// A directory. Its content has entries of its own.
    Dir {
        /// POSIX mode bits.
        mode: u32,
    },
    /// Anything else.
    File {
        /// The content. Equal files have equal payloads.
        payload: InodePayload,
        /// POSIX mode bits.
        mode: u32,
        /// Size in bytes.
        size: u64,
        /// Modification time in nanoseconds since the Unix epoch.
        mtime_ns: u64,
    },
}

impl From<&InodeEntry> for SharedEntry {
    fn from(entry: &InodeEntry) -> Self {
        match &entry.payload {
            InodePayload::Dir { .. } => Self::Dir { mode: entry.mode },
            payload => Self::File {
                payload: payload.clone(),
                mode: entry.mode,
                size: entry.size,
                mtime_ns: entry.mtime_ns,
            },
        }
    }
}

impl SharedEntry {
    pub(super) const fn is_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }

    /// Whether both are the same apart from mode and time.
    fn has_content_of(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Dir { .. }, Self::Dir { .. }) => true,
            (Self::File { payload: a, .. }, Self::File { payload: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// Entries by path. Every directory on the way to an entry has an entry itself.
pub(super) type Tree = BTreeMap<String, SharedEntry>;

/// The three states of a merge.
#[derive(Debug, Clone, Copy)]
pub struct PathMergeInput<'a> {
    /// This host, whose short name ends the names of its conflict copies.
    pub endpoint: &'a IrohEndpointId,
    /// Bases of the paths. Empty after [`super::SliceBases::repair`].
    pub bases: &'a Bases<String, SharedEntry>,
    /// Every finished file of this host, and every directory.
    pub local: &'a BTreeMap<String, SharedEntry>,
    /// Every entry in the store.
    pub stored: &'a BTreeMap<String, SharedEntry>,
}

/// One change to a local path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    /// The path.
    pub path: String,
    /// Its entry when the merge was made.
    pub from: Option<SharedEntry>,
    /// Its new entry.
    pub to: Option<SharedEntry>,
    /// The store has `to` already. Otherwise it does once the merge is published. Call
    /// [`Bases::applied`] only if it does.
    pub is_stored: bool,
}

/// Result of [`merge_paths`].
///
/// A host that cannot publish makes all changes as well. What [`PathMerge::stored`] has and the
/// store lacks is its contribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMerge {
    /// What the store should hold.
    pub stored: BTreeMap<String, SharedEntry>,
    /// What this host has to change. Make the changes in this order and stop at the first that
    /// fails, because a conflict copy must exist before its original is replaced.
    pub changes: Vec<PathChange>,
    /// Local files that lose their path, with the path that they get.
    pub conflicts: BTreeMap<String, String>,
    /// What to pass to [`Bases::sending`] and [`Bases::record`].
    pub agreed: Agreed<String, SharedEntry>,
    publishes: bool,
}

impl PathMerge {
    /// Whether [`PathMerge::stored`] differs from what the store holds.
    #[must_use]
    pub const fn publishes(&self) -> bool {
        self.publishes
    }
}

/// Merge files path by path.
///
/// A local change stands if the store still has what this host saw last. New content also stands if
/// the store has nothing any more. Otherwise the stored version keeps the path, and different
/// local content moves to `<name>.conflict-<endpoint_short>`.
#[must_use]
pub fn merge_paths(input: &PathMergeInput<'_>) -> PathMerge {
    debug_assert!(is_tree(input.local) && is_tree(input.stored));
    let mut result = input.stored.clone();
    let displaced = unite(input, &mut result);
    let mut conflicts = BTreeMap::new();
    for (path, entry) in displaced {
        let copy = conflict_path(input, &result, path, entry);
        result.entry(copy.clone()).or_insert_with(|| entry.clone());
        conflicts.insert(path.clone(), copy);
    }
    add_parents(input, &mut result);
    let merge = PathMerge {
        changes: changes(input, &result, &conflicts),
        agreed: agreed(input, &result),
        publishes: result != *input.stored,
        stored: result,
        conflicts,
    };
    assert!(is_tree(&merge.stored), "every entry has its directories");
    assert!(merge
        .conflicts
        .values()
        .all(|copy| merge.stored.contains_key(copy)));
    merge
}

/// Put every local change that stands into `result`, and return the files that lose their path.
fn unite<'a>(input: &PathMergeInput<'a>, result: &mut Tree) -> Vec<(&'a String, &'a SharedEntry)> {
    let PathMergeInput {
        bases,
        local,
        stored,
        ..
    } = *input;
    let names: BTreeSet<&String> = local.keys().chain(stored.keys()).collect();
    let (mut own, mut displaced) = (Vec::new(), Vec::new());
    for path in names {
        let (here, there) = (local.get(path), stored.get(path));
        let is_own = match (since(bases.get(path, there), here, there), here, there) {
            (Since::Here, _, _) => true,
            // Another mode or time is nothing to keep of a file that another host has moved away.
            (Since::Both, Some(here), None) => {
                let base = bases.get(path, None);
                !base.is_some_and(|base| base.has_content_of(here))
            }
            (Since::Both, Some(here), Some(there)) => {
                if !here.has_content_of(there) {
                    displaced.push((path, here));
                }
                false
            }
            _ => false,
        };
        if is_own {
            own.push((path, here));
        }
    }
    // Deletions first: a directory may have become a file.
    for (path, _) in own.iter().filter(|(_, entry)| entry.is_none()) {
        result.remove(*path);
    }
    for (path, entry) in own {
        let Some(entry) = entry else { continue };
        let is_covered = !entry.is_dir() && has_children(result, path);
        if is_covered || blocked_at(result, path).is_some() {
            displaced.push((path, entry));
        } else {
            result.insert(path.clone(), entry.clone());
        }
    }
    // A directory has no content of its own to keep.
    displaced.retain(|(_, entry)| !entry.is_dir());
    displaced
}

pub(super) fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

pub(super) fn has_children(tree: &Tree, path: &str) -> bool {
    let dir = format!("{path}/");
    let next = tree
        .range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded))
        .next();
    next.is_some_and(|(other, _)| other.starts_with(&dir))
}

/// The first directory of `path` that is something else in `tree`.
pub(super) fn blocked_at<'p>(tree: &Tree, path: &'p str) -> Option<&'p str> {
    parents(path).find(|dir| tree.get(*dir).is_some_and(|entry| !entry.is_dir()))
}

pub(super) fn is_tree(tree: &Tree) -> bool {
    let is_dir = |dir: &str| tree.get(dir).is_some_and(SharedEntry::is_dir);
    tree.keys().all(|path| parents(path).all(is_dir))
}

/// Name number `number`, from 1, of a conflict copy of the file at `path` on the host `endpoint`.
///
/// A conflict copy that conflicts again gets the next number instead of another ending.
#[must_use]
pub fn conflict_name(path: &str, endpoint: &IrohEndpointId, number: usize) -> String {
    let (dir, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(dir, name)| (dir, name));
    let suffix = format!(".conflict-{}", endpoint.short_hex());
    let is_number = |text: &str| {
        text.is_empty()
            || text
                .strip_prefix('-')
                .is_some_and(|text| text.parse::<usize>().is_ok())
    };
    let numbered = name
        .rsplit_once(&suffix)
        .filter(|(_, number)| is_number(number));
    let stem = numbered.map_or(name, |(stem, _)| stem);
    let ending = if number <= 1 {
        suffix
    } else {
        format!("{suffix}-{number}")
    };
    let name = fit(stem, &ending, FILE_NAME_BYTES_MAX);
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// A path for the displaced file that hides no other one. If a stored file has the place of one of
/// its directories, that directory gets the new name.
fn conflict_path(
    input: &PathMergeInput<'_>,
    result: &Tree,
    path: &str,
    entry: &SharedEntry,
) -> String {
    let (renamed, rest) = path.split_at(blocked_at(result, path).map_or(path.len(), str::len));
    let is_free = |copy: &String| {
        let holds = |tree: &Tree| tree.get(copy).map(|other| other.has_content_of(entry));
        let is_blocked = [result, input.local]
            .into_iter()
            .any(|tree| blocked_at(tree, copy).is_some() || has_children(tree, copy));
        !is_blocked && holds(result) != Some(false) && holds(input.local) != Some(false)
    };
    let candidate =
        |number: usize| format!("{}{rest}", conflict_name(renamed, input.endpoint, number));
    // Each number is refused only because of an entry that exists, so one of them is free.
    let last = result.len() + input.local.len() + 1;
    let free = (1..=last).map(candidate).find(is_free);
    free.unwrap_or_else(|| candidate(last + 1))
}

/// A directory that one side removed comes back if the other side has put something into it.
fn add_parents(input: &PathMergeInput<'_>, result: &mut Tree) {
    let mut missing = BTreeMap::new();
    for path in result.keys() {
        for dir in parents(path).filter(|dir| !result.contains_key(*dir)) {
            let known = input.stored.get(dir).or_else(|| input.local.get(dir));
            let known = known.filter(|entry| entry.is_dir()).cloned();
            let entry = known.unwrap_or(SharedEntry::Dir { mode: NEW_DIR_MODE });
            missing.insert(dir.to_owned(), entry);
        }
    }
    result.append(&mut missing);
}

/// Conflict copies first, then deletions from the inside, then the rest from the outside.
fn changes(
    input: &PathMergeInput<'_>,
    result: &Tree,
    conflicts: &BTreeMap<String, String>,
) -> Vec<PathChange> {
    let mut copies: BTreeSet<&str> = conflicts.values().map(String::as_str).collect();
    copies.extend(conflicts.values().flat_map(|copy| parents(copy)));
    let names: BTreeSet<&String> = input.local.keys().chain(result.keys()).collect();
    let differ = names
        .into_iter()
        .filter(|path| input.local.get(*path) != result.get(*path));
    let (mut first, mut removed, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for path in differ {
        let change = PathChange {
            path: path.clone(),
            from: input.local.get(path).cloned(),
            to: result.get(path).cloned(),
            is_stored: result.get(path) == input.stored.get(path),
        };
        if change.from.is_none() && copies.contains(path.as_str()) {
            first.push(change);
        } else if change.to.is_none() {
            removed.push(change);
        } else {
            rest.push(change);
        }
    }
    removed.reverse();
    first.append(&mut removed);
    first.append(&mut rest);
    first
}

fn agreed(input: &PathMergeInput<'_>, result: &Tree) -> Agreed<String, SharedEntry> {
    let PathMergeInput {
        bases,
        local,
        stored,
        ..
    } = *input;
    let known = bases.names().chain(local.keys()).chain(stored.keys());
    let names: BTreeSet<&String> = known.chain(result.keys()).collect();
    let mut agreed = Agreed::new();
    for path in names {
        let value = result.get(path);
        if !bases.is_settled(path, value) && local.get(path) == value {
            agreed.insert(path.clone(), (value.cloned(), value == stored.get(path)));
        }
    }
    agreed
}

#[cfg(test)]
mod tests;

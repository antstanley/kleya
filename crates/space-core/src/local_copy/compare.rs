//! What a listing of the disk has that the store has not, and the reverse.

use super::{
    disk::ancestors, rules::is_lock_name, CopyProblem, CopyProblemReason, DiskKind, DiskState,
    Found, Listing, Noted, NotedFiles, Part, TreeRules,
};
use crate::{
    error::{Result, SpaceError},
    limits::FILE_BYTES_MAX,
};
use std::collections::{BTreeMap, BTreeSet};

/// Who waits for a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassPurpose {
    /// Nobody.
    Background,
    /// A command or a lease, which relies on everything that was written before.
    Awaited,
}

/// A file on the disk that the store has to take over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Path relative to the tree.
    pub path: String,
    /// Its attributes in the listing.
    pub state: DiskState,
}

impl Change {
    /// Whether the name stood for another file than the listed one when it was `read`. That one is
    /// stored under the name. The listed file may have been renamed and is not stored, so it
    /// belongs to [`super::Proof::unstored`], and after the first listing the pass lists again.
    #[must_use]
    pub const fn was_replaced(&self, read: &DiskState) -> bool {
        self.state.ino != read.ino
    }
}

/// What a pass has to do for the files of a tree, apart from the [state of Git](Part::GitState).
/// Every list has parents before what is below them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// New and changed files that can be stored at once.
    pub changed: Vec<Change>,
    /// Files without a visible change that have to be read once more, because someone waits and
    /// they are not settled.
    pub unsettled: Vec<Change>,
    /// Directories that are something else now, and the reverse. See [`super::Proof`].
    pub turned: Vec<Change>,
    /// What the store cannot take yet: names below one in `turned`, before that has turned, and
    /// names below a directory that the store gets only with the [state of Git](Part::GitState),
    /// such as submodules of a new worktree.
    pub below_turned: Vec<Change>,
    /// Noted names that the disk lacks. One listing proves nothing: see [`super::Proof`].
    pub gone: Vec<String>,
    /// Files that are not stored, and why.
    pub problems: Vec<CopyProblem>,
    /// Inode numbers of files that exist and cannot be stored.
    pub(super) unstorable: BTreeSet<u64>,
    /// Files in places of which the store takes nothing, by inode number. If one was moved there,
    /// the store keeps its former name. Programs such as `jj` make many of them, so one that only
    /// has the number of a file that is gone must not count.
    pub(super) elsewhere: BTreeMap<u64, DiskState>,
    /// Whether an unstorable file is among the objects of Git. It can be a pack that has replaced
    /// others.
    pub(super) lacks_object: bool,
    /// Inode numbers of everything in the listing.
    seen: BTreeSet<u64>,
    /// Whether a noted file has lost its name to another one, and is not seen elsewhere.
    is_file_missing: bool,
}

impl Comparison {
    /// Whether the tree has to be listed once more before the pass may end. A file that was
    /// renamed during the listing may have been in none of the places where it was looked for.
    #[must_use]
    pub fn needs_second_listing(&self) -> bool {
        let has_turned = !self.turned.is_empty() || !self.below_turned.is_empty();
        self.is_file_missing || !self.gone.is_empty() || has_turned
    }

    /// Whether the listing has a file with this inode number, under any name. One that kept
    /// changing after the first listing, and that the second does not have, was perhaps renamed. It
    /// belongs to [`super::Proof::unstored`].
    #[must_use]
    pub fn has_seen(&self, ino: u64) -> bool {
        self.seen.contains(&ino)
    }

    /// Add a file that exists and turned out not to be storable, for example because it could not
    /// be opened. The store keeps what it has under its former name.
    pub fn keep(&mut self, rules: TreeRules<'_>, change: &Change, reason: CopyProblemReason) {
        self.add_unstorable(&change.path, reason, Some(change.state.ino));
        self.seen.insert(change.state.ino);
        self.lacks_object |= rules.part(&change.path) == Part::Object;
    }

    /// Note files that are left out of the listing because the store takes nothing where they are.
    /// One of them may have been moved there, and then the store keeps its former name.
    pub fn keep_elsewhere(&mut self, files: impl IntoIterator<Item = Found>) {
        for found in files {
            self.add_elsewhere(&found);
            self.seen.extend(found.ino());
        }
    }

    /// Whether an object of Git exists and cannot be stored. A ref may need it.
    #[must_use]
    pub const fn lacks_object(&self) -> bool {
        self.lacks_object
    }
}

/// What a listed name means for the store.
enum Look<'a> {
    /// It can be stored.
    File(&'a DiskState),
    /// It is there and cannot be stored. The store keeps what it has at this path and below.
    Kept(CopyProblemReason, Option<u64>),
    /// It has no content, so the store does not have it.
    Nothing,
}

fn look(found: &Found) -> Look<'_> {
    match found {
        Found::Hidden { ino, reason } => Look::Kept(*reason, *ino),
        Found::Seen(state) if state.kind == DiskKind::Special => Look::Nothing,
        Found::Seen(state) if state.kind == DiskKind::File && state.size > FILE_BYTES_MAX => {
            Look::Kept(CopyProblemReason::TooLarge, Some(state.ino))
        }
        Found::Seen(state) => Look::File(state),
    }
}

/// Whether the store must keep `path` because of what is there, or above it.
fn is_kept(found: &Listing, path: &str) -> bool {
    let kept = |path: &str| matches!(found.get(path).map(look), Some(Look::Kept(..)));
    kept(path) || ancestors(path).any(kept)
}

/// Whether the disk has nothing at `path` that the store could have.
fn is_absent(found: &Listing, path: &str) -> bool {
    let there = matches!(found.get(path).map(look), Some(Look::File(_)));
    !there && !is_kept(found, path)
}

/// Compare a listing with what the store has noted.
///
/// Fails with `Validation` if the listing cannot be that of the whole tree. Then nothing may be
/// taken over from it.
pub fn compare(
    rules: TreeRules<'_>,
    noted: &NotedFiles,
    found: &Listing,
    purpose: PassPurpose,
) -> Result<Comparison> {
    check_whole(rules, found)?;
    let mut result = Comparison::default();
    let mut turned_dirs: BTreeSet<&str> = BTreeSet::new();
    for (path, entry) in found {
        let part = rules.part(path);
        let state = match (part, look(entry)) {
            (Part::Daemon, _) => {
                result.add_elsewhere(entry);
                continue;
            }
            // What programs move there is perhaps not stored in this pass.
            (Part::GitState, Look::Kept(..)) => {
                result.unstorable.extend(entry.ino());
                continue;
            }
            (Part::GitState, _) => continue,
            (Part::Skipped, _) => {
                if is_no_lock(rules, path, entry) {
                    result.add_unstorable(path, CopyProblemReason::UnsupportedName, entry.ino());
                }
                continue;
            }
            (Part::Foreign(reason), _) => {
                if !is_below_foreign(rules, found, path) {
                    result.add_problem(path, reason);
                }
                result.add_elsewhere(entry);
                continue;
            }
            (_, Look::Kept(reason, ino)) => {
                result.add_unstorable(path, reason, ino);
                result.lacks_object |= part == Part::Object;
                continue;
            }
            (_, Look::Nothing) => {
                result.add_problem(path, CopyProblemReason::NoContent);
                continue;
            }
            (_, Look::File(state)) => *state,
        };
        let change = Change {
            path: path.clone(),
            state,
        };
        let is_below_turned = ancestors(path).any(|dir| turned_dirs.contains(dir));
        if is_below_turned || waits_for_git(rules, noted, path) {
            result.below_turned.push(change);
        } else if turns(noted.get(path), &state) {
            turned_dirs.insert(path);
            result.turned.push(change);
        } else {
            result.add(noted.get(path), change, purpose);
        }
    }
    result.gone = gone(rules, noted, found);
    result.seen = found.values().filter_map(Found::ino).collect();
    let mut names = result.changed.iter();
    result.is_file_missing = names.any(|change| {
        let noted = noted.get(&change.path);
        noted.is_some_and(|noted| !result.seen.contains(&noted.state.ino))
    });
    Ok(result)
}

/// Whether the directory of `path` is foreign and in the listing. Then only that is named.
fn is_below_foreign(rules: TreeRules<'_>, found: &Listing, path: &str) -> bool {
    let above = ancestors(path).find(|dir| found.contains_key(*dir));
    above.is_some_and(|dir| matches!(rules.part(dir), Part::Foreign(_)))
}

/// The noted names that the listing lacks and this comparison is responsible for.
fn gone(rules: TreeRules<'_>, noted: &NotedFiles, found: &Listing) -> Vec<String> {
    let is_compared = |path: &str| matches!(rules.part(path), Part::File | Part::Object);
    // The state of Git goes before the submodules of its worktrees, and leaves their directories.
    let has_state = matches!(rules, TreeRules::Repository);
    let submodules = noted
        .keys()
        .filter(|path| has_state && rules.part(path) == Part::File);
    let holders: BTreeSet<&str> = submodules
        .flat_map(|path| ancestors(path))
        .filter(|dir| rules.part(dir) == Part::GitState)
        .collect();
    let is_gone = |path: &str| match rules.part(path) {
        Part::File | Part::Object => true,
        Part::GitState => holders.contains(path),
        // Nobody looks for it, but it cannot be there without the directory that led to it.
        Part::Skipped => ancestors(path).any(|dir| is_compared(dir) && !is_dir(found, dir)),
        Part::Daemon | Part::Foreign(_) => false,
    };
    let names = noted.keys().filter(|path| is_absent(found, path));
    names.filter(|path| is_gone(path)).cloned().collect()
}

fn is_dir(found: &Listing, path: &str) -> bool {
    matches!(found.get(path), Some(Found::Seen(state)) if state.kind.is_dir())
}

/// Whether a directory has the name of a lock of Git, such as a submodule can have. Locks are
/// files, so it has content that is not stored.
fn is_no_lock(rules: TreeRules<'_>, path: &str, found: &Found) -> bool {
    let is_repository = matches!(rules, TreeRules::Repository);
    let is_dir = matches!(found, Found::Seen(state) if state.kind.is_dir());
    let name = path.rsplit('/').next();
    let is_below_other = ancestors(path).any(|dir| rules.part(dir) == Part::Skipped);
    is_repository && is_dir && name.is_some_and(is_lock_name) && !is_below_other
}

/// Whether a directory above `path` comes to the store only with the state of Git, and is not
/// there yet.
fn waits_for_git(rules: TreeRules<'_>, noted: &NotedFiles, path: &str) -> bool {
    let is_noted = |dir: &str| noted.get(dir).is_some_and(|n| n.state.kind.is_dir());
    let is_missing = |dir: &str| rules.part(dir) == Part::GitState && !is_noted(dir);
    matches!(rules, TreeRules::Repository) && ancestors(path).any(is_missing)
}

impl Comparison {
    fn add_elsewhere(&mut self, found: &Found) {
        match found {
            Found::Seen(state) => drop(self.elsewhere.insert(state.ino, *state)),
            Found::Hidden { ino, .. } => self.unstorable.extend(*ino),
        }
    }

    fn add_unstorable(&mut self, path: &str, reason: CopyProblemReason, ino: Option<u64>) {
        self.add_problem(path, reason);
        self.unstorable.extend(ino);
    }

    fn add_problem(&mut self, path: &str, reason: CopyProblemReason) {
        let path = path.to_owned();
        self.problems.push(CopyProblem { path, reason });
    }

    fn add(&mut self, noted: Option<&Noted>, change: Change, purpose: PassPurpose) {
        let Some(noted) = noted else {
            self.changed.push(change);
            return;
        };
        assert_eq!(noted.state.kind.is_dir(), change.state.kind.is_dir());
        if noted.state.differs_from(&change.state) {
            self.changed.push(change);
        } else if has_to_be_reread(noted, purpose) {
            self.unsettled.push(change);
        }
    }
}

fn check_whole(rules: TreeRules<'_>, found: &Listing) -> Result<()> {
    let (dirs, files) = rules.needed();
    let is_hidden = |path: &str| matches!(found.get(path), Some(Found::Hidden { .. }));
    let is_there = matches!(rules, TreeRules::Workspace(_)) || is_dir(found, ".git");
    let has_dirs = dirs
        .iter()
        .all(|path| is_dir(found, path) || is_hidden(path));
    let has_files = files
        .iter()
        .all(|path| found.contains_key(*path) && !is_dir(found, path));
    if is_there && has_dirs && has_files {
        return Ok(());
    }
    Err(SpaceError::Validation {
        reason: "the repository of the local copy is not complete; nothing was taken over".into(),
    })
}

/// Whether a directory has become something else, or the reverse.
fn turns(noted: Option<&Noted>, now: &DiskState) -> bool {
    noted.is_some_and(|noted| noted.state.kind.is_dir() != now.kind.is_dir())
}

/// A program can write to a file through a mapping without changing its attributes, but only to a
/// regular file.
fn has_to_be_reread(noted: &Noted, purpose: PassPurpose) -> bool {
    let is_file = noted.state.kind == DiskKind::File;
    purpose == PassPurpose::Awaited && is_file && !noted.is_settled
}

/// How the state of Git in the store becomes that on the disk. All of it goes into one transaction,
/// first `remove` and then `store`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStateChange {
    /// Names that are gone, or have turned from a directory into a file or the reverse. What is
    /// below a directory comes before it. A directory below which the store has something else,
    /// such as submodules of a worktree, is not among them. [`super::Removals`] has it later.
    pub remove: Vec<String>,
    /// New and changed files, and those that have to be read once more. Parents come first.
    pub store: Vec<Change>,
    /// Files that are not stored, and why.
    pub problems: Vec<CopyProblem>,
}

/// Compare what two equal readings of the state of Git have found with what the store has noted.
///
/// The two readings are the proof that a name is gone. Fails with `Validation` if there is no
/// `HEAD`, without which Git does not take the directory for a repository.
pub fn git_state_change(
    noted: &NotedFiles,
    found: &Listing,
    purpose: PassPurpose,
) -> Result<GitStateChange> {
    let rules = TreeRules::Repository;
    let head = found.get(".git/HEAD");
    if !matches!(head, Some(Found::Seen(state)) if !state.kind.is_dir()) {
        return Err(SpaceError::Validation {
            reason: "the repository of the local copy has no HEAD; nothing was taken over".into(),
        });
    }
    let is_state = |path: &str| rules.part(path) == Part::GitState;
    let mut result = GitStateChange::default();
    let (removed, blocked) = removed_state(noted, found);
    for (path, found) in found.iter().filter(|(path, _)| is_state(path)) {
        if blocked.contains(path.as_str()) {
            result.problems.push(CopyProblem {
                path: path.clone(),
                reason: CopyProblemReason::Changing,
            });
            continue;
        }
        let state = match look(found) {
            Look::File(state) => *state,
            Look::Kept(reason, _) => {
                let path = path.clone();
                result.problems.push(CopyProblem { path, reason });
                continue;
            }
            Look::Nothing => {
                let (path, reason) = (path.clone(), CopyProblemReason::NoContent);
                result.problems.push(CopyProblem { path, reason });
                continue;
            }
        };
        let known = noted.get(path).filter(|_| !removed.contains(path.as_str()));
        let has_changed = known.is_none_or(|noted| {
            noted.state.differs_from(&state) || has_to_be_reread(noted, purpose)
        });
        if has_changed {
            let path = path.clone();
            result.store.push(Change { path, state });
        }
    }
    result.remove = removed.into_iter().rev().map(str::to_owned).collect();
    Ok(result)
}

/// The names that leave the state of Git, and the directories that would, but still have something
/// below them that is not part of it.
fn removed_state<'a>(
    noted: &'a NotedFiles,
    found: &Listing,
) -> (BTreeSet<&'a str>, BTreeSet<&'a str>) {
    let rules = TreeRules::Repository;
    let (mut removed, mut held) = (BTreeSet::new(), BTreeSet::new());
    for (path, noted) in noted {
        let is_removed = match rules.part(path) {
            Part::GitState => match found.get(path).map(look) {
                Some(Look::File(state)) => turns(Some(noted), state),
                _ => is_absent(found, path),
            },
            // It goes with its directory, which comes before it.
            Part::Skipped => ancestors(path).any(|dir| removed.contains(dir)),
            _ => false,
        };
        if is_removed {
            removed.insert(path.as_str());
        } else {
            held.extend(ancestors(path).filter(|dir| removed.contains(dir)));
        }
    }
    removed.retain(|path| !held.contains(path));
    assert!(removed.is_disjoint(&held));
    (removed, held)
}

#[cfg(test)]
mod tests;

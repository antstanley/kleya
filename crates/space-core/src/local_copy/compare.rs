//! What a listing of the disk has that the store has not, and the reverse.

use super::{
    disk::ancestors, CopyProblem, CopyProblemReason, DiskKind, DiskState, Found, Listing, Noted,
    NotedFiles, Part, TreeRules,
};
use crate::{
    error::{Result, SpaceError},
    limits::FILE_BYTES_MAX,
};
use std::collections::BTreeSet;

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
    /// What is below a name in `turned`, which the store cannot take before that name has turned.
    pub below_turned: Vec<Change>,
    /// Noted names that the disk lacks. One listing proves nothing: see [`super::Proof`].
    pub gone: Vec<String>,
    /// Files that are not stored, and why.
    pub problems: Vec<CopyProblem>,
    /// Inode numbers of files that exist and cannot be stored.
    pub(super) unstorable: BTreeSet<u64>,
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
        self.is_file_missing || !self.gone.is_empty() || !self.turned.is_empty()
    }

    /// Whether the listing has a file with this inode number, under any name. One that kept
    /// changing after the first listing, and that the second does not have, was perhaps renamed. It
    /// belongs to [`super::Proof::unstored`].
    #[must_use]
    pub fn has_seen(&self, ino: u64) -> bool {
        self.seen.contains(&ino)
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
    for (path, found) in found {
        let state = match (rules.part(path), look(found)) {
            (Part::GitState | Part::Daemon | Part::Skipped, _) => continue,
            (Part::Foreign(reason), _) => {
                result.add_problem(path, reason);
                continue;
            }
            (_, Look::Kept(reason, ino)) => {
                result.add_problem(path, reason);
                result.unstorable.extend(ino);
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
        if ancestors(path).any(|dir| turned_dirs.contains(dir)) {
            result.below_turned.push(change);
        } else if turns(noted.get(path), &state) {
            turned_dirs.insert(path);
            result.turned.push(change);
        } else {
            result.add(noted.get(path), change, purpose);
        }
    }
    let is_compared = |path: &str| matches!(rules.part(path), Part::File | Part::Object);
    let gone = noted.keys().filter(|path| is_compared(path));
    result.gone = gone
        .filter(|path| is_absent(found, path))
        .cloned()
        .collect();
    result.seen = inodes(found);
    let mut names = result.changed.iter();
    result.is_file_missing = names.any(|change| {
        let noted = noted.get(&change.path);
        noted.is_some_and(|noted| !result.seen.contains(&noted.state.ino))
    });
    Ok(result)
}

impl Comparison {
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
    if rules.is_whole(|path| matches!(found.get(path), Some(Found::Seen(s)) if s.kind.is_dir())) {
        return Ok(());
    }
    Err(SpaceError::Validation {
        reason: "the repository of the local copy is not there; nothing was taken over".into(),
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

/// Inode numbers of everything in a listing.
fn inodes(found: &Listing) -> BTreeSet<u64> {
    let ino = |found: &Found| match found {
        Found::Seen(state) => Some(state.ino),
        Found::Hidden { ino, .. } => *ino,
    };
    found.values().filter_map(ino).collect()
}

/// How the state of Git in the store becomes that on the disk. All of it goes into one transaction,
/// first `remove` and then `store`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStateChange {
    /// Names that are gone, or have turned from a directory into a file or the reverse. What is
    /// below a directory comes before it.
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
    if !matches!(found.get(".git/HEAD"), Some(Found::Seen(_))) {
        return Err(SpaceError::Validation {
            reason: "the repository of the local copy has no HEAD; nothing was taken over".into(),
        });
    }
    let is_state = |path: &str| rules.part(path) == Part::GitState;
    let mut result = GitStateChange::default();
    let mut removed = BTreeSet::new();
    for (path, noted) in noted.iter().filter(|(path, _)| is_state(path)) {
        let turned = match found.get(path).map(look) {
            Some(Look::File(state)) => turns(Some(noted), state),
            _ => is_absent(found, path),
        };
        if turned {
            removed.insert(path.as_str());
        }
    }
    for (path, found) in found.iter().filter(|(path, _)| is_state(path)) {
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

#[cfg(test)]
mod tests;

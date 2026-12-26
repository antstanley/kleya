//! What two listings together prove.
//!
//! The content of a name that is gone may be on the disk under another one, after a rename, a copy
//! or a `git repack`. So names go only from a store that has everything new the pass has seen. As
//! long as one new file waits, none is given up. A file that can never be stored does not hold up
//! the others for ever: it keeps only its own former name, which its inode number tells.

use super::{disk::ancestors, Change, Comparison, NotedFiles, Part, TreeRules};
use std::collections::BTreeSet;

/// The two comparisons of a pass for one tree, and what became of the second.
#[derive(Debug, Clone, Copy)]
pub struct Proof<'a> {
    /// What the store has noted now.
    pub noted: &'a NotedFiles,
    /// Comparison with the first listing.
    pub first: &'a Comparison,
    /// Comparison with the second listing.
    pub second: &'a Comparison,
    /// Files of the second listing that could not be stored, because they have changed, or were
    /// gone or [replaced](Change::was_replaced) when they were to be read. For those of the first,
    /// see [`Comparison::has_seen`].
    pub unstored: &'a [Change],
}

/// New and changed files of the second listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmedChanges {
    /// Store these.
    pub store: Vec<Change>,
    /// Files that wait for the next pass, as in [`ConfirmedDirs`].
    pub deferred: Vec<Change>,
}

/// Files that have become directories in both listings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmedDirs {
    /// Replace each by a directory in one transaction.
    pub into_dirs: Vec<Change>,
    /// Then store what is below them.
    pub below: Vec<Change>,
    /// Files that wait for the next pass. Add them to [`Proof::unstored`]. The status names them as
    /// [`super::CopyProblemReason::Changing`].
    pub deferred: Vec<Change>,
}

/// A directory that has become a file or a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntoFile {
    /// What it is now.
    pub change: Change,
    /// The names below it that the store has, those further down first. They go in the same
    /// transaction.
    pub removed: Vec<String>,
}

/// The last changes of a pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removals {
    /// Directories to exchange, each in one transaction.
    pub into_files: Vec<IntoFile>,
    /// Then the names to remove. What is below a directory comes before it, and objects of Git
    /// come last.
    pub remove: Vec<String>,
    /// Files that wait for the next pass, as in [`ConfirmedDirs`].
    pub deferred: Vec<Change>,
}

impl<'a> Proof<'a> {
    /// Find the changed files of the second listing that may take their names. Call it first, before
    /// any of them is stored.
    ///
    /// A new file must not take the name of one that the first listing still had and the second has
    /// not. That one may have been renamed during the second listing, which can miss it then, and
    /// the store has it only under this name.
    #[must_use]
    pub fn confirm_changes(&self) -> ConfirmedChanges {
        let is_proven = |change: &&Change| {
            let noted = self.noted.get(&change.path).map(|noted| noted.state.ino);
            noted.is_none_or(|ino| self.second.has_seen(ino) || !self.first.has_seen(ino))
        };
        let changed = self.second.changed.iter().cloned();
        let (store, deferred): (Vec<_>, Vec<_>) = changed.partition(|change| is_proven(&change));
        assert_eq!(store.len() + deferred.len(), self.second.changed.len());
        ConfirmedChanges { store, deferred }
    }

    /// Find the files that have become directories in both listings. Call it when everything else
    /// that is new in the second listing is stored, as far as possible.
    #[must_use]
    pub fn confirm_dirs(&self) -> ConfirmedDirs {
        let (before, kept, waits) = (paths_of(&self.first.turned), self.kept(), self.waits());
        let mut confirmed = ConfirmedDirs::default();
        let mut turned = BTreeSet::new();
        for change in self.second.turned.iter().filter(|c| c.state.kind.is_dir()) {
            let path = change.path.as_str();
            if !waits && before.contains(path) && !self.is_kept(&kept, path) {
                turned.insert(path);
                confirmed.into_dirs.push(change.clone());
            } else {
                confirmed.deferred.push(change.clone());
            }
        }
        // These could not be stored after the first listing, and have left it since.
        let first = self.first.turned.iter().chain(&self.first.below_turned);
        let left = first.filter(|change| !self.second.has_seen(change.state.ino));
        confirmed.deferred.extend(left.cloned());
        for change in &self.second.below_turned {
            if ancestors(&change.path).any(|dir| turned.contains(dir)) {
                confirmed.below.push(change.clone());
            } else {
                confirmed.deferred.push(change.clone());
            }
        }
        assert!(confirmed.into_dirs.len() <= self.second.turned.len());
        assert!(confirmed.below.len() <= self.second.below_turned.len());
        confirmed
    }

    /// Find the names that both listings lack. Call it last, and only after the content of the
    /// files that directories have become was read.
    ///
    /// `refs_are_stored` is [`super::PassOrder::may_remove_objects`]: without that, the refs in the
    /// store may still need an object that is gone.
    #[must_use]
    pub fn confirm_removals(&self, rules: TreeRules<'_>, refs_are_stored: bool) -> Removals {
        let into_files: Vec<&Change> = {
            let turned = self.second.turned.iter();
            turned
                .filter(|change| !change.state.kind.is_dir())
                .collect()
        };
        let wait = || Removals {
            deferred: into_files.iter().copied().cloned().collect(),
            ..Removals::default()
        };
        if self.waits() {
            return wait();
        }
        let gone = self.gone(rules, refs_are_stored);
        let before = paths_of(&self.first.turned);
        let mut result = Removals::default();
        for change in &into_files {
            let below: Vec<&str> = names_below(self.noted, &change.path).collect();
            let is_proven = before.contains(change.path.as_str())
                && below.iter().all(|path| gone.contains(path));
            if !is_proven {
                // It is a new file that waits, and may be what another name has lost.
                return wait();
            }
            result.into_files.push(IntoFile {
                change: (*change).clone(),
                removed: below.into_iter().rev().map(str::to_owned).collect(),
            });
        }
        result.remove = in_order(rules, &gone, &result.into_files);
        assert!(result.remove.len() <= gone.len());
        result
    }

    /// Whether the store lacks a file that is new under its name. One that the store has noted
    /// under this name is only out of date there.
    fn waits(&self) -> bool {
        self.unstored.iter().any(|change| {
            let noted = self.noted.get(&change.path);
            noted.is_none_or(|noted| noted.state.ino != change.state.ino)
        })
    }

    /// Inode numbers of the files that cannot be stored at all.
    fn kept(&self) -> BTreeSet<u64> {
        &self.first.unstorable | &self.second.unstorable
    }

    /// Whether the file noted at `path`, or a directory that led to it, is one of `kept`. A
    /// directory that was renamed and cannot be read hides the files that moved with it.
    fn is_kept(&self, kept: &BTreeSet<u64>, path: &str) -> bool {
        let mut names = std::iter::once(path).chain(ancestors(path));
        names.any(|name| {
            let noted = self.noted.get(name);
            noted.is_some_and(|noted| kept.contains(&noted.state.ino))
        })
    }

    fn gone(&self, rules: TreeRules<'_>, refs_are_stored: bool) -> BTreeSet<&'a str> {
        let (kept, second) = (self.kept(), self.second);
        let before: BTreeSet<&str> = self.first.gone.iter().map(String::as_str).collect();
        let both = second.gone.iter().map(String::as_str).filter(|path| {
            let is_object = rules.part(path) == Part::Object;
            before.contains(path)
                && self.noted.contains_key(*path)
                && !self.is_kept(&kept, path)
                && (refs_are_stored || !is_object)
        });
        let mut gone: BTreeSet<&str> = both.collect();
        // A directory stays with any name below it. That comes after it, so before it here.
        let all: Vec<&str> = gone.iter().rev().copied().collect();
        for path in all {
            if names_below(self.noted, path).any(|name| !gone.contains(name)) {
                gone.remove(path);
            }
        }
        gone
    }
}

fn paths_of(changes: &[Change]) -> BTreeSet<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

/// The noted names below the directory `path`, in order.
fn names_below<'a>(noted: &'a NotedFiles, path: &str) -> impl Iterator<Item = &'a str> {
    let prefix = format!("{path}/");
    let from = noted.range(prefix.clone()..);
    let names = from.map(|(name, _)| name.as_str());
    names.take_while(move |name| name.starts_with(&prefix))
}

fn in_order(rules: TreeRules<'_>, gone: &BTreeSet<&str>, exchanged: &[IntoFile]) -> Vec<String> {
    let exchanged: BTreeSet<&str> = exchanged.iter().map(|e| e.change.path.as_str()).collect();
    let is_left = |path: &&&str| !ancestors(path).any(|dir| exchanged.contains(dir));
    let left = gone.iter().rev().filter(is_left);
    let (objects, mut names): (Vec<&str>, Vec<&str>) =
        left.partition(|path| rules.part(path) == Part::Object);
    names.extend(objects);
    names.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests;

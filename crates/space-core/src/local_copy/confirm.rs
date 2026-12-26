//! What two listings together prove.
//!
//! A rename keeps the inode number of a file. So a name is given up only if both listings lack it
//! and its file is not among those that the pass has seen and could not store.

use super::{disk::ancestors, Change, Comparison, NotedFiles, Part, TreeRules};
use std::collections::BTreeSet;

/// Files that have become directories in both listings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmedDirs {
    /// Replace each by a directory in one transaction.
    pub into_dirs: Vec<Change>,
    /// Then store what is below them.
    pub below: Vec<Change>,
    /// Files that have to wait for the next pass. The status names them as
    /// [`super::CopyProblemReason::Changing`], and [`confirm_removals`] needs their inode numbers.
    pub deferred: Vec<Change>,
}

/// Find the files that have become directories in both listings of a pass.
///
/// `first` and `second` are the comparisons of the two with `noted`. `unstored` has the inode
/// numbers of all files that the pass has seen and could not store so far.
#[must_use]
pub fn confirm_dirs(
    noted: &NotedFiles,
    first: &Comparison,
    second: &Comparison,
    unstored: &BTreeSet<u64>,
) -> ConfirmedDirs {
    let before = paths_of(&first.turned);
    let mut confirmed = ConfirmedDirs::default();
    let mut turned = BTreeSet::new();
    for change in second.turned.iter().filter(|c| c.state.kind.is_dir()) {
        let is_safe = noted.get(&change.path).is_some_and(|noted| {
            let ino = &noted.state.ino;
            !unstored.contains(ino) && !second.unstorable.contains(ino)
        });
        if is_safe && before.contains(change.path.as_str()) {
            turned.insert(change.path.as_str());
            confirmed.into_dirs.push(change.clone());
        } else {
            confirmed.deferred.push(change.clone());
        }
    }
    for change in &second.below_turned {
        if ancestors(&change.path).any(|dir| turned.contains(dir)) {
            confirmed.below.push(change.clone());
        } else {
            confirmed.deferred.push(change.clone());
        }
    }
    assert!(confirmed.into_dirs.len() <= second.turned.len());
    assert!(confirmed.below.len() <= second.below_turned.len());
    confirmed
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
    /// Files that have to wait for the next pass, as in [`ConfirmedDirs`].
    pub deferred: Vec<Change>,
}

/// Find the names that both listings of a pass lack.
///
/// Call it when everything that the second listing has is stored, including the content of the files
/// that directories have become. `unstored` has the inode numbers of all files that the pass has
/// seen and could not store, with those that [`confirm_dirs`] has deferred. `git_is_stored` says
/// whether this pass has stored the state of Git: without that, the refs in the store may still
/// need an object that is gone.
#[must_use]
pub fn confirm_removals(
    rules: TreeRules<'_>,
    noted: &NotedFiles,
    (first, second): (&Comparison, &Comparison),
    unstored: &BTreeSet<u64>,
    git_is_stored: bool,
) -> Removals {
    let mut kept: BTreeSet<u64> = unstored | &(&first.unstorable | &second.unstorable);
    let before: BTreeSet<&str> = first.gone.iter().map(String::as_str).collect();
    let turned_before = paths_of(&first.turned);
    // A directory that cannot be exchanged leaves a file unstored, which can hold up another name.
    // Each round adds one or is the last.
    for _ in 0..=second.turned.len() {
        let gone = second.gone.iter().map(String::as_str).filter(|path| {
            let is_unused = !is_kept(noted, &kept, path);
            let is_object = rules.part(path) == Part::Object;
            before.contains(path) && is_unused && (git_is_stored || !is_object)
        });
        let mut gone = gone.collect();
        keep_parents(noted, &mut gone);
        let mut result = Removals::default();
        for change in second.turned.iter().filter(|c| !c.state.kind.is_dir()) {
            let below: Vec<&str> = names_below(noted, &change.path).collect();
            let is_proven = turned_before.contains(change.path.as_str())
                && !kept.contains(&change.state.ino)
                && below.iter().all(|path| gone.contains(path));
            if is_proven {
                let removed = below.into_iter().rev().map(str::to_owned).collect();
                let change = change.clone();
                result.into_files.push(IntoFile { change, removed });
            } else {
                result.deferred.push(change.clone());
            }
        }
        let known = kept.len();
        kept.extend(result.deferred.iter().map(|change| change.state.ino));
        if kept.len() == known {
            result.remove = in_order(rules, &gone, &result.into_files);
            assert!(result.remove.len() <= gone.len());
            return result;
        }
    }
    Removals::default()
}

/// Whether the file noted at `path`, or a directory that led to it, is one of `kept`. A directory
/// that was renamed and cannot be read hides the files that moved with it.
fn is_kept(noted: &NotedFiles, kept: &BTreeSet<u64>, path: &str) -> bool {
    let mut names = std::iter::once(path).chain(ancestors(path));
    names.any(|name| {
        let noted = noted.get(name);
        noted.is_some_and(|noted| kept.contains(&noted.state.ino))
    })
}

fn paths_of(changes: &[Change]) -> BTreeSet<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

/// The noted names below the directory `path`, in order.
fn names_below<'a>(noted: &'a NotedFiles, path: &str) -> impl Iterator<Item = &'a str> {
    let prefix = format!("{path}/");
    let from = noted.range(prefix.clone()..).map(|(name, _)| name.as_str());
    from.take_while(move |name| name.starts_with(&prefix))
}

/// Take the directories in which a name stays out of `gone`.
fn keep_parents(noted: &NotedFiles, gone: &mut BTreeSet<&str>) {
    // What is below a directory comes after it, and so before it in this order.
    let all: Vec<&str> = gone.iter().rev().copied().collect();
    for path in all {
        if names_below(noted, path).any(|name| !gone.contains(name)) {
            gone.remove(path);
        }
    }
}

fn in_order(rules: TreeRules<'_>, gone: &BTreeSet<&str>, exchanged: &[IntoFile]) -> Vec<String> {
    let is_done = |path: &&&str| {
        let below = |dir: &str| exchanged.iter().any(|e| e.change.path == dir);
        !ancestors(path).any(below)
    };
    let left = gone.iter().rev().filter(is_done);
    let (objects, mut names): (Vec<&str>, Vec<&str>) =
        left.partition(|path| rules.part(path) == Part::Object);
    names.extend(objects);
    names.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests;

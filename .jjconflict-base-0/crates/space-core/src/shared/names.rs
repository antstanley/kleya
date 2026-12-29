//! Changes to names in the area of a slice that are made in the stored version itself.
//!
//! They are not merged. Whoever makes one has the newest stored version, changes the names that a
//! program has asked for and nothing else, and replaces that version or begins again.

use super::{
    paths::{blocked_at, has_children, is_tree, parents, Tree},
    SharedEntry,
};
use crate::limits::SHARED_DEPTH_MAX;
use std::{collections::BTreeMap, ops::Bound};

/// Levels of a listing above the first directory in an area: its root and the area.
const LEVELS_ABOVE: usize = 2;
const _: () = assert!(LEVELS_ABOVE < SHARED_DEPTH_MAX);

/// What a program does to names in an area.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameEdit {
    /// A path that names nothing afterwards, nor does anything below it.
    pub taken: Option<String>,
    /// A path that gets something, in place of what it has.
    pub given: Option<Given>,
}

/// An object for a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    /// The path.
    pub path: String,
    /// The object.
    pub entry: SharedEntry,
    /// What is in it if it is a directory, by the path from there.
    pub below: BTreeMap<String, SharedEntry>,
    /// Directories of this host on the way to the path, for those that the store lacks.
    pub parents: BTreeMap<String, SharedEntry>,
}

/// What this host has at and below the paths of a [`NameEdit`]: whether each is a directory.
pub type SeenPaths = BTreeMap<String, bool>;

/// The stored version after a [`NameEdit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedNames {
    /// Everything in the area.
    pub area: BTreeMap<String, SharedEntry>,
    /// The paths that are different, with what they have now.
    pub changed: BTreeMap<String, Option<SharedEntry>>,
}

/// Why a [`NameEdit`] cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameEditError {
    /// A directory would be too deep for a listing, see [`SHARED_DEPTH_MAX`].
    TooDeep,
    /// The store has something there that this host has not applied. Nobody has asked to remove
    /// that.
    NotApplied,
}

/// Whether a listing can hold a directory at `path`.
fn fits(path: &str) -> bool {
    parents(path).count() + 1 + LEVELS_ABOVE <= SHARED_DEPTH_MAX
}

/// Paths at or below `path`.
fn subtree(tree: &Tree, path: &str) -> Vec<String> {
    let dir = format!("{path}/");
    let below = tree.range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded));
    let below = below
        .map(|(path, _)| path)
        .take_while(|path| path.starts_with(&dir));
    let own = tree.get_key_value(path).map(|(path, _)| path);
    own.into_iter().chain(below).cloned().collect()
}

/// Make `edit` in the `stored` version of an area. It takes nothing from there that is not
/// `seen` on this host.
pub fn edit_names(
    stored: &BTreeMap<String, SharedEntry>,
    edit: &NameEdit,
    seen: &SeenPaths,
) -> Result<EditedNames, NameEditError> {
    debug_assert!(is_tree(stored));
    let mut area = stored.clone();
    let mut changed: BTreeMap<String, Option<SharedEntry>> = BTreeMap::new();
    let given = edit.given.as_ref();
    for path in [edit.taken.as_ref(), given.map(|given| &given.path)] {
        let there = path.map_or_else(Vec::new, |path| subtree(&area, path));
        for path in there {
            let is_dir = area.remove(&path).is_some_and(|entry| entry.is_dir());
            if seen.get(&path) != Some(&is_dir) {
                return Err(NameEditError::NotApplied);
            }
            changed.insert(path, None);
        }
    }
    if let Some(given) = given {
        if blocked_at(&area, &given.path).is_some() {
            return Err(NameEditError::NotApplied);
        }
        let below = given.below.iter();
        let below = below.map(|(path, entry)| (format!("{}/{path}", given.path), entry));
        let mut new: BTreeMap<String, &SharedEntry> = below.collect();
        new.insert(given.path.clone(), &given.entry);
        for dir in parents(&given.path).filter(|dir| !area.contains_key(*dir)) {
            let known = given.parents.get(dir);
            let known = known.filter(|entry| entry.is_dir());
            new.insert(dir.to_owned(), known.ok_or(NameEditError::NotApplied)?);
        }
        for (path, entry) in new {
            if entry.is_dir() && !fits(&path) {
                return Err(NameEditError::TooDeep);
            }
            area.insert(path.clone(), entry.clone());
            changed.insert(path, Some(entry.clone()));
        }
    }
    changed.retain(|path, entry| stored.get(path) != entry.as_ref());
    if !is_tree(&area) {
        return Err(NameEditError::NotApplied);
    }
    assert!(changed
        .iter()
        .all(|(path, entry)| area.get(path) == entry.as_ref()));
    assert!(edit.taken.as_ref().is_none_or(|taken| {
        let is_given = given.is_some_and(|given| given.path.starts_with(taken.as_str()));
        is_given || (!area.contains_key(taken) && !has_children(&area, taken))
    }));
    Ok(EditedNames { area, changed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InodePayload;

    const DIR: SharedEntry = SharedEntry::Dir { mode: 0o755 };

    fn file(content: &str) -> SharedEntry {
        let data_b64 = content.to_owned();
        SharedEntry::File {
            payload: InodePayload::Inline { data_b64 },
            mode: 0o644,
            size: content.len() as u64,
            mtime_ns: 1,
        }
    }

    fn tree(entries: &[(&str, SharedEntry)]) -> Tree {
        let entries = entries.iter().cloned();
        entries
            .map(|(path, entry)| (path.to_owned(), entry))
            .collect()
    }

    fn stored() -> Tree {
        tree(&[
            ("a", DIR),
            ("a/x", file("x")),
            ("a/sub", DIR),
            ("a/sub/y", file("y")),
            ("a-b", file("beside")),
            ("z", file("z")),
        ])
    }

    fn given(path: &str, entry: SharedEntry) -> Given {
        Given {
            path: path.to_owned(),
            entry,
            below: BTreeMap::new(),
            parents: BTreeMap::new(),
        }
    }

    fn seen(tree: &Tree) -> SeenPaths {
        let seen = tree.iter().map(|(path, it)| (path.clone(), it.is_dir()));
        seen.collect()
    }

    /// An edit on a host that has just what the store has.
    fn edit(stored: &Tree, edit: &NameEdit) -> Result<EditedNames, NameEditError> {
        edit_names(stored, edit, &seen(stored))
    }

    fn give(given: Given) -> NameEdit {
        NameEdit {
            taken: None,
            given: Some(given),
        }
    }

    fn paths(tree: &Tree) -> Vec<&str> {
        tree.keys().map(String::as_str).collect()
    }

    #[test]
    fn only_the_names_that_were_asked_for_change() {
        let new = edit(&stored(), &give(given("a/new", file("")))).unwrap();
        assert_eq!(new.changed, [("a/new".to_owned(), Some(file("")))].into());
        assert_eq!(new.area.len(), stored().len() + 1);

        let taken = NameEdit {
            taken: Some("a".into()),
            given: None,
        };
        let gone = edit(&stored(), &taken).unwrap();
        assert_eq!(paths(&gone.area), ["a-b", "z"]);
        assert!(gone.changed.values().all(Option::is_none));
        assert_eq!(gone.changed.len(), 4);

        let missing = NameEdit {
            taken: Some("missing".into()),
            given: None,
        };
        let same = edit(&stored(), &missing).unwrap();
        assert_eq!((same.area, same.changed), (stored(), BTreeMap::new()));
    }

    #[test]
    fn a_directory_moves_with_all_that_this_host_has_in_it() {
        let mut moved = given("z", DIR);
        moved.below = tree(&[("x", file("newer")), ("sub", DIR)]);
        let asked = NameEdit {
            taken: Some("a".into()),
            given: Some(moved),
        };
        let edited = edit(&stored(), &asked).unwrap();
        assert_eq!(paths(&edited.area), ["a-b", "z", "z/sub", "z/x"]);
        assert_eq!(edited.area["z/x"], file("newer"));
        assert_eq!(edited.changed["z"], Some(DIR));
        assert_eq!(edited.changed["a/sub/y"], None);
        assert!(!edited.changed.contains_key("a-b"));

        // The same object at the same path is no change.
        let same = NameEdit {
            taken: Some("z".into()),
            given: Some(given("z", file("z"))),
        };
        assert!(edit(&stored(), &same).unwrap().changed.is_empty());
    }

    #[test]
    fn directories_on_the_way_come_from_this_host_or_the_edit_fails() {
        let mut deep = given("new/dir/file", file("f"));
        assert_eq!(
            edit(&stored(), &give(deep.clone())),
            Err(NameEditError::NotApplied)
        );
        deep.parents = tree(&[("new", DIR), ("new/dir", SharedEntry::Dir { mode: 0o700 })]);
        let edited = edit(&stored(), &give(deep.clone())).unwrap();
        assert_eq!(edited.area["new/dir"], SharedEntry::Dir { mode: 0o700 });
        deep.parents.insert("new".into(), file("no directory"));
        assert_eq!(edit(&stored(), &give(deep)), Err(NameEditError::NotApplied));
        // Another host has a file where this one has a directory.
        let mut inside = given("z/file", file("f"));
        inside.parents = tree(&[("z", DIR)]);
        assert_eq!(
            edit(&stored(), &give(inside)),
            Err(NameEditError::NotApplied)
        );
    }

    #[test]
    fn nothing_is_taken_that_this_host_has_not_seen() {
        let edits = |path: &str| {
            let taken = Some(path.to_owned());
            let given = None;
            [NameEdit { taken, given }, give(given_file(path))]
        };
        let mut seen = seen(&stored());
        seen.remove("a/sub/y");
        for edit in edits("a").iter().chain(&edits("a/sub/y")) {
            let edited = edit_names(&stored(), edit, &seen);
            assert_eq!(edited, Err(NameEditError::NotApplied), "{edit:?}");
        }
        // It has a directory there, and the store a file.
        seen.insert("z".into(), true);
        for edit in edits("z") {
            let edited = edit_names(&stored(), &edit, &seen);
            assert_eq!(edited, Err(NameEditError::NotApplied), "{edit:?}");
        }
        for edit in edits("a-b") {
            assert!(edit_names(&stored(), &edit, &seen).is_ok(), "{edit:?}");
        }
    }

    fn given_file(path: &str) -> Given {
        given(path, file("new"))
    }

    #[test]
    fn directories_are_refused_beyond_the_levels_of_a_listing() {
        let path = |levels: usize| vec!["d"; levels].join("/");
        let deepest = SHARED_DEPTH_MAX - LEVELS_ABOVE;
        for (levels, fits) in [(deepest - 1, true), (deepest, true), (deepest + 1, false)] {
            let mut dir = given(&path(levels), DIR);
            dir.parents = (1..levels).map(|at| (path(at), DIR)).collect();
            let edited = edit(&Tree::new(), &give(dir.clone()));
            assert_eq!(edited.is_ok(), fits, "{levels}");
            // A file is on no level of its own.
            if fits {
                let mut inside = given(&path(levels + 1), file("f"));
                inside.parents = (1..=levels).map(|at| (path(at), DIR)).collect();
                assert!(edit(&Tree::new(), &give(inside)).is_ok());
            } else {
                assert_eq!(edited, Err(NameEditError::TooDeep));
            }
        }
    }
}

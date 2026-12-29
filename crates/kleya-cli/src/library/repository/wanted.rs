//! Which paths of a set the answer of Git or `jj` is about.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

/// Paths to look for, by their names in the repository.
pub(super) struct Wanted {
    paths: BTreeMap<Vec<u8>, String>,
    ignores_case: bool,
}

impl Wanted {
    /// `prefix` leads from the top of the repository to the project, and is empty or ends with a
    /// slash.
    pub fn new(prefix: &[u8], paths: &BTreeSet<String>, ignores_case: bool) -> Self {
        debug_assert!(prefix.last().is_none_or(|last| *last == b'/'));
        let name = |path: &String| {
            let name = [prefix, path.as_bytes()].concat();
            key(&name, ignores_case).into_owned()
        };
        Self {
            paths: paths
                .iter()
                .map(|path| (name(path), path.clone()))
                .collect(),
            ignores_case,
        }
    }

    /// The first name of every path, which is that of a directory or file at the top.
    pub fn first_names(&self) -> BTreeSet<&[u8]> {
        let names = self.paths.keys();
        let first = names.map(|name| name.split(|byte| *byte == b'/').next());
        first.flatten().collect()
    }

    /// Those that `found` is, or is below. If it is a submodule or a link, also those that would be
    /// in it.
    fn concerned<'a>(&'a self, found: &[u8]) -> impl Iterator<Item = &'a String> + 'a {
        let found = key(found, self.ignores_case);
        let ends = found.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        let ends = ends.map(|(at, _)| at).chain([found.len()]);
        let above: Vec<_> = ends
            .filter_map(|end| self.paths.get(&found[..end]))
            .collect();
        let inside = [&*found, b"/"].concat();
        let from = (Bound::Included(inside.clone()), Bound::Unbounded);
        let below = self.paths.range(from);
        let below = below.take_while(move |(name, _)| name.starts_with(&inside));
        above.into_iter().chain(below.map(|(_, path)| path))
    }

    pub fn is_concerned(&self, found: &[u8]) -> bool {
        self.concerned(found).next().is_some()
    }

    /// Those that something in `found` is about.
    pub fn among(&self, found: &[Vec<u8>]) -> BTreeSet<String> {
        let all = found.iter().flat_map(|found| self.concerned(found));
        all.cloned().collect()
    }
}

fn key(name: &[u8], ignores_case: bool) -> Cow<'_, [u8]> {
    if ignores_case {
        name.to_ascii_lowercase().into()
    } else {
        name.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn a_path_ends_where_a_name_does() {
        let all = paths(&["a/b", "a/b/x", "a/bc", "d"]);
        for (found, concerned) in [
            ("p/a/b", &["a/b", "a/b/x"][..]),
            ("p/a/b/c", &["a/b"]),
            ("p/a/b/x/y", &["a/b", "a/b/x"]),
            ("p/a/bc", &["a/bc"]),
            ("p/a/bcd", &[]),
            ("p/a/B", &[]),
            ("a/b", &[]),
            // A submodule or a link.
            ("p/a", &["a/b", "a/b/x", "a/bc"]),
            ("p", &["a/b", "a/b/x", "a/bc", "d"]),
            ("p/", &[]),
            ("", &[]),
        ] {
            let wanted = Wanted::new(b"p/", &all, false);
            assert_eq!(wanted.among(&[found.into()]), paths(concerned), "{found}");
            assert_eq!(wanted.is_concerned(found.as_bytes()), !concerned.is_empty());
        }
        let wanted = Wanted::new(b"P/", &all, true);
        for found in ["p/A/bC", "P/a/Bc/d"] {
            assert_eq!(wanted.among(&[found.into()]), paths(&["a/bc"]), "{found}");
        }
    }

    #[test]
    fn many_files_are_in_few_places() {
        let all = paths(&["a/b", "a/c/d", "e"]);
        let first = |prefix: &[u8]| {
            let wanted = Wanted::new(prefix, &all, false);
            let names = wanted.first_names().into_iter().map(<[u8]>::to_vec);
            names.collect::<Vec<_>>()
        };
        assert_eq!(first(b""), [b"a", b"e"]);
        assert_eq!(first(b"p/q/"), [b"p"]);
    }
}

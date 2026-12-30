//! The directories of the harnesses: the home directory, and others that a link or variable names.

use crate::{
    invalid,
    tree::{Found, Tree},
    FILE_MODE,
};
use kleya_core::Result;
use node_core::library::limits::LIBRARY_CONFIG_BYTES_MAX;
use std::{collections::BTreeSet, path::Path};

/// Files by their real path: below the home directory, or absolute.
pub struct Home {
    own: Tree,
    /// Trees outside the home directory by their absolute path, without a slash at the end.
    others: Vec<(String, Tree)>,
    /// Whether this is the machine of the operator, on which a configuration file keeps its
    /// attributes and what a harness writes at the same moment.
    pub is_careful: bool,
}

impl Home {
    pub fn new(own: Tree, is_careful: bool) -> Self {
        Self {
            own,
            others: Vec::new(),
            is_careful,
        }
    }

    /// Make the files at the absolute path `real` known. Everything above the first directory that
    /// is missing, was `created` by Kleya or is a link now stays as it is.
    pub fn add(&mut self, real: &str, created: &BTreeSet<String>) -> Result<()> {
        if !real.starts_with('/') {
            return Ok(());
        }
        let is_root = |path: &&Path| {
            let is_created = path.to_str().is_none_or(|path| created.contains(path));
            !is_created && path.is_dir() && path.canonicalize().is_ok_and(|to| to == **path)
        };
        let root = Path::new(real).ancestors().skip(1).find(is_root);
        let root = root.unwrap_or(Path::new("/"));
        let name = root.to_str().unwrap_or_default().trim_end_matches('/');
        if !self.others.iter().any(|(known, _)| known == name) {
            #[allow(unused_mut)] // Only a test gives it a hook.
            let mut tree = Tree::open(root)?;
            #[cfg(test)]
            {
                tree.hook.clone_from(&self.own.hook);
                tree.cannot_exchange = self.own.cannot_exchange;
            }
            self.others.push((name.to_owned(), tree));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn set_hook(&mut self, hook: Option<&crate::tree::Hook>, cannot_exchange: bool) {
        for tree in std::iter::once(&mut self.own).chain(self.others.iter_mut().map(|(_, t)| t)) {
            tree.hook = hook.cloned();
            tree.cannot_exchange = cannot_exchange;
        }
    }

    /// The tree that has `path`, and its path there, which is empty for a directory at or above
    /// the root of that tree.
    fn at<'a>(&self, path: &'a str) -> Result<(&Tree, &'a str)> {
        if !path.starts_with('/') {
            return Ok((&self.own, path));
        }
        let below = |root: &str| {
            let rest = path.strip_prefix(root)?;
            (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_start_matches('/'))
        };
        let all = self.others.iter();
        let found = all.filter_map(|(root, tree)| Some((root.len(), tree, below(root)?)));
        if let Some((_, tree, rest)) = found.max_by_key(|(length, ..)| *length) {
            return Ok((tree, rest));
        }
        let mut all = self.others.iter();
        let above = all.find(|(root, _)| root.starts_with(&format!("{path}/")));
        above
            .map(|(_, tree)| (tree, ""))
            .ok_or_else(|| invalid("a path of the Library is in no known directory"))
    }

    pub fn read(&self, path: &str, max: usize) -> Result<Found> {
        let (tree, path) = self.at(path)?;
        tree.read(path, max)
    }

    /// Read a configuration file within its limit.
    pub fn read_config(&self, path: &str) -> Result<Found> {
        let (tree, path) = self.at(path)?;
        if self.is_careful {
            tree.read_sole(path, LIBRARY_CONFIG_BYTES_MAX)
        } else {
            tree.read(path, LIBRARY_CONFIG_BYTES_MAX)
        }
    }

    pub fn write(&self, path: &str, new: (&[u8], u32), before: (&Found, usize)) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.write(path, new, before)
    }

    pub fn remove(&self, path: &str, before: (&Found, usize)) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.remove(path, before)
    }

    pub fn prepare(&self, path: &str, bytes: &[u8]) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.prepare(path, bytes)
    }

    pub fn exchange(&self, path: &str, new: Option<&[u8]>, before: &Found) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.exchange(path, new, (before, LIBRARY_CONFIG_BYTES_MAX))
    }

    pub fn settle(
        &self,
        path: &str,
        is_from: &dyn Fn(&Found) -> bool,
        is_to: &dyn Fn(&Found) -> bool,
    ) -> Result<()> {
        let (tree, path) = self.at(path)?;
        tree.settle(path, is_from, is_to, LIBRARY_CONFIG_BYTES_MAX)
    }

    pub fn has_directory(&self, path: &str) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.has_directory(path)
    }

    /// Whether the directory `path` is there and holds something that no script leaves behind.
    pub fn is_taken(&self, path: &str, has_ignore_file: bool) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.is_taken(path, has_ignore_file)
    }

    /// Names in the directory `path`.
    pub fn names(&self, path: &str) -> Result<Vec<String>> {
        let (tree, path) = self.at(path)?;
        tree.names(path)
    }

    /// Whether there is something else than directories at or below `path`.
    pub fn has_file(&self, path: &str) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.has_file(path)
    }

    /// Create a file that nobody sees before it is complete, in a `nursery` if there is one.
    pub fn create(&self, path: &str, bytes: &[u8], nursery: Option<&Tree>) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        match nursery {
            Some(nursery) => tree.create_from(nursery, path, bytes),
            None => tree.write(path, (bytes, FILE_MODE), (&Found::Absent, 0)),
        }
    }

    pub fn append(&self, path: &str, bytes: &[u8], before: (&Found, usize)) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        tree.append(path, bytes, before)
    }

    pub fn remove_empty_directory(&self, path: &str) -> Result<bool> {
        let (tree, path) = self.at(path)?;
        if path.is_empty() {
            return Ok(false);
        }
        tree.remove_empty_directory(path)
    }

    pub fn remove_leftover(&self, path: &str) -> Result<()> {
        let (tree, path) = self.at(path)?;
        tree.remove_leftover(path)
    }

    pub fn sync(&self) -> Result<()> {
        self.own.sync()?;
        self.others.iter().try_for_each(|(_, tree)| tree.sync())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_begins_at_the_last_directory_that_was_there_before() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        for path in ["home", "there/created"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::os::unix::fs::symlink("there", root.join("link")).unwrap();
        let text = |path: &str| root.join(path).to_str().unwrap().to_owned();
        let created = BTreeSet::from([text("there/created")]);
        for (path, expected) in [
            (".codex/config.toml".to_owned(), None),
            (text("there/created/absent/file"), Some(text("there"))),
            (text("there/file"), Some(text("there"))),
            // What was a directory is a link now.
            (text("link/file"), Some(root.to_str().unwrap().to_owned())),
        ] {
            let mut home = Home::new(Tree::open(&root.join("home")).unwrap(), true);
            home.add(&path, &created).unwrap();
            let roots = home.others.iter().map(|(root, _)| root);
            assert!(roots.eq(expected.iter()), "{path}");
        }
    }
}

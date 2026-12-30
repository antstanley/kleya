//! The directory with the state of every set on this machine: `~/.config/kleya/in-use/`.
//!
//! The set of the user is in `user/` there, and that of a project in `projects/<id>/`.

use crate::{
    contents::remove_all,
    failure, private_dir,
    record::parse,
    tree::{Found, Tree},
    FILE_MODE,
};
use kleya_core::Result;
use node_core::library::{
    harness::{IGNORE_ALL, IGNORE_FILE},
    limits::LIBRARY_CONFIG_BYTES_MAX,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Directories above the one for all sets that Kleya created. The last set takes them away.
const CREATED: &str = "created.json";

/// Where the state of one set is.
pub struct State<'a> {
    pub home: &'a Path,
    /// The directory for all sets.
    pub all: PathBuf,
    /// That of this set, somewhere below.
    pub own: &'a Path,
}

fn name_of(path: &Path) -> &str {
    let name = path.file_name().and_then(|name| name.to_str());
    name.unwrap_or_default()
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

impl State<'_> {
    /// Create the directory of the set. Everything in the one for all sets is ignored by Git, and
    /// that is so before anything else is in it.
    pub fn create(&self) -> Result<()> {
        debug_assert!(self.own.starts_with(&self.all) && self.own != self.all);
        let above = self
            .above()
            .filter(|path| fs::symlink_metadata(path).is_err());
        let created: BTreeSet<String> = above.filter_map(|path| self.key(path)).collect();
        private_dir(&self.all)?;
        let all = Tree::open(&self.all)?;
        if all.read(IGNORE_FILE, 0)? == Found::Absent {
            all.write(
                IGNORE_FILE,
                (IGNORE_ALL.as_bytes(), FILE_MODE),
                (&Found::Absent, 0),
            )?;
        }
        if !created.is_empty() {
            Self::write_created(&all, &created)?;
        }
        all.sync()?;
        let below = self.own.ancestors().take_while(|path| *path != self.all);
        for path in below.collect::<Vec<_>>().into_iter().rev() {
            private_dir(path)?;
        }
        Ok(())
    }

    fn write_created(all: &Tree, created: &BTreeSet<String>) -> Result<()> {
        let mut known = Self::created(all)?;
        known.extend(created.iter().cloned());
        let bytes = serde_json::to_vec(&known).map_err(|_| failure("a path cannot be written"))?;
        let before = all.read(CREATED, LIBRARY_CONFIG_BYTES_MAX)?;
        let before = (&before, LIBRARY_CONFIG_BYTES_MAX);
        all.write(CREATED, (&bytes, FILE_MODE), before)?;
        Ok(())
    }

    /// What earlier sets have created. A damaged list only leaves empty directories behind.
    fn created(all: &Tree) -> Result<BTreeSet<String>> {
        Ok(match all.read(CREATED, LIBRARY_CONFIG_BYTES_MAX)? {
            Found::File { bytes, .. } => parse(&bytes).unwrap_or_default(),
            _ => BTreeSet::new(),
        })
    }

    /// The directories between the home directory and that of all sets, the deepest first.
    fn above(&self) -> impl Iterator<Item = &Path> {
        let above = self.all.ancestors().skip(1);
        above.take_while(|path| *path != self.home && path.starts_with(self.home))
    }

    fn key(&self, path: &Path) -> Option<String> {
        path.strip_prefix(self.home)
            .ok()?
            .to_str()
            .map(str::to_owned)
    }

    /// Remove the directory of the set with everything in it.
    pub fn forget(&self) -> Result<()> {
        assert!(self.own.starts_with(&self.all) && self.own != self.all);
        remove_all(self.own)?;
        self.remove()
    }

    /// Remove the directory of the set if nothing is in it. If it was the last one, remove the one
    /// for all sets, and those above it that Kleya created and that are empty.
    pub fn remove(&self) -> Result<()> {
        if !self.all.try_exists()? {
            return Ok(());
        }
        let below = self.own.ancestors().take_while(|path| *path != self.all);
        for path in below {
            if parent(path).try_exists()? {
                let above = Tree::open(parent(path))?;
                if !above.remove_empty_directory(name_of(path))? {
                    return Ok(());
                }
            }
        }
        let all = Tree::open(&self.all)?;
        all.remove_leftover(IGNORE_FILE)?;
        let is_ours = |name: &String| [IGNORE_FILE, CREATED].contains(&name.as_str());
        // A removal that was stopped can have taken these already.
        if !all.names("")?.iter().all(is_ours) {
            return Ok(());
        }
        let created = Self::created(&all)?;
        for name in [CREATED, IGNORE_FILE] {
            let before = all.read(name, LIBRARY_CONFIG_BYTES_MAX)?;
            if before != Found::Absent {
                all.remove(name, (&before, LIBRARY_CONFIG_BYTES_MAX))?;
            }
        }
        Tree::open(parent(&self.all))?.remove_empty_directory(name_of(&self.all))?;
        for path in self.above() {
            if self.key(path).is_some_and(|key| created.contains(&key)) {
                // One above it can be a link of the operator.
                Tree::open(parent(path))?.remove_empty_directory(name_of(path))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state<'a>(home: &'a Path, own: &'a Path) -> State<'a> {
        State {
            home,
            all: home.join(".config/kleya/in-use"),
            own,
        }
    }

    #[test]
    fn the_last_set_takes_away_what_the_first_one_created() {
        for is_given in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let home = home.path();
            if is_given {
                fs::create_dir(home.join(".config")).unwrap();
            }
            let all = home.join(".config/kleya/in-use");
            let own = [
                all.join("user"),
                all.join("projects/1"),
                all.join("projects/2"),
            ];
            for own in &own {
                state(home, own).create().unwrap();
                fs::write(own.join("x"), "").unwrap();
            }
            assert_eq!(fs::read_to_string(all.join(IGNORE_FILE)).unwrap(), "*\n");
            // Nothing goes while something is in it.
            state(home, &own[0]).remove().unwrap();
            assert!(own[0].exists());
            state(home, &own[0]).forget().unwrap();
            state(home, &own[2]).forget().unwrap();
            assert!(!own[0].exists() && !own[2].exists() && own[1].exists());
            state(home, &own[1]).forget().unwrap();
            assert_eq!(fs::read_dir(home).unwrap().count(), usize::from(is_given));
            state(home, &own[1]).remove().unwrap();
        }
    }
}

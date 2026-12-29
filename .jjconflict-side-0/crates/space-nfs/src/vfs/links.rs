//! The names that files have. A file with hard links has several.

use super::{SpaceVfs, WriteKind};
use crate::proto::NfsStat3;

impl SpaceVfs {
    /// Path of every name of an object, the one that it is known by first. Never empty.
    pub(super) fn names_of(&self, ino: u64) -> Vec<String> {
        let mut names = vec![self.rel_path_for(ino, None)];
        let links = self
            .extra_links
            .read()
            .map(|links| links.get(&ino).cloned());
        for (dir_ino, name) in links.ok().flatten().into_iter().flatten() {
            names.push(self.rel_path_for(dir_ino, Some(&name)));
        }
        names
    }

    /// Whether an object may be changed in place. That shows under all its names, and a rename
    /// can have moved one of them to a place that is read-only.
    pub(super) fn check_change_allowed(&self, names: &[String]) -> Result<(), NfsStat3> {
        self.check_names(names, WriteKind::ModifyInPlace)
    }

    /// Check a write of `kind` to an object under each of its names.
    pub(super) fn check_names(&self, names: &[String], kind: WriteKind) -> Result<(), NfsStat3> {
        assert_ne!(names, [""; 0]);
        names
            .iter()
            .try_for_each(|name| self.check_write_allowed(name, kind))
    }

    /// Note that an object has one more name.
    pub(super) fn add_link(&self, ino: u64, dir_ino: u64, name: &str) {
        if let Ok(mut links) = self.extra_links.write() {
            let links = links.entry(ino).or_default();
            links.push((dir_ino, name.to_owned()));
        }
    }

    /// Note that the name `from` of an object is now `to`. Its other names stay as they are.
    pub(super) fn move_parent_ref(&self, ino: u64, from: (u64, &str), to: (u64, &str)) {
        let is_from = |(dir, name): &(u64, String)| (*dir, name.as_str()) == from;
        let to = (to.0, to.1.to_owned());
        if let Ok(mut links) = self.extra_links.write() {
            let links = links.get_mut(&ino).into_iter().flatten();
            if let Some(link) = links.into_iter().find(|link| is_from(link)) {
                *link = to;
                return;
            }
        }
        if let Ok(mut parents) = self.parent_map.write() {
            parents.insert(ino, to);
        }
    }
}

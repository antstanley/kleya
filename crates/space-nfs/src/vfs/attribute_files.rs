//! What a request changes: only attribute files of macOS, or something of the user.
//!
//! Attribute files stay on this host. A change of nothing else is no edit, and nobody has to wait
//! until it is on the disk. It counts as one only if each name that it changes had an attribute
//! file or nothing before, and has so afterwards. An empty file is one of the user, until the
//! client writes attributes to it.

use super::SpaceVfs;
use crate::{
    proto::{FAttr3, FType3, NfsStat3},
    stability::{note_touched, Touched},
    storage::{StoreTx, StoredInode},
};
use space_core::{attribute_files::is_attribute_name, Result};
use std::collections::BTreeMap;

/// The part of the Space that only Git and `jj` work in.
const REPOSITORY: &str = "repo";

/// The directories of repositories anywhere else, such as a clone in a workspace.
const REPOSITORY_DIRS: [&str; 2] = [".git", ".jj"];

/// The last name in a path.
pub(super) fn last_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

impl SpaceVfs {
    /// What a change of `inode` under `name` touches.
    pub(super) fn touched_as(tx: &StoreTx<'_>, name: &str, inode: &StoredInode) -> Result<Touched> {
        if tx.is_attribute_file(name, inode)? {
            return Ok(Touched::Attributes);
        }
        let is_empty = inode.ftype == FType3::Reg && inode.size == 0;
        Ok(if is_empty && is_attribute_name(name) {
            Touched::Unwritten
        } else {
            Touched::Other
        })
    }

    /// What a change of the content or the attributes of `inode` touches. It shows under each of
    /// its `names`.
    pub(super) fn touches(
        tx: &StoreTx<'_>,
        names: &[String],
        inode: &StoredInode,
    ) -> Result<Touched> {
        let mut touched = Touched::Attributes;
        for name in names {
            touched = touched.max(Self::touched_as(tx, last_name(name), inode)?);
        }
        Ok(touched)
    }

    /// `NFSPROC3_COMMIT`. The server syncs the changes afterwards, unless the file is an attribute
    /// file.
    ///
    /// If it was a file of the user before, that content is gone, so there is none to wait for.
    pub(crate) fn commit(&self, ino: u64) -> std::result::Result<FAttr3, NfsStat3> {
        let attr = self.getattr(ino)?;
        let names = self.names_of(ino);
        let is_attribute_file = |name: &String| {
            let found = self.store.is_attribute_file(last_name(name), ino);
            found.unwrap_or(false)
        };
        if names.iter().all(is_attribute_file) {
            note_touched(Touched::Attributes);
        }
        Ok(attr)
    }

    /// Whether a listing of the directory at `rel_path` leaves attribute files out.
    ///
    /// Git and `jj` take every file in their directories for one of their own: `git fsck` calls
    /// `refs/heads/._main` a damaged ref, and `jj` fails to read `._` files in its index. Whoever
    /// asks for the name still finds the file. The client of macOS does ask before it renames or
    /// removes one with its file, because it is mounted with `nordirplus`.
    fn hides_attribute_files(rel_path: &str) -> bool {
        let mut parts = rel_path.split('/');
        parts.next() == Some(REPOSITORY) || parts.any(|part| REPOSITORY_DIRS.contains(&part))
    }

    /// Take the entries out that a listing of the directory `dir_ino` leaves out. One of which it
    /// cannot be told stays.
    pub(super) fn hide_attribute_files(&self, dir_ino: u64, entries: &mut BTreeMap<String, u64>) {
        if !Self::hides_attribute_files(&self.rel_path_for(dir_ino, None)) {
            return;
        }
        entries.retain(|name, ino| {
            let is_hidden = self.store.is_attribute_file(name, *ino);
            !is_hidden.unwrap_or_else(|err| {
                tracing::warn!(error = %err, "a file cannot be read, so that it is listed");
                false
            })
        });
    }

    /// The attribute files in a directory at `rel_path` that seems empty, because a listing of it
    /// leaves them out, by name and number. `None` if it has something else.
    pub(super) fn hidden_entries(
        tx: &StoreTx<'_>,
        rel_path: &str,
        entries: BTreeMap<String, u64>,
    ) -> Result<Option<Vec<(String, u64)>>> {
        if entries.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let has_others = entries.keys().any(|name| !is_attribute_name(name));
        if has_others || !Self::hides_attribute_files(rel_path) {
            return Ok(None);
        }
        let mut hidden = Vec::with_capacity(entries.len());
        for (name, ino) in entries {
            let Some(inode) = tx.inode(ino)? else {
                return Ok(None);
            };
            if !tx.is_attribute_file(&name, &inode)? {
                return Ok(None);
            }
            hidden.push((name, ino));
        }
        Ok(Some(hidden))
    }

    /// Forget the places of the files in `hidden`, which have been deleted with the directory
    /// `dir_ino`. One that has a name elsewhere is still there.
    pub(super) fn forget_hidden(&self, dir_ino: u64, hidden: &[(String, u64)]) {
        for (name, ino) in hidden {
            let is_gone = matches!(self.store.get_inode(*ino), Ok(None));
            self.unlink_parent_ref(*ino, dir_ino, name, is_gone);
        }
    }

    /// Count the content of `file` as changed at `now_ns` if it gets the name `name` and becomes
    /// a file of the user by that. No snapshot has it, because it was left out until now.
    pub(super) fn note_named_content(
        tx: &StoreTx<'_>,
        file: &mut StoredInode,
        (names, name): (&[String], &str),
        now_ns: u64,
    ) -> Result<()> {
        let was_left_out = Self::touches(tx, names, file)? == Touched::Attributes;
        if was_left_out && file.has_extents && !tx.is_attribute_file(name, file)? {
            file.change_content(now_ns);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

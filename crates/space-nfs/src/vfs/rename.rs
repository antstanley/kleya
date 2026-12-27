//! The change that a rename makes, and the check of one that the object store decides.

use super::{
    change_failed, check_not_artifacts_root, check_not_workspace_root, unchanged,
    validate_entry_name, Place, SpaceVfs, Step, WriteKind,
};
use crate::{
    proto::{FType3, NfsStat3, WccData},
    stability::Touched,
    storage::{Room, StoreTx, StoredInode},
};
use space_core::artifacts::is_removed;
use std::collections::BTreeMap;

type Entries = BTreeMap<String, u64>;
type Checked<T> = std::result::Result<T, NfsStat3>;

/// The object that a rename moves, and what it replaces.
struct Renamed {
    moved: StoredInode,
    overwritten: Option<Overwritten>,
    touched: Touched,
}

/// The object that had the new name.
struct Overwritten {
    ino: u64,
    /// Whether that was its last name.
    is_gone: bool,
    /// Name and number of the files that went with a directory, because no listing has them.
    hidden: Vec<(String, u64)>,
}

/// The two directories of a rename. They are the same one if it only changes a name.
struct Dirs {
    from: StoredInode,
    from_entries: Entries,
    to: StoredInode,
    to_entries: Entries,
}

/// What a directory was `before`, and is `after`.
fn wcc(before: &StoredInode, after: &StoredInode) -> WccData {
    WccData {
        before: Some(before.to_fattr3().to_wcc_attr()),
        after: Some(after.to_fattr3()),
    }
}

impl Dirs {
    /// Give the object its new name instead of the old one. With `is_replaced`, another object of
    /// the same kind had it.
    fn put_names(
        &mut self,
        tx: &mut StoreTx<'_>,
        (from_name, to_name): (&str, &str),
        (moved, is_replaced): (&StoredInode, bool),
        now: u64,
    ) -> Checked<()> {
        let is_same = self.from.ino == self.to.ino;
        self.from_entries.remove(from_name);
        let entries = if is_same {
            &mut self.from_entries
        } else {
            &mut self.to_entries
        };
        entries.insert(to_name.to_owned(), moved.ino);
        if moved.ftype == FType3::Dir && !is_same {
            self.from.nlink = self.from.nlink.saturating_sub(1).max(2);
            self.to.nlink = self.to.nlink.saturating_add(1);
        }
        if moved.ftype == FType3::Dir && is_replaced {
            let dir = if is_same {
                &mut self.from
            } else {
                &mut self.to
            };
            dir.nlink = dir.nlink.saturating_sub(1).max(2);
        }
        (self.from.mtime_ns, self.from.ctime_ns) = (now, now);
        (self.to.mtime_ns, self.to.ctime_ns) = (now, now);
        tx.put_dirents(self.from.ino, &self.from_entries)
            .and_then(|()| tx.put_inode(&self.from))
            .map_err(|err| change_failed(&err))?;
        if is_same {
            return Ok(());
        }
        tx.put_dirents(self.to.ino, &self.to_entries)
            .and_then(|()| tx.put_inode(&self.to))
            .map_err(|err| change_failed(&err))
    }
}

impl SpaceVfs {
    /// Give an object another name, or only check that with [`Step::is_check`].
    // The error is the answer of the protocol, which has both directories.
    #[allow(clippy::result_large_err)]
    pub(super) fn rename_now(
        &self,
        from: (u64, &str),
        to: (u64, &str),
        step: Step<'_>,
    ) -> std::result::Result<(WccData, WccData), (NfsStat3, WccData, WccData)> {
        let refused = |stat| (stat, WccData::NONE, WccData::NONE);
        for (_, name) in [from, to] {
            validate_entry_name(name).map_err(refused)?;
        }
        for (dir, name) in [from, to] {
            if self.claims_place(dir, name) != Place::Elsewhere {
                return Err(refused(NfsStat3::Perm));
            }
        }
        let guard = self.meta_lock.lock();
        let _guard = guard.map_err(|_| refused(NfsStat3::Io))?;
        let tx = self.store.begin(Room::Reserve);
        let tx = tx.map_err(|err| refused(change_failed(&err)))?;
        let load = |ino| {
            let dir = tx.inode(ino).map_err(|err| change_failed(&err))?;
            dir.ok_or(NfsStat3::Stale)
        };
        let from_dir = load(from.0).map_err(refused)?;
        let to_dir = load(to.0).map_err(refused)?;
        let (from_wcc, to_wcc) = (unchanged(&from_dir), unchanged(&to_dir));
        self.rename_in(tx, (from_dir, from.1), (to_dir, to.1), step)
            .map_err(|stat| (stat, from_wcc, to_wcc))
    }

    fn rename_in(
        &self,
        mut tx: StoreTx<'_>,
        (from, from_name): (StoredInode, &str),
        (to, to_name): (StoredInode, &str),
        step: Step<'_>,
    ) -> Checked<(WccData, WccData)> {
        let from_rel = self.rel_path_for(from.ino, Some(from_name));
        let to_rel = self.rel_path_for(to.ino, Some(to_name));
        for path in [&from_rel, &to_rel] {
            check_not_artifacts_root(path)?;
        }
        for path in [&from_rel, &to_rel] {
            self.check_write_allowed(path, WriteKind::CreateOrMutate)?;
        }
        let entries = |ino| tx.dirents(ino).map_err(|err| change_failed(&err));
        let (from_entries, to_entries) = (entries(from.ino)?, entries(to.ino)?);
        let mut moved = self.movable(&tx, from_entries.get(from_name), to.ino)?;
        // Two names of one file, or the same name twice: both stay (RFC 1813, section 3.3.14).
        if to_entries.get(to_name) == Some(&moved.ino) {
            return Ok((unchanged(&from), unchanged(&to)));
        }
        if moved.artifact_published {
            if from.ino != to.ino || !is_removed(to_name) {
                return Err(NfsStat3::RoFs);
            }
            let kept = self.keep_for_reader(tx, from, from_entries, moved, to_name);
            return kept.map(|dir| (dir, dir));
        }
        if moved.ftype != FType3::Dir {
            check_not_workspace_root(&to_rel)?;
        }
        let existing = to_entries.get(to_name).copied();
        let touched = Self::renames(&tx, &moved, existing, (from_name, to_name));
        let touched = touched.map_err(|err| change_failed(&err))?;
        let overwritten = self.overwrite(&mut tx, (existing, &to_rel), &moved)?;

        let (from_before, to_before) = (from.clone(), to.clone());
        let mut dirs = Dirs {
            from,
            from_entries,
            to,
            to_entries,
        };
        let now = self.store.next_monotonic_ns();
        let names = (from_name, to_name);
        dirs.put_names(&mut tx, names, (&moved, overwritten.is_some()), now)?;
        if moved.ftype == FType3::Reg {
            // Whatever is stored elsewhere has the old name.
            moved.contributed = None;
        }
        moved.ctime_ns = now;
        let done = (wcc(&from_before, &dirs.from), wcc(&to_before, &dirs.to));
        if step.is_check() {
            return Ok(done);
        }
        let places = [(dirs.from.ino, from_name), (dirs.to.ino, to_name)];
        let renamed = Renamed {
            moved,
            overwritten,
            touched,
        };
        self.finish_rename(tx, places, (&from_rel, &to_rel), &renamed, step)?;
        Ok(done)
    }

    /// The object with the number `ino`, if it may get a name in the directory `to`.
    fn movable(&self, tx: &StoreTx<'_>, ino: Option<&u64>, to: u64) -> Checked<StoredInode> {
        let failed = |err| change_failed(&err);
        let ino = *ino.ok_or(NfsStat3::NoEnt)?;
        let moved = tx.inode(ino).map_err(failed)?.ok_or(NfsStat3::NoEnt)?;
        if !self.may_give_up_tree(tx, &moved).map_err(failed)? {
            return Err(NfsStat3::RoFs);
        }
        if moved.ftype == FType3::Dir && self.is_same_or_descendant(ino, to) {
            return Err(NfsStat3::Inval);
        }
        Ok(moved)
    }

    /// What a rename touches: the object under both names, and the one that it replaces.
    fn renames(
        tx: &StoreTx<'_>,
        moved: &StoredInode,
        existing: Option<u64>,
        (from_name, to_name): (&str, &str),
    ) -> space_core::Result<Touched> {
        let replaced = existing.map(|ino| tx.inode(ino)).transpose()?.flatten();
        let is_only_attributes = tx.is_attribute_file(from_name, moved)?
            && tx.is_attribute_file(to_name, moved)?
            && match &replaced {
                Some(replaced) => tx.is_attribute_file(to_name, replaced)?,
                None => true,
            };
        Ok(Touched::by(is_only_attributes))
    }

    /// Take the name of the object `existing` at `rel_path`, if there is one, for `moved`.
    fn overwrite(
        &self,
        tx: &mut StoreTx<'_>,
        (existing, rel_path): (Option<u64>, &str),
        moved: &StoredInode,
    ) -> Checked<Option<Overwritten>> {
        let failed = |err| change_failed(&err);
        let Some(ino) = existing else {
            return Ok(None);
        };
        assert_ne!(ino, moved.ino);
        let Some(mut existing) = tx.inode(ino).map_err(failed)? else {
            return Ok(None);
        };
        if !self.may_give_up(&existing) {
            return Err(NfsStat3::RoFs);
        }
        let mut hidden = Vec::new();
        match (existing.ftype == FType3::Dir, moved.ftype == FType3::Dir) {
            (true, false) => return Err(NfsStat3::IsDir),
            (false, true) => return Err(NfsStat3::NotDir),
            (true, true) => {
                let entries = tx.dirents(ino).map_err(failed)?;
                let found = Self::hidden_entries(tx, rel_path, entries).map_err(failed)?;
                hidden = found.ok_or(NfsStat3::NotEmpty)?;
                let now = self.store.next_monotonic_ns();
                tx.delete_contents(ino, now).map_err(failed)?;
                existing.nlink = 0;
            }
            (false, false) => existing.nlink = existing.nlink.saturating_sub(1),
        }
        let is_gone = existing.nlink == 0;
        let stored = if is_gone {
            tx.delete_inode(ino)
        } else {
            tx.put_inode(&existing)
        };
        stored.map_err(failed)?;
        Ok(Some(Overwritten {
            ino,
            is_gone,
            hidden,
        }))
    }

    /// Store the rename, and have the places of both objects known.
    fn finish_rename(
        &self,
        mut tx: StoreTx<'_>,
        [from, to]: [(u64, &str); 2],
        (from_rel, to_rel): (&String, &String),
        renamed: &Renamed,
        step: Step<'_>,
    ) -> Checked<()> {
        let moved = &renamed.moved;
        tx.put_inode(moved)
            .and_then(|()| self.publish_moved(&mut tx, moved, from_rel, to_rel))
            .and_then(|()| self.note_moved_content(&mut tx, moved, from_rel, to_rel))
            .and_then(|()| step.note(&mut tx))
            .and_then(|()| self.commit_edit(tx, &[from_rel, to_rel], renamed.touched))
            .map_err(|err| change_failed(&err))?;
        if let Some(overwritten) = &renamed.overwritten {
            self.forget_hidden(overwritten.ino, &overwritten.hidden);
            self.unlink_parent_ref(overwritten.ino, to.0, to.1, overwritten.is_gone);
        }
        self.move_parent_ref(moved.ino, from, to);
        Ok(())
    }
}

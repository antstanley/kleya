//! The trees of a local copy, and what is noted about the files that were written to the disk.

use super::{checked_path, file_type, invalid, rules, SpaceVfs};
use crate::{
    limits::TAKEN_BATCH_FILES,
    proto::FType3,
    storage::{DiskTree, OnDisk, Room, TreeRecord},
    vfs::QUARANTINE_PATH,
};
use space_core::{
    local_copy::{Noted, NotedFiles, Part, TreeState},
    model::QuarantineName,
    Result, SpaceError,
};
use std::collections::BTreeMap;

/// A file of the store that was written to the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenFile {
    /// Path relative to the tree.
    pub path: String,
    /// Inode number of the file whose content was written.
    pub ino: u64,
    /// Its [`content_ns`](crate::storage::StoredInode::content_ns) then.
    pub content_ns: u64,
    /// The file on the disk.
    pub noted: Noted,
}

impl SpaceVfs {
    /// The trees that a local copy has on the disk, or had when its daemon ended.
    pub fn disk_trees(&self) -> Result<BTreeMap<DiskTree, TreeState>> {
        self.store.disk_trees()
    }

    /// Give a tree another state, or none once nothing is left of it. Fails with `Validation` if
    /// it cannot follow the one that the tree has. A tree that is new again has nothing noted.
    ///
    /// The state, and every change before it, survives a power failure once this returns, so the
    /// tree can be moved on the disk.
    pub fn set_disk_tree(&self, tree: &DiskTree, to: Option<TreeState>) -> Result<()> {
        let _guard = self.lock_metadata();
        let mut tx = self.store.begin(Room::Reserve)?;
        tx.set_tree_state(tree, to)?;
        tx.commit()
    }

    /// Where the store has what was in `tree` when another host took the workspace: in the
    /// quarantine directory. `None` if it is still at its path, or if nothing of it is noted.
    pub fn quarantined_at(&self, tree: &DiskTree) -> Result<Option<String>> {
        let _guard = self.lock_metadata();
        match self.store.tree_record(tree)? {
            Some(record) => self.quarantine_of(tree, record),
            None => Ok(None),
        }
    }

    /// The same, for a tree with this `record`. The number of its placement tells it from trees
    /// of the workspace that were lost earlier.
    fn quarantine_of(&self, tree: &DiskTree, record: TreeRecord) -> Result<Option<String>> {
        let DiskTree::Workspace(workspace) = tree else {
            return Ok(None);
        };
        if !matches!(record.state, TreeState::Lost | TreeState::Ended) {
            return Ok(None);
        }
        let Some(dir) = self.lookup_rel_path(QUARANTINE_PATH)? else {
            return Ok(None);
        };
        let view = self.store.view()?;
        for (name, root) in view.dirents(dir)? {
            let parsed = name.parse::<QuarantineName>();
            if !parsed.is_ok_and(|name| name.workspace == *workspace) {
                continue;
            }
            for (_, ino) in view.dirents(root)? {
                let on_disk = view.named_inode(ino)?.on_disk;
                if on_disk.is_some_and(|it| it.placement == record.placement) {
                    return Ok(Some(format!("{QUARANTINE_PATH}/{name}")));
                }
            }
        }
        Ok(None)
    }

    /// Where the store has the file `full` of `tree`, which is a path below that of the tree.
    pub(super) fn stored_path(&self, tree: &DiskTree, full: String) -> Result<String> {
        let Some(root) = self.quarantined_at(tree)? else {
            return Ok(full);
        };
        let rest = full.strip_prefix(&tree.path()).unwrap_or(&full);
        Ok(format!("{root}{rest}"))
    }

    /// Everything that is noted about the files of `tree`, as it is at one moment. Nothing is, if
    /// the tree has no state.
    pub fn noted_files(&self, tree: &DiskTree) -> Result<NotedFiles> {
        let (record, root, view) = {
            let _guard = self.lock_metadata();
            let record = self.store.tree_record(tree)?;
            let moved = record.map(|record| self.quarantine_of(tree, record));
            let path = moved.transpose()?.flatten();
            let root = self.lookup_rel_path(&path.unwrap_or_else(|| tree.path()))?;
            (record, root, self.store.view()?)
        };
        let mut noted = NotedFiles::new();
        let (Some(record), Some(root)) = (record, root) else {
            return Ok(noted);
        };
        let ignore = self.current_ignore();
        let rules = rules(tree, &ignore);
        let mut waiting = vec![(root, String::new())];
        while let Some((dir, prefix)) = waiting.pop() {
            for (name, ino) in view.dirents(dir)? {
                let path = format!("{prefix}{name}");
                if matches!(rules.part(&path), Part::Foreign(_)) {
                    continue;
                }
                let inode = view.named_inode(ino)?;
                if inode.ftype == FType3::Dir {
                    waiting.push((ino, format!("{path}/")));
                }
                let on_disk = inode.on_disk;
                if let Some(file) = on_disk.filter(|it| it.placement == record.placement) {
                    noted.insert(path, file.noted);
                }
            }
        }
        Ok(noted)
    }

    /// Note the files that were written from the store to the disk. This is no edit.
    ///
    /// Fails with `Conflict` if the store has something else under a name by now, because the next
    /// pass would then take the older content from the disk over. Files are noted in several
    /// transactions, which are not durable before the next [`SpaceVfs::set_disk_tree`].
    pub fn note_written(&self, tree: &DiskTree, files: &[WrittenFile]) -> Result<()> {
        for batch in files.chunks(TAKEN_BATCH_FILES) {
            self.with_space(1, || {
                self.store.catch_up()?;
                self.note_batch(tree, batch)
            })?;
        }
        Ok(())
    }

    fn note_batch(&self, tree: &DiskTree, batch: &[WrittenFile]) -> Result<()> {
        assert!(!batch.is_empty() && batch.len() <= TAKEN_BATCH_FILES);
        let ignore = self.current_ignore();
        let room = (Room::Free, batch.len() as u64);
        let noted = self.change_in(
            room,
            |change| {
                let is_written = |state| matches!(state, TreeState::New | TreeState::Placed);
                let placement = change.placement(tree, is_written)?;
                for file in batch {
                    let full = checked_path(tree, &ignore, &file.path)?;
                    let mut inode = change.known(&full)?;
                    if (inode.ino, inode.content_ns) != (file.ino, file.content_ns) {
                        return Err(SpaceError::Conflict {
                            reason: format!(
                                "'{full}' has changed while it was written to the disk"
                            ),
                        });
                    }
                    let (state, is_dir) = (&file.noted.state, inode.ftype == FType3::Dir);
                    let is_whole = is_dir || state.size == inode.size;
                    if file_type(state.kind) != Some(inode.ftype) || !is_whole {
                        return Err(invalid(&file.path, "is not what the store has"));
                    }
                    if !is_dir && inode.nlink > 1 {
                        inode = change.separate(&full, &inode)?;
                    }
                    inode.on_disk = Some(OnDisk {
                        placement,
                        noted: file.noted,
                    });
                    change.change.tx.put_inode(&inode)?;
                }
                Ok(Some(()))
            },
            |tx, ()| tx.commit_unsynced().map(drop),
        );
        noted.map(drop)
    }
}

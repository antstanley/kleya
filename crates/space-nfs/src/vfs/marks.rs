//! Which changes by clients exist on this host only, and what a snapshot has covered of them.

use super::SpaceVfs;
use crate::{
    proto::FType3,
    storage::{EditMark, EditState, Room, StoreTx, StoredInode},
};
use space_core::{
    model::{UnpublishedArea, WorkspaceName},
    slices::{route_path, SliceRoute, SpaceIgnore},
    Result, SpaceError,
};
use std::{
    collections::BTreeSet,
    sync::{MutexGuard, PoisonError},
};

/// Files of a workspace whose content is in no confirmed snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnflushedContent {
    /// Number of files. One with several names counts once.
    pub files: u64,
    /// Their total size.
    pub bytes: u64,
}

/// What a change at a path has to mark. Virtual and read-only paths, and host-local scratch,
/// mark nothing.
fn edit_mark(rel_path: &str, ignore: &SpaceIgnore) -> Option<EditMark> {
    let top = rel_path.split('/').next().unwrap_or("");
    match top {
        "repo" => Some(EditMark::Area(UnpublishedArea::Repo)),
        "artifacts" => Some(EditMark::Area(UnpublishedArea::Artifacts)),
        "shared" => Some(EditMark::Area(UnpublishedArea::Shared)),
        "ws" => match route_path(rel_path, ignore) {
            SliceRoute::LeasedWorkspace(workspace) => Some(EditMark::Workspace(workspace)),
            _ => None,
        },
        _ => None,
    }
}

impl SpaceVfs {
    pub(super) fn no_mutation(&self) -> Result<MutexGuard<'_, ()>> {
        self.meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))
    }

    fn current_ignore(&self) -> SpaceIgnore {
        let ignore = self.ignore.read();
        ignore.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Use the patterns that decide which files of a workspace its snapshots contain.
    pub fn set_ignore(&self, ignore: SpaceIgnore) {
        let mut current = self.ignore.write().unwrap_or_else(PoisonError::into_inner);
        *current = ignore;
    }

    /// Commit what a client has changed at `rel_paths`, together with the marks that say so.
    pub(super) fn commit_edit(
        &self,
        mut tx: StoreTx<'_>,
        rel_paths: &[impl AsRef<str>],
    ) -> Result<()> {
        assert!(!rel_paths.is_empty());
        let ignore = self.current_ignore();
        let marks: BTreeSet<EditMark> = rel_paths
            .iter()
            .filter_map(|path| edit_mark(path.as_ref(), &ignore))
            .collect();
        if !marks.is_empty() {
            tx.update_edits(|edits| {
                // Every mark has to be set, whether or not one before it was new.
                marks.iter().filter(|mark| edits.mark(mark)).count() > 0
            })?;
        }
        tx.commit()
    }

    /// Count the content of a file or tree as changed if it was renamed into a workspace from
    /// where its snapshots did not contain it.
    pub(super) fn note_moved_content(
        &self,
        tx: &mut StoreTx<'_>,
        moved: &StoredInode,
        from_rel: &str,
        to_rel: &str,
    ) -> Result<()> {
        let ignore = self.current_ignore();
        let to = edit_mark(to_rel, &ignore);
        let is_new_there = matches!(to, Some(EditMark::Workspace(_)));
        if !is_new_there || to == edit_mark(from_rel, &ignore) {
            return Ok(());
        }
        let mut waiting = vec![moved.clone()];
        while let Some(mut inode) = waiting.pop() {
            match inode.ftype {
                FType3::Dir => {
                    for child in tx.dirents(inode.ino)?.into_values() {
                        waiting.extend(tx.inode(child)?);
                    }
                }
                FType3::Reg if inode.has_upper_extents => {
                    inode.content_ns = moved.ctime_ns;
                    tx.put_inode(&inode)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Begin a snapshot of `workspace`, and return the time until which it contains every edit.
    pub fn begin_capture(&self, workspace: &WorkspaceName) -> Result<u64> {
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        let captured_ns = self.store.next_monotonic_ns();
        tx.update_edits(|edits| edits.capture(workspace))?;
        tx.commit()?;
        Ok(captured_ns)
    }

    /// Whether `workspace` was edited after its last snapshot was begun.
    pub fn is_edited_since_capture(&self, workspace: &WorkspaceName) -> Result<bool> {
        Ok(self.store.edits()?.state(workspace) == EditState::Edited)
    }

    /// Count the files of `workspace` whose content is in no confirmed snapshot.
    pub fn unflushed_content(&self, workspace: &WorkspaceName) -> Result<UnflushedContent> {
        let stored_until = self.store.edits()?.stored_until_ns(workspace);
        let ignore = self.current_ignore();
        let mut found = UnflushedContent::default();
        let mut counted = BTreeSet::new();
        let root = format!("ws/{workspace}");
        let mut waiting: Vec<(u64, String)> = self
            .lookup_rel_path(&root)?
            .map(|ino| (ino, root))
            .into_iter()
            .collect();
        while let Some((ino, path)) = waiting.pop() {
            let is_scratch = matches!(route_path(&path, &ignore), SliceRoute::LocalScratch(_));
            let Some(inode) = self.store.get_inode(ino)?.filter(|_| !is_scratch) else {
                continue;
            };
            if inode.ftype == FType3::Dir {
                let children = self.store.get_dirents(ino)?.into_iter();
                waiting.extend(children.map(|(name, child)| (child, format!("{path}/{name}"))));
            } else if inode.has_upper_extents
                && inode.content_ns > stored_until
                && counted.insert(ino)
            {
                found.files += 1;
                found.bytes = found.bytes.saturating_add(inode.size);
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests;

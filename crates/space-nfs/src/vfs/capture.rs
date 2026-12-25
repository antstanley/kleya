//! What a flush reads of a workspace: its tree as it was at one moment.

use super::SpaceVfs;
use crate::{
    inode_locks::SharedInodeLock,
    storage::{ExtentList, ExtentPin, Room, StoreView, StoredInode},
};
use space_core::{model::WorkspaceName, Result};
use std::collections::BTreeSet;

/// The beginning of a snapshot.
///
/// The view is given up once the tree has been walked, and the pin once every file has been read.
/// Changes are possible all the time, and none of them is in the snapshot.
pub struct Capture {
    /// Every edit until this change time is in the snapshot.
    pub until_ns: u64,
    /// The tree.
    pub view: StoreView,
    /// Keeps the content of its files.
    pub pin: ExtentPin,
}

/// A file that nobody can change for as long as this exists.
pub struct HeldFile {
    /// The file as it is.
    pub inode: StoredInode,
    /// Where its content is, unless that is remote.
    pub extents: ExtentList,
    _lock: SharedInodeLock,
}

impl SpaceVfs {
    /// Begin a snapshot of `workspace`, and note that it contains every edit so far, also those of
    /// the shared areas if it is `with_areas`.
    pub fn begin_capture(&self, workspace: &WorkspaceName, with_areas: bool) -> Result<Capture> {
        self.settle_replaced(workspace)?;
        let capture = self.capture_now(workspace, with_areas)?;
        // One that was written to in between is an edit that the capture does not have.
        self.settle_replaced(workspace)?;
        Ok(capture)
    }

    fn capture_now(&self, workspace: &WorkspaceName, with_areas: bool) -> Result<Capture> {
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        let until_ns = self.store.next_monotonic_ns();
        tx.update_edits(|edits| {
            if with_areas {
                edits.capture_areas(workspace, until_ns);
            }
            edits.capture(workspace) || with_areas
        })?;
        // Writers do not wait for the disk here. The daemon makes this and every edit in the
        // snapshot durable before a lease names the snapshot.
        tx.commit_unsynced()?;
        let (view, pin) = self.store.pinned_view()?;
        self.edit_clock.forget(workspace, with_areas);
        Ok(Capture {
            until_ns,
            view,
            pin,
        })
    }

    /// Begin snapshots of the shared slices, and note that they contain every change of the shared
    /// areas so far.
    pub fn begin_shared_capture(&self) -> Result<Capture> {
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        let until_ns = self.store.next_monotonic_ns();
        tx.update_edits(|edits| edits.capture_for_roots(until_ns))?;
        // As above: the daemon makes this durable before it sends a root.
        tx.commit_unsynced()?;
        let (view, pin) = self.store.pinned_view()?;
        self.edit_clock.forget_areas();
        Ok(Capture {
            until_ns,
            view,
            pin,
        })
    }

    /// Note that the shared slices have every change of the shared areas until `until_ns`, except
    /// for what `left_out` names.
    pub fn confirm_shared(&self, until_ns: u64, left_out: BTreeSet<String>) -> Result<()> {
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        tx.update_edits(|edits| edits.confirm_for_roots(until_ns, left_out))?;
        tx.commit()
    }

    /// Note whether operations of `jj` wait for the workspaces to be flushed.
    pub fn set_operations_wait(&self, waits: bool) -> Result<()> {
        if self.store.edits()?.operations_wait() == waits {
            return Ok(());
        }
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        tx.update_edits(|edits| edits.set_operations_wait(waits))?;
        tx.commit()
    }

    /// Keep a file as it is, for a snapshot whose extents had to be given up. Returns `None` if it
    /// has been deleted. A deletion does not wait for this either.
    pub async fn hold_file(&self, ino: u64) -> Result<Option<HeldFile>> {
        let lock = self.inode_locks.shared(ino).await;
        let view = self.store.view()?;
        let Some(inode) = view.inode(ino)? else {
            return Ok(None);
        };
        let extents = view.extents(ino)?;
        Ok(Some(HeldFile {
            inode,
            extents,
            _lock: lock,
        }))
    }
}

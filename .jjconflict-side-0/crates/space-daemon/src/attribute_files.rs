//! Finds the attribute files of macOS in the store, which never leave this host.

use space_core::{
    attribute_files::{is_attribute_file, is_attribute_name},
    Result,
};
use space_nfs::{
    storage::{StoreView, StoredInode},
    SpaceVfs,
};
use std::{cell::Cell, collections::BTreeMap};
use tokio::runtime::Handle;

/// Tells them from files of the user. Only for a thread that may wait.
pub(crate) struct AttributeFiles<'a> {
    vfs: &'a SpaceVfs,
    view: &'a StoreView,
    /// Whether some content could not be fetched. Each further attempt could take as long.
    has_failed: Cell<bool>,
}

impl<'a> AttributeFiles<'a> {
    pub(crate) const fn new(vfs: &'a SpaceVfs, view: &'a StoreView) -> Self {
        Self {
            vfs,
            view,
            has_failed: Cell::new(false),
        }
    }

    /// Have the content fetched that will decide about these entries of a directory, as far as it
    /// is not on this host, so that [`Self::has`] need not wait for each of them in turn.
    pub(crate) fn prefetch(&self, entries: &BTreeMap<String, u64>) -> Result<()> {
        let mut unknown = Vec::new();
        for (name, ino) in entries.iter().filter(|(name, _)| is_attribute_name(name)) {
            let inode = self.view.named_inode(*ino)?;
            if self.view.is_attribute_file(name, &inode)?.is_none() {
                unknown.extend(inode.first_chunk());
            }
        }
        if !unknown.is_empty() && !self.has_failed.get() {
            self.vfs.flights().prefetch(&unknown);
        }
        Ok(())
    }

    /// Whether the file is one under `name`.
    ///
    /// The content of a file that an earlier version has stored may have to be fetched for that. If
    /// it cannot be, the file counts as one of the user, so that nothing of theirs is left out.
    pub(crate) fn has(&self, name: &str, inode: &StoredInode) -> Result<bool> {
        if let Some(known) = self.view.is_attribute_file(name, inode)? {
            return Ok(known);
        }
        let Some(first) = inode.first_chunk().filter(|_| !self.has_failed.get()) else {
            return Ok(false);
        };
        let read = Handle::current().block_on(self.vfs.flights().read_for_flush(&first));
        let Ok(Some(chunk)) = read else {
            self.has_failed.set(true);
            return Ok(false);
        };
        Ok(is_attribute_file(name, &chunk))
    }
}

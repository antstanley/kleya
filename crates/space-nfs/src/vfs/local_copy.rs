//! Remote content on its way into the local extents of a file that is about to be changed.

use crate::storage::EncryptedLocalStore;
use space_core::Result;
use tracing::warn;

/// Local extents that hold the remote content of a file while its inode still says that the
/// content is remote. They are deleted when this is dropped, unless [`LocalCopy::keep`] is called
/// for the change that makes the inode refer to them.
///
/// The exclusive lock of the inode must be held for as long as this exists.
#[must_use = "the copy is deleted when this is dropped"]
pub(super) struct LocalCopy<'a> {
    store: &'a EncryptedLocalStore,
    ino: u64,
    kept: bool,
}

impl<'a> LocalCopy<'a> {
    /// Write all of the content of `ino`, and nothing else. A copy that fails partway leaves
    /// nothing behind.
    pub(super) fn write(store: &'a EncryptedLocalStore, ino: u64, content: &[u8]) -> Result<Self> {
        let copy = Self {
            store,
            ino,
            kept: false,
        };
        // A change that was cut short may have left extents, also beyond the end of the content.
        store.delete_all_upper_extents(ino)?;
        store.write_upper_range(ino, 0, content)?;
        Ok(copy)
    }

    /// Leave the extents in place. Call this before the inode is stored, because a failed commit
    /// does not tell whether the inode refers to them.
    pub(super) fn keep(mut self) {
        assert!(!self.kept);
        self.kept = true;
    }
}

impl Drop for LocalCopy<'_> {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        if let Err(err) = self.store.delete_all_upper_extents(self.ino) {
            // Nothing refers to them, and the next change of the file writes them again.
            warn!(ino = self.ino, error = %err, "could not delete an unused local copy");
        }
    }
}

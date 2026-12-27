//! Which files of the store are attribute files of macOS (see [`space_core::attribute_files`]).
//!
//! The first bytes of a file decide, so each answer is read from the content, and holds for the
//! moment that it is read at. Only files with a fitting name are read.

use super::{EncryptedLocalStore, StoreTx, StoreView, StoredInode};
use crate::proto::FType3;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    attribute_files::{is_attribute_file, is_attribute_name, ATTRIBUTE_HEAD_BYTES},
    model::{Blake3Digest, InodePayload},
    Result,
};

impl StoredInode {
    /// The chunk that the content begins with, if a snapshot stores it in chunks.
    #[must_use]
    pub fn first_chunk(&self) -> Option<Blake3Digest> {
        self.stored_chunks().next().map(|(chunk, _)| chunk)
    }

    /// Whether the file is an attribute file under `name`. `local` reads so many bytes from the
    /// beginning of its extents. `None` if its content is not on this host.
    fn judge(
        &self,
        name: &str,
        store: &EncryptedLocalStore,
        local: impl FnOnce(usize) -> Result<Option<Vec<u8>>>,
    ) -> Result<Option<bool>> {
        if self.ftype != FType3::Reg || !is_attribute_name(name) {
            return Ok(Some(false));
        }
        let size = usize::try_from(self.size).unwrap_or(usize::MAX);
        let len = size.min(ATTRIBUTE_HEAD_BYTES);
        let head = if len == 0 {
            Some(Vec::new())
        } else if !self.is_remote() {
            local(len)?
        } else if let Some(InodePayload::Inline { data_b64 }) = &self.remote_payload {
            B64.decode(data_b64).ok()
        } else {
            let chunk = self.first_chunk();
            let cached = chunk.map(|chunk| store.get_cached_chunk(&chunk));
            cached.transpose()?.flatten()
        };
        let head = head.filter(|head| head.len() >= len);
        Ok(head.map(|head| is_attribute_file(name, &head[..len])))
    }
}

impl StoreTx<'_> {
    /// Whether a file, as this transaction has left it, is an attribute file under `name`. One
    /// whose content is not on this host counts as a file of the user.
    pub fn is_attribute_file(&self, name: &str, inode: &StoredInode) -> Result<bool> {
        let local = |len| {
            let mut head = self.read_extent(inode.ino, 0)?.unwrap_or_default();
            // What no extent has are zeros.
            head.resize(len, 0);
            Ok(Some(head))
        };
        let known = inode.judge(name, self.store, local)?;
        Ok(known.unwrap_or(false))
    }
}

impl StoreView {
    /// Whether a file of the view is an attribute file under `name`, or `None` if that cannot be
    /// told, because its content is not on this host.
    pub fn is_attribute_file(&self, name: &str, inode: &StoredInode) -> Result<Option<bool>> {
        let local = |len| {
            let extents = self.extents(inode.ino)?;
            let head = self.store.read_extents(inode.ino, &extents, 0, len)?;
            if head.is_some() {
                return Ok(head);
            }
            // The extent of the view has been replaced since. What is there now is as good.
            let now = self.store.read_local(inode.ino, 0, len)?;
            Ok(now.and_then(|(_, head)| head))
        };
        inode.judge(name, &self.store, local)
    }
}

impl EncryptedLocalStore {
    /// Whether the file `ino` is an attribute file now under `name`. One whose content is not on
    /// this host counts as a file of the user.
    pub(crate) fn is_attribute_file(&self, name: &str, ino: u64) -> Result<bool> {
        if !is_attribute_name(name) {
            return Ok(false);
        }
        let Some((inode, head)) = self.read_local(ino, 0, ATTRIBUTE_HEAD_BYTES)? else {
            return Ok(false);
        };
        let known = inode.judge(name, self, |_| Ok(head))?;
        Ok(known.unwrap_or(false))
    }
}

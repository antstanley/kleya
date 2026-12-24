//! Files whose content is about to lose its place in the bucket.
//!
//! The content of a file that nobody has changed here is in the bucket only, for as long as a
//! snapshot names it. If the file was moved to where no snapshot contains it, the next snapshot
//! no longer does. Its content then has to be stored with the file.

use super::SpaceVfs;
use crate::{
    inode_locks::ExclusiveInodeLock,
    storage::{Room, StoreTx, StoredInode},
};
use space_core::{
    model::{Blake3Digest, InodePayload},
    Result, SpaceError,
};
use std::collections::BTreeSet;

/// A file whose content is in the bucket and not in the local store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    /// Its inode number.
    pub ino: u64,
    /// Path of each of its names.
    pub names: Vec<String>,
}

impl StoredInode {
    /// Chunks that the content consists of, in order. None if the content is here.
    pub(crate) fn remote_chunks(&self) -> Vec<Blake3Digest> {
        match &self.remote_payload {
            Some(_) if !self.is_remote() => Vec::new(),
            Some(InodePayload::SingleChunk { blake3 }) => vec![*blake3],
            Some(InodePayload::Chunked { .. }) => {
                let manifest = self.remote_manifest.iter().flatten();
                manifest.map(|chunk| chunk.blake3).collect()
            }
            _ => Vec::new(),
        }
    }
}

impl SpaceVfs {
    /// Files whose content is in the bucket only and has a chunk in `chunks`.
    pub fn remote_files_with(&self, chunks: &BTreeSet<Blake3Digest>) -> Result<Vec<RemoteFile>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        let found = self.store.remote_inodes_with(chunks)?;
        // No rename may run in between, or a file could seem to have a name that it never had.
        let _guard = self.no_mutation()?;
        let files = found.into_iter().map(|ino| RemoteFile {
            ino,
            names: self.names_of(ino),
        });
        Ok(files.collect())
    }

    /// Store the content of a file with it. Nothing that a client can see changes. Returns
    /// `false`, and stores nothing, if the content exists nowhere any more.
    ///
    /// Fails with the error of the hydrator if that cannot tell.
    pub async fn store_content(&self, ino: u64) -> Result<bool> {
        let lock = self.inode_locks.exclusive(ino).await;
        let Some(inode) = self.store.get_inode(ino)?.filter(StoredInode::is_remote) else {
            return Ok(true);
        };
        let stored = self.copy_chunks(&lock, &inode).await;
        if !matches!(stored, Ok(true)) {
            // They are not read while the file is remote, and any change removes them first.
            let clear = |tx: &mut StoreTx<'_>, _: &mut _| tx.write_whole(ino, Some(b""));
            if let Err(error) = self.change_remote(&lock, Room::Reserve, clear) {
                tracing::warn!(%error, "a part of a file stays until the store is opened again");
            }
        }
        stored
    }

    /// Copy the content into extents chunk by chunk, because it need not fit into memory. The
    /// file stays remote until the last one is stored.
    async fn copy_chunks(&self, lock: &ExclusiveInodeLock, inode: &StoredInode) -> Result<bool> {
        let mut copied = 0;
        self.change_remote(lock, Room::Free, |tx, _| {
            tx.write_whole(lock.ino(), Some(b""))
        })?;
        for digest in inode.remote_chunks() {
            let chunk = match self.store.get_cached_chunk(&digest) {
                Ok(Some(cached)) => Some(cached),
                _ => self.hydrator.fetch_chunk(&digest).await?,
            };
            let Some(chunk) = chunk else {
                return Ok(false);
            };
            self.change_remote(lock, Room::Free, |tx, _| {
                tx.write_extents(lock.ino(), copied, &chunk)
            })?;
            copied += chunk.len() as u64;
        }
        if copied != inode.size {
            return Err(SpaceError::Validation {
                reason: format!("the chunks of a file of {} bytes have {copied}", inode.size),
            });
        }
        // No snapshot that was begun before this contains the file.
        let now = self.store.next_monotonic_ns();
        self.change_remote(lock, Room::Free, |tx, current| {
            assert_eq!(current.size, copied);
            current.has_upper_extents = true;
            current.content_ns = now;
            tx.put_inode(current)
        })?;
        Ok(true)
    }

    /// Commit `change` to a locked file, unless it has been deleted.
    fn change_remote(
        &self,
        lock: &ExclusiveInodeLock,
        room: Room,
        change: impl FnOnce(&mut StoreTx<'_>, &mut StoredInode) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(room)?;
        let Some(mut inode) = tx.inode(lock.ino())? else {
            return Ok(());
        };
        assert!(inode.is_remote());
        change(&mut tx, &mut inode)?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests;

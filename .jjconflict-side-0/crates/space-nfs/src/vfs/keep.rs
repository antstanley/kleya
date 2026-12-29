//! Files whose content is about to lose its place in the bucket.
//!
//! The content of a file that nobody has changed here is in the bucket only, for as long as a
//! snapshot names it. If the file was moved to where no snapshot contains it, the next snapshot
//! no longer does. Its content then has to be stored with the file.

use super::SpaceVfs;
use crate::{
    flights::in_order,
    inode_locks::ExclusiveInodeLock,
    storage::{Room, StoreTx, StoredInode},
    volume::is_out_of_space,
};
use space_core::{
    limits::HYDRATION_FILE_INFLIGHT_MAX,
    model::{Blake3Digest, InodePayload},
    Result, SpaceError,
};
use std::{collections::BTreeSet, sync::Arc};

/// A file whose content is in the bucket and not in the local store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    /// Its inode number.
    pub ino: u64,
    /// Path of each of its names.
    pub names: Vec<String>,
}

/// What has become of a file whose content was to be stored with it.
#[derive(Debug, Clone)]
pub enum Kept {
    /// The content is in the local store, or the file has been deleted meanwhile.
    Here,
    /// The content exists nowhere any more.
    Nowhere,
    /// The content could not be read, for this reason.
    Unreadable(Arc<SpaceError>),
}

/// Why the copy of a file was not finished.
enum Unfinished {
    Content(Kept),
    /// The local store has failed.
    Store(SpaceError),
}

impl From<SpaceError> for Unfinished {
    fn from(err: SpaceError) -> Self {
        Self::Store(err)
    }
}

impl StoredInode {
    /// Chunks that the stored content consists of, in order, and the length of each. None if the
    /// content is not stored, or is part of the snapshot itself.
    pub(crate) fn stored_chunks(&self) -> impl Iterator<Item = (Blake3Digest, u64)> + '_ {
        let single = match &self.remote_payload {
            Some(InodePayload::SingleChunk { blake3 }) => Some((*blake3, self.size)),
            _ => None,
        };
        let is_chunked = matches!(self.remote_payload, Some(InodePayload::Chunked { .. }));
        let manifest = self.remote_manifest.iter().filter(move |_| is_chunked);
        let chunks = manifest.flat_map(|manifest| manifest.iter());
        single
            .into_iter()
            .chain(chunks.map(|chunk| (chunk.blake3, u64::from(chunk.len))))
    }

    /// Chunks that the content consists of, in order. None if the content is here.
    pub(crate) fn remote_chunks(&self) -> Vec<Blake3Digest> {
        let chunks = self.placed_chunks().filter(|_| self.is_remote());
        chunks.map(|(_, chunk)| chunk).collect()
    }

    /// The chunks of [`Self::stored_chunks`], each with the byte at which it begins.
    pub(crate) fn placed_chunks(&self) -> impl Iterator<Item = (u64, Blake3Digest)> + '_ {
        let mut end = 0;
        self.stored_chunks().map(move |(chunk, len)| {
            end += len;
            (end - len, chunk)
        })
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

    /// Store the content of a file with it. Nothing that a client can see changes. If the content
    /// cannot be had, nothing is stored.
    ///
    /// Once it says that the content is here, that survives a power failure, because the next
    /// snapshot, and with it the bucket, can be without the content. Fails if the local store
    /// does, and if the chunks do not make up the file.
    pub async fn store_content(&self, ino: u64) -> Result<Kept> {
        match self.store_content_durably(ino).await {
            Err(err) if is_out_of_space(&err) && self.reclaim_at_once(1, Some(ino)) => {
                self.store_content_durably(ino).await
            }
            done => done,
        }
    }

    async fn store_content_durably(&self, ino: u64) -> Result<Kept> {
        let kept = self.store_content_once(ino).await?;
        if matches!(kept, Kept::Here) {
            // Also if it was here before, because an earlier attempt can have ended before this.
            self.store.synced().await?;
        }
        Ok(kept)
    }

    async fn store_content_once(&self, ino: u64) -> Result<Kept> {
        let lock = self.inode_locks.exclusive(ino).await;
        let _wait = lock.wait_long();
        let Some(inode) = self.store.get_inode(ino)?.filter(StoredInode::is_remote) else {
            return Ok(Kept::Here);
        };
        let Err(unfinished) = self.copy_chunks(&lock, &inode).await else {
            return Ok(Kept::Here);
        };
        // They are not read while the file is remote, and any change removes them first.
        let clear = |tx: &mut StoreTx<'_>, _: &mut _| tx.write_whole(ino, Some(b""));
        if let Err(error) = self.change_remote(&lock, Room::Reserve, clear) {
            tracing::warn!(%error, "a part of a file stays until the store is opened again");
        }
        match unfinished {
            Unfinished::Content(kept) => Ok(kept),
            Unfinished::Store(err) => Err(err),
        }
    }

    /// Copy the content into extents chunk by chunk, because it need not fit into memory. The
    /// file stays remote until the last one is stored.
    async fn copy_chunks(
        &self,
        lock: &ExclusiveInodeLock,
        inode: &StoredInode,
    ) -> std::result::Result<(), Unfinished> {
        let mut copied = 0;
        self.change_remote(lock, Room::Free, |tx, _| {
            tx.write_whole(lock.ino(), Some(b""))
        })?;
        let mut digests = inode.remote_chunks().into_iter();
        let next = || {
            let digest = digests.next()?;
            Some(async move {
                match self.flights.read_for_flush(&digest).await {
                    Ok(Some(chunk)) => Ok(chunk),
                    Ok(None) => Err(Unfinished::Content(Kept::Nowhere)),
                    Err(err) => Err(Unfinished::Content(Kept::Unreadable(err))),
                }
            })
        };
        let store = |chunk: Arc<Vec<u8>>| {
            self.change_remote(lock, Room::Free, |tx, _| {
                tx.write_extents(lock.ino(), copied, &chunk)
            })?;
            copied += chunk.len() as u64;
            Ok(())
        };
        in_order(HYDRATION_FILE_INFLIGHT_MAX, next, store).await?;
        if copied != inode.size {
            return Err(Unfinished::Store(SpaceError::Validation {
                reason: format!("the chunks of a file of {} bytes have {copied}", inode.size),
            }));
        }
        // No snapshot that was begun before this contains the file.
        let now = self.store.next_monotonic_ns();
        self.change_remote(lock, Room::Free, |tx, current| {
            assert_eq!(current.size, copied);
            current.has_extents = true;
            current.content_ns = now;
            tx.put_inode(current)
        })?;
        Ok(())
    }

    /// Commit `change` to a locked file, unless it has been deleted. It is not durable yet.
    fn change_remote(
        &self,
        lock: &ExclusiveInodeLock,
        room: Room,
        change: impl FnOnce(&mut StoreTx<'_>, &mut StoredInode) -> Result<()>,
    ) -> Result<()> {
        {
            let _guard = self.no_mutation()?;
            let mut tx = self.store.begin(room)?;
            let Some(mut inode) = tx.inode(lock.ino())? else {
                return Ok(());
            };
            assert!(inode.is_remote());
            change(&mut tx, &mut inode)?;
            tx.commit_unsynced()?;
        }
        self.store.catch_up()
    }
}

#[cfg(test)]
mod tests;

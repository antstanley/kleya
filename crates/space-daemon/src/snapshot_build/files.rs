//! Reads the files of a capture, cuts them into chunks, and bundles the new ones into packlets.
//!
//! This runs on a thread of its own. It is at most one packlet ahead of the upload, so memory
//! does not follow the size of the files.

use super::{
    stopped,
    tree::{FileRead, FileSource, FileToRead},
};
use space_core::{
    chunker::next_cut,
    crypto::SpaceDomainKeys,
    limits::{CHUNK_MAX_BYTES, MODE_MASK, PACKLET_TARGET_BYTES, SINGLE_CHUNK_BYTES_MAX},
    merkle::{build_file_entry, hash_manifest},
    model::{Blake3Digest, ChunkRef, InodePayload, WorkspaceName},
    packlet::{EncodedPacklet, PackletBuilder},
    Result, SpaceError,
};
use space_nfs::{
    storage::{ExtentPin, StoredInode},
    SpaceVfs,
};
use std::{collections::BTreeSet, sync::Arc};
use tokio::{runtime::Handle, sync::mpsc};

/// Bytes that are read from a large file at a time. There are always enough of them to find the
/// end of the next chunk.
const READ_AHEAD_BYTES: usize = 4 * CHUNK_MAX_BYTES;
const _: () = assert!(READ_AHEAD_BYTES >= 2 * CHUNK_MAX_BYTES);
const _: () = assert!(READ_AHEAD_BYTES < PACKLET_TARGET_BYTES);

/// Mode of a file that is only in the snapshot.
const MADE_FILE_MODE: u32 = 0o644;

/// How a snapshot stores the content of a file, and its chunks if it has more than one.
type Stored = (InodePayload, Option<Arc<Vec<ChunkRef>>>);

/// Everything that the thread needs. The keys are gone when it ends.
pub(super) struct FileReader {
    pub(super) vfs: Arc<SpaceVfs>,
    pub(super) workspace: WorkspaceName,
    pub(super) keys: Arc<SpaceDomainKeys>,
    pub(super) pin: Arc<ExtentPin>,
    /// Digests that need no upload, because the snapshot may name them as they are.
    pub(super) carry: Option<Arc<BTreeSet<Blake3Digest>>>,
    /// Digests that are uploaded or on their way.
    pub(super) uploaded: BTreeSet<Blake3Digest>,
    pub(super) builder: PackletBuilder,
    /// Ends the thread when the other side is dropped.
    pub(super) packlets: mpsc::Sender<EncodedPacklet>,
}

impl FileReader {
    /// Read `files`, and hand over every packlet with a chunk that the bucket may lack.
    pub(super) fn run(mut self, files: &[FileToRead]) -> Result<Vec<FileRead>> {
        let mut read = Vec::with_capacity(files.len());
        for file in files {
            if self.packlets.is_closed() {
                return Err(stopped());
            }
            read.push(self.read(file)?);
            if let Some(ino) = file.ino() {
                self.pin.release(ino);
            }
        }
        if !self.builder.is_empty() {
            self.send()?;
        }
        assert_eq!(read.len(), files.len());
        Ok(read)
    }

    fn read(&mut self, file: &FileToRead) -> Result<FileRead> {
        let (inode, extents) = match &file.source {
            FileSource::Extents { inode, extents } => (inode, extents),
            FileSource::Made(content) => return self.read_made(content),
        };
        if let Some(read) = self.read_extents(inode, extents)? {
            return Ok(read);
        }
        // The volume was full, and what was kept for this snapshot is gone. Nobody can change
        // the file as it is now until it has been read.
        let vfs = Arc::clone(&self.vfs);
        let held = Handle::current().block_on(vfs.hold_file(inode.ino))?;
        let held = held.filter(|held| held.inode.has_extents);
        let read = match &held {
            Some(held) => self.read_extents(&held.inode, &held.extents)?,
            None => None,
        };
        read.ok_or_else(|| SpaceError::FlushIncomplete {
            workspace: self.workspace.clone(),
            reason: format!(
                "'{}' was replaced while the volume was full; the flush is repeated",
                file.path
            ),
        })
    }

    fn read_made(&mut self, content: &[u8]) -> Result<FileRead> {
        // The name is not part of the content, but has to be a valid one.
        let indexed = build_file_entry("file", MADE_FILE_MODE, 0, content)?;
        for (digest, chunk) in &indexed.chunks {
            self.offer(*digest, chunk)?;
        }
        Ok(FileRead {
            ino: None,
            mode: MADE_FILE_MODE,
            size: indexed.entry.size,
            mtime_ns: 0,
            content_ns: 0,
            payload: indexed.entry.payload,
            manifest: indexed.manifest.map(|(_, chunks)| Arc::new(chunks)),
        })
    }

    /// Read a file from `extents`, or return `None` if one of them has been given up.
    fn read_extents(
        &mut self,
        inode: &StoredInode,
        extents: &[(u64, u64)],
    ) -> Result<Option<FileRead>> {
        let content = if inode.size <= SINGLE_CHUNK_BYTES_MAX as u64 {
            self.read_small(inode, extents)?
        } else {
            self.read_large(inode, extents)?
        };
        Ok(content.map(|(payload, manifest)| FileRead {
            ino: Some(inode.ino),
            mode: inode.mode & MODE_MASK,
            size: inode.size,
            mtime_ns: inode.mtime_ns,
            content_ns: inode.content_ns,
            payload,
            manifest,
        }))
    }

    fn read_small(
        &mut self,
        inode: &StoredInode,
        extents: &[(u64, u64)],
    ) -> Result<Option<Stored>> {
        let len = usize::try_from(inode.size).unwrap_or(usize::MAX);
        let store = self.vfs.store();
        let Some(bytes) = store.read_extents(inode.ino, extents, 0, len)? else {
            return Ok(None);
        };
        // The name is not part of the content, but has to be a valid one.
        let indexed = build_file_entry("file", 0, 0, &bytes)?;
        assert!(indexed.manifest.is_none());
        for (digest, chunk) in indexed.chunks {
            self.offer(digest, &chunk)?;
        }
        Ok(Some((indexed.entry.payload, None)))
    }

    fn read_large(
        &mut self,
        inode: &StoredInode,
        extents: &[(u64, u64)],
    ) -> Result<Option<Stored>> {
        let mut chunks: Vec<ChunkRef> = Vec::new();
        let mut buffer: Vec<u8> = Vec::with_capacity(READ_AHEAD_BYTES);
        let (mut offset, mut begin) = (0_u64, 0_usize);
        while offset < inode.size {
            let ahead = offset + (buffer.len() - begin) as u64;
            if buffer.len() - begin < CHUNK_MAX_BYTES && ahead < inode.size {
                // A large file that is stored already sends nothing for a long time.
                if self.packlets.is_closed() {
                    return Err(stopped());
                }
                buffer.drain(..begin);
                begin = 0;
                let left = usize::try_from(inode.size - ahead).unwrap_or(usize::MAX);
                let len = left.min(READ_AHEAD_BYTES - buffer.len());
                let store = self.vfs.store();
                let Some(more) = store.read_extents(inode.ino, extents, ahead, len)? else {
                    return Ok(None);
                };
                buffer.extend_from_slice(&more);
            }
            let len = next_cut(&buffer[begin..]);
            let chunk = &buffer[begin..begin + len];
            let blake3 = Blake3Digest::hash(chunk);
            self.offer(blake3, chunk)?;
            chunks.push(ChunkRef {
                offset,
                len: u32::try_from(len).unwrap_or(u32::MAX),
                blake3,
            });
            begin += len;
            offset += len as u64;
        }
        assert_eq!(offset, inode.size);
        let manifest_blake3 = hash_manifest(&chunks)?;
        let payload = InodePayload::Chunked { manifest_blake3 };
        Ok(Some((payload, Some(Arc::new(chunks)))))
    }

    /// Put a chunk into the next packlet, unless the bucket has it.
    fn offer(&mut self, digest: Blake3Digest, chunk: &[u8]) -> Result<()> {
        let is_carried = self.carry.as_ref();
        let is_carried = is_carried.is_some_and(|carry| carry.contains(&digest));
        if is_carried || !self.uploaded.insert(digest) {
            return Ok(());
        }
        let size = self.builder.approx_bytes().saturating_add(chunk.len());
        if !self.builder.is_empty() && size > PACKLET_TARGET_BYTES {
            self.send()?;
        }
        self.builder.push_chunk(digest, chunk.to_vec())
    }

    fn send(&mut self) -> Result<()> {
        let packlet = std::mem::take(&mut self.builder).finish(&self.keys)?;
        let sent = self.packlets.blocking_send(packlet);
        sent.map_err(|_| stopped())
    }
}

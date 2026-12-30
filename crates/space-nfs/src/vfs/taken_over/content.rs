//! What was read of a file on the disk, until it is stored under its name.

use super::{checked_path, SpaceVfs};
use crate::{
    limits::TAKEN_MEMORY_BYTES_MAX,
    proto::FType3,
    storage::{DiskTree, Room, StoredInode},
    vfs::NewObject,
    volume::is_out_of_space,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use nix::errno::Errno;
use space_core::{
    limits::{CHUNK_MAX_BYTES, FILE_BYTES_MAX, LOCAL_EXTENT_BYTES},
    local_copy::DiskState,
    model::{Blake3Digest, InodePayload},
    Result, SpaceError,
};
use std::io::{Cursor, ErrorKind, Read, Seek};
use tracing::warn;

/// Content of a file on the disk. If it is dropped before it has a name, it is deleted.
pub struct DiskContent<'v> {
    vfs: &'v SpaceVfs,
    pub(super) held: Held,
    /// Bytes that the file on the disk had.
    read: u64,
    /// Whether the store has it under a name, so that it stays.
    pub(super) has_name: bool,
}

pub(super) enum Held {
    /// The store had it already in this version of this inode.
    Same { ino: u64, content_ns: u64 },
    /// It is small.
    Memory(Vec<u8>),
    /// It is in extents of an inode that has no name.
    Staged(NewObject),
}

impl std::fmt::Debug for DiskContent<'_> {
    /// Says nothing of the content itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let held = match &self.held {
            Held::Same { .. } => "same",
            Held::Memory(_) => "memory",
            Held::Staged(_) => "staged",
        };
        let mut said = f.debug_struct("DiskContent");
        said.field("held", &held).field("read", &self.read).finish()
    }
}

impl DiskContent<'_> {
    /// Whether the store has the same content under this name already.
    #[must_use]
    pub const fn is_unchanged(&self) -> bool {
        matches!(self.held, Held::Same { .. })
    }

    /// Bytes that were read of the file.
    #[must_use]
    pub const fn bytes_read(&self) -> u64 {
        self.read
    }

    /// Size that it has in the store.
    pub(super) const fn len(&self) -> u64 {
        match &self.held {
            Held::Same { .. } => self.read,
            Held::Memory(data) => data.len() as u64,
            Held::Staged(object) => object.len,
        }
    }

    pub(super) const fn memory_bytes(&self) -> u64 {
        match &self.held {
            Held::Memory(data) => data.len() as u64,
            Held::Same { .. } | Held::Staged(_) => 0,
        }
    }
}

impl Drop for DiskContent<'_> {
    fn drop(&mut self) {
        let Held::Staged(object) = &self.held else {
            return;
        };
        if self.has_name {
            return;
        }
        if let Err(error) = self.vfs.discard(object.ino) {
            warn!(%error, "content without a name keeps its space until the store is opened again");
        }
    }
}

/// Read until `piece` is full or the source ends. Returns how much was read.
fn fill(source: &mut impl Read, piece: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < piece.len() {
        match source.read(&mut piece[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    assert!(filled <= piece.len());
    Ok(filled)
}

fn length(bytes: u64, max: usize) -> usize {
    usize::try_from(bytes).map_or(max, |bytes| bytes.min(max))
}

/// Whether `source` goes on with these chunks, given by digest and length.
pub(super) fn has_chunks(
    source: &mut impl Read,
    size: u64,
    chunks: impl Iterator<Item = (Blake3Digest, u64)>,
) -> Result<bool> {
    let mut compared = 0;
    for (digest, len) in chunks {
        if len > CHUNK_MAX_BYTES as u64 {
            return Ok(false);
        }
        let mut piece = vec![0; length(len, CHUNK_MAX_BYTES)];
        if fill(source, &mut piece)? < piece.len() || Blake3Digest::hash(&piece) != digest {
            return Ok(false);
        }
        compared += len;
    }
    Ok(compared == size)
}

impl SpaceVfs {
    /// Read the file at `path` in `tree` from the disk. `before` are its attributes from before
    /// that. Not more than its size then is read, so a file that grows all the time ends too.
    ///
    /// `source` is at the beginning of the file. If the store has the same content already, it is
    /// only compared. Whoever finds that the file has changed meanwhile drops the result.
    pub fn read_from_disk<R: Read + Seek>(
        &self,
        tree: &DiskTree,
        path: &str,
        before: &DiskState,
        source: &mut R,
    ) -> Result<DiskContent<'_>> {
        let size = before.size;
        if size > FILE_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "file of the local copy",
                bytes: usize::try_from(size).unwrap_or(usize::MAX),
                max: usize::try_from(FILE_BYTES_MAX).unwrap_or(usize::MAX),
            });
        }
        let full = checked_path(tree, &self.current_ignore(), path)?;
        let there = self.stored_file(&full)?;
        let (held, read) = if size <= TAKEN_MEMORY_BYTES_MAX {
            self.read_small(&full, size, there.as_ref(), source)?
        } else if self.is_stored(there.as_ref(), size, source)? {
            (same(there.as_ref()), size)
        } else {
            source.rewind()?;
            return self.stage(size, source);
        };
        assert!(read <= size);
        Ok(DiskContent {
            vfs: self,
            held,
            read,
            has_name: false,
        })
    }

    /// Whether the store has the content of `source`, which has `size` bytes, for the file at
    /// `path` in `tree`. Nothing is stored.
    pub fn has_content(
        &self,
        tree: &DiskTree,
        path: &str,
        size: u64,
        source: &mut impl Read,
    ) -> Result<bool> {
        let full = checked_path(tree, &self.current_ignore(), path)?;
        let there = self.stored_file(&self.stored_path(tree, full.clone())?)?;
        if size > TAKEN_MEMORY_BYTES_MAX {
            return self.is_stored(there.as_ref(), size, source);
        }
        let (held, read) = self.read_small(&full, size, there.as_ref(), source)?;
        Ok(read == size && matches!(held, Held::Same { .. }))
    }

    fn stored_file(&self, full: &str) -> Result<Option<StoredInode>> {
        let there = self.lookup_rel_path(full)?;
        let there = there.map(|ino| self.store.get_inode(ino)).transpose()?;
        Ok(there.flatten().filter(|inode| inode.ftype == FType3::Reg))
    }

    fn read_small(
        &self,
        full: &str,
        size: u64,
        there: Option<&StoredInode>,
        source: &mut impl Read,
    ) -> Result<(Held, u64)> {
        let mut data = vec![0; length(size, usize::MAX)];
        let read = fill(source, &mut data)?;
        data.truncate(read);
        // As on a mount, the links between a worktree and the repository do not name this host.
        let data = self.maybe_normalize_git_worktree_bytes(full, 0, &data);
        let stored = data.len() as u64;
        let is_same = self.is_stored(there, stored, &mut Cursor::new(&data))?;
        let held = if is_same {
            same(there)
        } else {
            Held::Memory(data)
        };
        Ok((held, read as u64))
    }

    /// Whether the store has the content of `source`, which has `size` bytes, in `there`. Content
    /// that cannot be read from the store is not the same, so that the disk replaces it.
    fn is_stored(
        &self,
        there: Option<&StoredInode>,
        size: u64,
        source: &mut impl Read,
    ) -> Result<bool> {
        let Some(inode) = there.filter(|inode| inode.size == size) else {
            return Ok(false);
        };
        let compared = if inode.is_remote() {
            Self::has_remote_content(inode, source)
        } else {
            self.has_local_content(inode, source)
        };
        unless_unreadable(compared, inode.ino)
    }

    fn has_remote_content(inode: &StoredInode, source: &mut impl Read) -> Result<bool> {
        if let Some(InodePayload::Inline { data_b64 }) = &inode.remote_payload {
            let Ok(stored) = B64.decode(data_b64) else {
                return Ok(false);
            };
            let mut data = vec![0; stored.len()];
            let read = fill(source, &mut data)?;
            return Ok(read as u64 == inode.size && data == stored);
        }
        has_chunks(source, inode.size, inode.stored_chunks())
    }

    fn has_local_content(&self, inode: &StoredInode, source: &mut impl Read) -> Result<bool> {
        let mut piece = vec![0; LOCAL_EXTENT_BYTES];
        let mut offset = 0;
        while offset < inode.size {
            let len = length(inode.size - offset, LOCAL_EXTENT_BYTES);
            if fill(source, &mut piece[..len])? < len {
                return Ok(false);
            }
            // The extents can be given up meanwhile, and would then seem to hold zeros.
            let stored = self.store.read_local(inode.ino, offset, len)?;
            let Some((now, Some(stored))) = stored else {
                return Ok(false);
            };
            if now.content_ns != inode.content_ns || stored != piece[..len] {
                return Ok(false);
            }
            offset += len as u64;
        }
        Ok(true)
    }

    /// Store at most `size` bytes of `source` where nobody sees them.
    fn stage(&self, size: u64, source: &mut impl Read) -> Result<DiskContent<'_>> {
        let object = self.with_space(1, || self.begin_unnamed())?;
        let mut content = DiskContent {
            vfs: self,
            held: Held::Staged(object),
            read: 0,
            has_name: false,
        };
        let mut piece = vec![0; LOCAL_EXTENT_BYTES];
        while content.read < size {
            let len = length(size - content.read, LOCAL_EXTENT_BYTES);
            let filled = fill(source, &mut piece[..len])?;
            if let Held::Staged(object) = &mut content.held {
                let data = &piece[..filled];
                self.with_space(len as u64, || self.append_object(object, data))?;
            }
            content.read += filled as u64;
            if filled < len {
                break;
            }
        }
        assert_eq!(content.read, content.len());
        Ok(content)
    }

    /// Do `work`, and once more if the volume had no room for `bytes` and some was made.
    pub(super) fn with_space<T>(
        &self,
        bytes: u64,
        mut work: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        match work() {
            Err(err) if is_out_of_space(&err) && self.reclaim_at_once(bytes, None) => work(),
            done => done,
        }
    }

    /// Begin a file that no directory names. It has no links until it gets a name.
    fn begin_unnamed(&self) -> Result<NewObject> {
        let mut tx = self.store.begin(Room::Free)?;
        let now_ns = self.store.next_monotonic_ns();
        let ino = tx.alloc_ino()?;
        let mut inode = self.new_inode(ino, FType3::Reg, 0, now_ns);
        inode.nlink = 0;
        tx.put_inode(&inode)?;
        tx.commit_unsynced()?;
        Ok(NewObject { ino, len: 0 })
    }

    /// Delete a file that has not got a name. One that has got it all the same stays.
    fn discard(&self, ino: u64) -> Result<()> {
        let mut tx = self.store.begin(Room::Reserve)?;
        let inode = tx.inode(ino)?.filter(|inode| inode.nlink == 0);
        if inode.is_none() {
            return Ok(());
        }
        tx.delete_inode(ino)?;
        tx.commit_unsynced().map(drop)
    }
}

/// Whether an error says that the daemon has no room for another file or for memory, and so nothing
/// about the file.
fn is_of_the_daemon(error: &SpaceError) -> bool {
    let SpaceError::Io(error) = error else {
        return false;
    };
    let errno = error.raw_os_error().map(Errno::from_raw);
    matches!(errno, Some(Errno::EMFILE | Errno::ENFILE | Errno::ENOMEM))
}

/// What the comparison with the file `ino` of the store has found. If the store cannot read it, it
/// is not the same. A daemon that could not even try says nothing: every file would count as an
/// edit that nobody has made.
fn unless_unreadable(compared: Result<bool>, ino: u64) -> Result<bool> {
    match compared {
        Err(error) if !is_of_the_daemon(&error) => {
            warn!(ino, %error, "a file could not be compared with the store");
            Ok(false)
        }
        compared => compared,
    }
}

/// The version of the file that was compared.
fn same(there: Option<&StoredInode>) -> Held {
    there.map_or(Held::Memory(Vec::new()), |inode| Held::Same {
        ino: inode.ino,
        content_ns: inode.content_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_without_room_for_another_file_finds_no_edit() {
        for (errno, is_known) in [
            (Errno::EMFILE, false),
            (Errno::ENFILE, false),
            (Errno::ENOMEM, false),
            (Errno::EIO, true),
            (Errno::ENOENT, true),
        ] {
            let failed = Err(std::io::Error::from(errno).into());
            let compared = unless_unreadable(failed, 7);
            assert_eq!(compared.is_ok(), is_known, "{errno}");
            assert!(!compared.unwrap_or(false));
        }
        let damaged = SpaceError::Validation {
            reason: "damaged".into(),
        };
        assert!(!unless_unreadable(Err(damaged), 7).unwrap());
        for is_same in [true, false] {
            assert_eq!(unless_unreadable(Ok(is_same), 7).unwrap(), is_same);
        }
    }
}

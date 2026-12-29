//! One write transaction of the local store: everything that an `NFSv3` operation changes, or
//! nothing of it.

use super::{
    disk::{remove_extent, write_extent},
    listings::Listings,
    map_redb, open_edits,
    pins::{Extent, Replaced},
    stable::Change,
    view::copy_part,
    LocalKey, Room, StoredInode, DIRENTS_TABLE, EXTENTS_TABLE, INODES_TABLE, META_EDITS,
    META_NEXT_INO, META_TABLE, ROOT_INO,
};
use super::{edits::EditLedger, EncryptedLocalStore};
use crate::{
    crash_point,
    limits::{CACHE_EVICT_RETRY_BYTES, STORE_INODE_RECORD_BYTES, STORE_RECORDS_BYTES},
    proto::FType3,
    volume::is_out_of_space,
};
use redb::{ReadTransaction, ReadableTable, WriteTransaction};
use space_core::{
    crypto::{canonical_cbor, open_local_blob, seal_local_blob},
    limits::{FILE_BYTES_MAX, LOCAL_EXTENT_BYTES},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    fs,
    ops::Range,
    path::PathBuf,
    sync::{atomic::Ordering, PoisonError, RwLockReadGuard},
};

const EXTENT: u64 = LOCAL_EXTENT_BYTES as u64;

/// Changes to names, inodes, extents and marks that take effect together.
///
/// Extents are files of their own. A changed one is written to a new file, and the row that
/// names it is part of the transaction. So a crash leaves either the old content or the new.
/// Files that the transaction replaces are deleted once it is durable, and files that nothing
/// names are removed when the store is next opened.
///
/// Dropping it without [`StoreTx::commit`] changes nothing. While it exists, no other write to
/// the store proceeds, so its owner must not call a writing method of the store itself.
pub struct StoreTx<'s> {
    pub(super) store: &'s EncryptedLocalStore,
    key: RwLockReadGuard<'s, LocalKey>,
    /// `None` once the outcome is decided.
    tx: Option<WriteTransaction>,
    /// Extent files that this transaction has created.
    written: Vec<PathBuf>,
    /// Extent files that nothing names once it is committed.
    replaced: Vec<Extent>,
    /// Directories that are changed entry by entry.
    pub(super) listings: Listings,
}

impl<'s> StoreTx<'s> {
    pub(super) fn begin(store: &'s EncryptedLocalStore, room: Room) -> Result<Self> {
        let key = store.key()?;
        let tx = store.begin_write(room)?;
        Ok(Self {
            store,
            key,
            tx: Some(tx),
            written: Vec::new(),
            replaced: Vec::new(),
            listings: Listings::default(),
        })
    }

    fn tx(&self) -> Result<&WriteTransaction> {
        self.tx
            .as_ref()
            .ok_or_else(|| SpaceError::Io(std::io::Error::other("the store transaction has ended")))
    }

    fn seal(&self, aad: &str, plain: &[u8]) -> Result<Vec<u8>> {
        seal_local_blob(&self.key.bytes, aad.as_bytes(), plain)
    }

    /// Make every change durable, with all changes that were committed before. What it returns
    /// from survives a power failure.
    pub fn commit(self) -> Result<()> {
        let store = self.store;
        let change = self.commit_unsynced()?;
        store.stable.sync_to(change)
    }

    /// Let everybody see the changes. A power failure or a crash may still undo them, together
    /// with all later ones, until [`EncryptedLocalStore::synced`] returns.
    pub fn commit_unsynced(mut self) -> Result<Change> {
        self.store_listings()?;
        let tx = self.tx.take().ok_or_else(|| {
            SpaceError::Io(std::io::Error::other("the store transaction has ended"))
        })?;
        // If this fails, either state may be the stored one, so the files of both stay.
        let change = self.store.stable.note(std::mem::take(&mut self.written));
        crash_point();
        tx.commit().map_err(map_redb)?;
        crash_point();
        let replaced = std::mem::take(&mut self.replaced).into_iter();
        let replaced = replaced.map(|extent| Replaced { extent, by: change });
        let unpinned = self.store.pins.keep(replaced.collect());
        self.store.stable.retire(unpinned);
        Ok(change)
    }

    /// Fetch an inode as this transaction has left it.
    pub fn inode(&self, ino: u64) -> Result<Option<StoredInode>> {
        let table = self.tx()?.open_table(INODES_TABLE).map_err(map_redb)?;
        let row = table.get(ino).map_err(map_redb)?;
        row.map(|sealed| StoredInode::open(&self.key, ino, sealed.value()))
            .transpose()
    }

    /// Store an inode.
    pub fn put_inode(&mut self, inode: &StoredInode) -> Result<()> {
        let sealed = self.seal(
            &format!("redb:inode:{}", inode.ino),
            &canonical_cbor(inode)?,
        )?;
        let mut table = self.tx()?.open_table(INODES_TABLE).map_err(map_redb)?;
        table
            .insert(inode.ino, sealed.as_slice())
            .map_err(map_redb)?;
        Ok(())
    }

    /// Remove an inode with its directory entries and all its extents.
    pub fn delete_inode(&mut self, ino: u64) -> Result<()> {
        self.truncate_extents(ino, 0)?;
        self.listings.forget(ino);
        let tx = self.tx()?;
        let mut inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        inodes.remove(ino).map_err(map_redb)?;
        let mut dirents = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
        dirents.remove(ino).map_err(map_redb)?;
        Ok(())
    }

    /// Remove everything below a directory, with its extents. A file that has another name
    /// elsewhere stays, with fewer links. `now_ns` is the time of the change.
    pub fn delete_contents(&mut self, dir_ino: u64, now_ns: u64) -> Result<()> {
        let mut waiting: Vec<u64> = self.dirents(dir_ino)?.into_values().collect();
        self.put_dirents(dir_ino, &BTreeMap::new())?;
        while let Some(ino) = waiting.pop() {
            assert!(ino != dir_ino && ino != ROOT_INO);
            let Some(mut inode) = self.inode(ino)? else {
                continue;
            };
            let is_dir = inode.ftype == FType3::Dir;
            if is_dir {
                waiting.extend(self.dirents(ino)?.into_values());
            }
            inode.nlink = inode.nlink.saturating_sub(1);
            if is_dir || inode.nlink == 0 {
                self.delete_inode(ino)?;
            } else {
                inode.ctime_ns = now_ns;
                self.put_inode(&inode)?;
            }
        }
        Ok(())
    }

    /// Entries of a directory as this transaction has left them.
    pub fn dirents(&self, dir_ino: u64) -> Result<BTreeMap<String, u64>> {
        let decoded = self.listings.entries(dir_ino);
        decoded.map_or_else(|| self.stored_dirents(dir_ino), Ok)
    }

    pub(super) fn stored_dirents(&self, dir_ino: u64) -> Result<BTreeMap<String, u64>> {
        let table = self.tx()?.open_table(DIRENTS_TABLE).map_err(map_redb)?;
        let row = table.get(dir_ino).map_err(map_redb)?;
        row.map_or_else(
            || Ok(BTreeMap::new()),
            |sealed| super::open_dirents(&self.key, dir_ino, sealed.value()),
        )
    }

    /// Store the entries of a directory.
    pub fn put_dirents(&mut self, dir_ino: u64, entries: &BTreeMap<String, u64>) -> Result<()> {
        self.listings.forget(dir_ino);
        self.store_dirents(dir_ino, entries)
    }

    pub(super) fn store_dirents(
        &self,
        dir_ino: u64,
        entries: &BTreeMap<String, u64>,
    ) -> Result<()> {
        let sealed = self.seal(&format!("redb:dir:{dir_ino}"), &canonical_cbor(entries)?)?;
        let mut table = self.tx()?.open_table(DIRENTS_TABLE).map_err(map_redb)?;
        table.insert(dir_ino, sealed.as_slice()).map_err(map_redb)?;
        Ok(())
    }

    /// Allocate an inode number. If the transaction is dropped, the number stays unused.
    pub fn alloc_ino(&mut self) -> Result<u64> {
        Ok(self.alloc_inos(1)?.start)
    }

    /// Allocate `count` inode numbers. If the transaction is dropped, they stay unused.
    pub fn alloc_inos(&mut self, count: u64) -> Result<Range<u64>> {
        assert!(count > 0);
        // No other transaction runs, so the stored counter ends up as the newest one.
        let first = self.store.next_ino.fetch_add(count, Ordering::SeqCst);
        let end = first + count;
        self.put_meta(META_NEXT_INO, &end.to_be_bytes())?;
        Ok(first..end)
    }

    /// Store a metadata value.
    pub fn put_meta(&mut self, name: &str, value: &[u8]) -> Result<()> {
        let sealed = self.seal(&format!("redb:meta:{name}"), value)?;
        let mut table = self.tx()?.open_table(META_TABLE).map_err(map_redb)?;
        table.insert(name, sealed.as_slice()).map_err(map_redb)?;
        Ok(())
    }

    /// Read a metadata value as this transaction has left it.
    pub fn meta(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let table = self.tx()?.open_table(META_TABLE).map_err(map_redb)?;
        let row = table.get(name).map_err(map_redb)?;
        let aad = format!("redb:meta:{name}");
        row.map(|sealed| open_local_blob(&self.key.bytes, aad.as_bytes(), sealed.value()))
            .transpose()
    }

    /// Change the marks of edits and unpublished areas. `change` says whether it changed any.
    pub fn update_edits(&mut self, change: impl FnOnce(&mut EditLedger) -> bool) -> Result<()> {
        let mut ledger = open_edits(self.meta(META_EDITS)?)?;
        if change(&mut ledger) {
            self.put_meta(META_EDITS, &canonical_cbor(&ledger)?)?;
        }
        Ok(())
    }

    /// Content of a file that is in extents, as this transaction has left it.
    pub fn read_file(&self, inode: &StoredInode) -> Result<Vec<u8>> {
        let mut content = vec![0; usize::try_from(inode.size).unwrap_or(usize::MAX)];
        for index in 0..inode.size.div_ceil(EXTENT) {
            if let Some(extent) = self.read_extent(inode.ino, index)? {
                copy_part(&mut content, 0, index * EXTENT, &extent);
            }
        }
        Ok(content)
    }

    /// See to it that the database has space for `count` changed inodes, or fail with
    /// `StorageFull` before any of them is stored. Beginning a transaction has seen to a few.
    pub fn make_room_for_inodes(&self, count: usize) -> Result<()> {
        let bytes = (count as u64).saturating_mul(STORE_INODE_RECORD_BYTES);
        if bytes <= STORE_RECORDS_BYTES / 2 {
            return Ok(());
        }
        self.store.cache.make_room(bytes)
    }

    /// Write `data` at `offset` of a file, into new extents.
    pub fn write_extents(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        let fits = offset
            .checked_add(data.len() as u64)
            .is_some_and(|end| end <= FILE_BYTES_MAX);
        if !fits {
            return Err(SpaceError::Validation {
                reason: format!("a write at {offset} would pass the largest file size"),
            });
        }
        if data.is_empty() {
            // Clearing a file must be possible on a full volume.
            return Ok(());
        }
        self.store.cache.make_room(data.len() as u64)?;
        let (mut cursor, mut left) = (offset, data);
        while !left.is_empty() {
            let index = cursor / EXTENT;
            let start = usize::try_from(cursor % EXTENT).unwrap_or(0);
            let take = left.len().min(LOCAL_EXTENT_BYTES - start);
            let mut content = if take == LOCAL_EXTENT_BYTES {
                Vec::new()
            } else {
                self.read_extent(ino, index)?.unwrap_or_default()
            };
            content.resize(content.len().max(start + take), 0);
            content[start..start + take].copy_from_slice(&left[..take]);
            self.replace_extent(ino, index, &content)?;
            cursor += take as u64;
            left = &left[take..];
        }
        assert_eq!(cursor, offset + data.len() as u64);
        Ok(())
    }

    /// Let `content`, if there is any, be all that the extents of a file hold.
    pub fn write_whole(&mut self, ino: u64, content: Option<&[u8]>) -> Result<()> {
        if let Some(content) = content {
            self.truncate_extents(ino, 0)?;
            self.write_extents(ino, 0, content)?;
        }
        Ok(())
    }

    /// Give the file `to`, which has no extents, the content that the extents of `from` hold.
    pub fn copy_extents(&mut self, from: u64, to: u64, size: u64) -> Result<()> {
        assert!(from != to && size <= FILE_BYTES_MAX);
        self.store.cache.make_room(size)?;
        for index in 0..size.div_ceil(EXTENT) {
            // One that is missing reads as zeros in the copy, too.
            if let Some(content) = self.read_extent(from, index)? {
                self.replace_extent(to, index, &content)?;
            }
        }
        Ok(())
    }

    /// Drop the extents of a file beyond `new_size`, and return how many were removed.
    ///
    /// Only stored extents are visited, so the cost follows the data stored and not the logical
    /// size of the file.
    pub fn truncate_extents(&mut self, ino: u64, new_size: u64) -> Result<usize> {
        let kept = new_size.div_ceil(EXTENT);
        let mut beyond = Vec::new();
        {
            let mut table = self.tx()?.open_table(EXTENTS_TABLE).map_err(map_redb)?;
            for row in table
                .range((ino, kept)..=(ino, u64::MAX))
                .map_err(map_redb)?
            {
                let (key, version) = row.map_err(map_redb)?;
                beyond.push((key.value().1, version.value()));
            }
            for (index, _) in &beyond {
                table.remove((ino, *index)).map_err(map_redb)?;
            }
        }
        for (index, version) in &beyond {
            self.note_replaced(ino, *index, *version);
        }
        let tail = usize::try_from(new_size % EXTENT).unwrap_or(0);
        if tail > 0 {
            // What is cut off must not come back when the file grows again.
            if let Some(mut content) = self.read_extent(ino, kept - 1)? {
                if content.len() > tail {
                    content.truncate(tail);
                    self.replace_extent(ino, kept - 1, &content)?;
                }
            }
        }
        Ok(beyond.len())
    }

    fn note_replaced(&mut self, ino: u64, index: u64, version: u64) {
        let path = self.store.extent_path(&self.key, ino, index, version);
        self.replaced.push(Extent { ino, version, path });
    }

    fn extent_version(&self, ino: u64, index: u64) -> Result<Option<u64>> {
        let table = self.tx()?.open_table(EXTENTS_TABLE).map_err(map_redb)?;
        let row = table.get((ino, index)).map_err(map_redb)?;
        Ok(row.map(|version| version.value()))
    }

    pub(super) fn read_extent(&self, ino: u64, index: u64) -> Result<Option<Vec<u8>>> {
        self.extent_version(ino, index)?
            .map(|version| self.store.read_extent(&self.key, ino, index, version))
            .transpose()
    }

    fn replace_extent(&mut self, ino: u64, index: u64, content: &[u8]) -> Result<()> {
        assert!(!content.is_empty() && content.len() <= LOCAL_EXTENT_BYTES);
        let version = self.store.extent_seq.fetch_add(1, Ordering::SeqCst);
        let path = self.store.extent_path(&self.key, ino, index, version);
        let sealed = self.seal(&super::extent_aad(ino, index, version), content)?;
        self.written.push(path.clone());
        match write_extent(&path, &sealed) {
            Err(err) if is_out_of_space(&err) => {
                self.store.cache.evict(CACHE_EVICT_RETRY_BYTES);
                write_extent(&path, &sealed)?;
            }
            written => written?,
        }
        crash_point();
        let old = {
            let mut table = self.tx()?.open_table(EXTENTS_TABLE).map_err(map_redb)?;
            let old = table.insert((ino, index), version).map_err(map_redb)?;
            old.map(|old| old.value())
        };
        if let Some(old) = old {
            assert!(old < version);
            self.note_replaced(ino, index, old);
        }
        Ok(())
    }
}

impl Drop for StoreTx<'_> {
    fn drop(&mut self) {
        // The transaction is aborted by its own drop. Nothing names these files then.
        for path in self.written.drain(..) {
            remove_extent(&path);
        }
    }
}

impl EncryptedLocalStore {
    /// Begin a transaction, if the volume has `room` for it. Waits for the one that is under way.
    pub fn begin(&self, room: Room) -> Result<StoreTx<'_>> {
        StoreTx::begin(self, room)
    }

    /// Marks of edits and unpublished areas.
    pub fn edits(&self) -> Result<EditLedger> {
        open_edits(self.get_meta(META_EDITS)?)
    }

    /// Read `[offset, min(offset + count, file_size))` of a file from its extents.
    pub fn read_upper_range(
        &self,
        ino: u64,
        offset: u64,
        count: usize,
        file_size: u64,
    ) -> Result<Vec<u8>> {
        let key = self.key()?;
        let in_use = self.extents_in_use.read();
        let _in_use = in_use.unwrap_or_else(PoisonError::into_inner);
        let tx = self.db.begin_read().map_err(map_redb)?;
        self.read_range(&key, &tx, ino, (offset, count), file_size)
    }

    /// Look up a file, and read `count` bytes from `offset` of it if its content is here. Both
    /// belong to the same moment.
    pub(crate) fn read_local(
        &self,
        ino: u64,
        offset: u64,
        count: usize,
    ) -> Result<Option<(StoredInode, Option<Vec<u8>>)>> {
        let key = self.key()?;
        let in_use = self.extents_in_use.read();
        let _in_use = in_use.unwrap_or_else(PoisonError::into_inner);
        let tx = self.db.begin_read().map_err(map_redb)?;
        let Some(inode) = self.inode_in(&key, &tx, ino)? else {
            return Ok(None);
        };
        if inode.is_remote() {
            return Ok(Some((inode, None)));
        }
        let data = self.read_range(&key, &tx, ino, (offset, count), inode.size)?;
        Ok(Some((inode, Some(data))))
    }

    fn read_range(
        &self,
        key: &LocalKey,
        tx: &ReadTransaction,
        ino: u64,
        (offset, count): (u64, usize),
        file_size: u64,
    ) -> Result<Vec<u8>> {
        if offset >= file_size || count == 0 {
            return Ok(Vec::new());
        }
        let left = usize::try_from(file_size - offset).unwrap_or(usize::MAX);
        let mut out = vec![0; count.min(left)];
        let last = offset + out.len() as u64 - 1;
        let table = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
        let rows = table.range((ino, offset / EXTENT)..=(ino, last / EXTENT));
        for row in rows.map_err(map_redb)? {
            let (place, version) = row.map_err(map_redb)?;
            let (of, index) = place.value();
            assert_eq!(of, ino);
            let content = self.read_extent(key, ino, index, version.value())?;
            copy_part(&mut out, offset, index * EXTENT, &content);
        }
        Ok(out)
    }

    /// Read one extent that the index names. That its file is missing is an error.
    pub(super) fn read_extent(
        &self,
        key: &LocalKey,
        ino: u64,
        index: u64,
        version: u64,
    ) -> Result<Vec<u8>> {
        let sealed = fs::read(self.extent_path(key, ino, index, version))?;
        let aad = super::extent_aad(ino, index, version);
        open_local_blob(&key.bytes, aad.as_bytes(), &sealed)
    }
}

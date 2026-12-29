//! The files of the store as they were at one moment.

use super::{
    map_redb, open_dirents, pins::ExtentPin, EncryptedLocalStore, StoredInode, DIRENTS_TABLE,
    EXTENTS_TABLE, INODES_TABLE,
};
use redb::ReadOnlyTable;
use space_core::{limits::LOCAL_EXTENT_BYTES, Result, SpaceError};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    sync::{atomic::Ordering, Arc},
};

const EXTENT: u64 = LOCAL_EXTENT_BYTES as u64;

/// Index and version of each extent of a file.
pub type ExtentList = Vec<(u64, u64)>;

/// Names, inodes and extent lists as they were when this was made, whatever changes since.
///
/// Copies share it. While one exists, the database cannot use the space of older rows again, so it
/// is for as long as walking a tree takes.
#[derive(Clone)]
pub struct StoreView {
    pub(super) store: Arc<EncryptedLocalStore>,
    tables: Arc<Tables>,
}

struct Tables {
    inodes: ReadOnlyTable<u64, &'static [u8]>,
    dirents: ReadOnlyTable<u64, &'static [u8]>,
    extents: ReadOnlyTable<(u64, u64), u64>,
}

impl StoreView {
    /// An inode, or `None` if there was none.
    pub fn inode(&self, ino: u64) -> Result<Option<StoredInode>> {
        let key = self.store.key()?;
        let row = self.tables.inodes.get(ino).map_err(map_redb)?;
        row.map(|sealed| StoredInode::open(&key, ino, sealed.value()))
            .transpose()
    }

    /// The inode that a directory names. A name without one is damage, and never a file that a
    /// user has deleted.
    pub fn named_inode(&self, ino: u64) -> Result<StoredInode> {
        self.inode(ino)?.ok_or_else(|| lacks_inode(ino))
    }

    /// Entries of a directory.
    pub fn dirents(&self, dir_ino: u64) -> Result<BTreeMap<String, u64>> {
        let key = self.store.key()?;
        let row = self.tables.dirents.get(dir_ino).map_err(map_redb)?;
        row.map_or_else(
            || Ok(BTreeMap::new()),
            |sealed| open_dirents(&key, dir_ino, sealed.value()),
        )
    }

    /// The extents of a file, in order.
    pub fn extents(&self, ino: u64) -> Result<ExtentList> {
        let rows = self.tables.extents.range((ino, 0)..=(ino, u64::MAX));
        let rows = rows.map_err(map_redb)?.map(|row| {
            let (key, version) = row.map_err(map_redb)?;
            Ok((key.value().1, version.value()))
        });
        rows.collect()
    }
}

/// The error about a name of an inode that the store does not have.
pub(crate) fn lacks_inode(ino: u64) -> SpaceError {
    SpaceError::NotFound {
        key: format!("inode {ino} of the local store"),
    }
}

impl EncryptedLocalStore {
    /// The store as it is now.
    pub fn view(self: &Arc<Self>) -> Result<StoreView> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tables = Tables {
            inodes: tx.open_table(INODES_TABLE).map_err(map_redb)?,
            dirents: tx.open_table(DIRENTS_TABLE).map_err(map_redb)?,
            extents: tx.open_table(EXTENTS_TABLE).map_err(map_redb)?,
        };
        Ok(StoreView {
            store: Arc::clone(self),
            tables: Arc::new(tables),
        })
    }

    /// The store as it is now, and a pin that keeps the extents in it.
    pub fn pinned_view(self: &Arc<Self>) -> Result<(StoreView, ExtentPin)> {
        // In this order: what is replaced in between is kept, too.
        let pin = self.pin_extents();
        let view = self.view()?;
        pin.end_at(self.extent_seq.load(Ordering::SeqCst));
        Ok((view, pin))
    }

    /// Read `[offset, offset + len)` of a file with these `extents`, which were in a view. Returns
    /// `None` if one of them has been deleted since.
    pub fn read_extents(
        &self,
        ino: u64,
        extents: &[(u64, u64)],
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        let mut out = vec![0; len];
        if len == 0 {
            return Ok(Some(out));
        }
        let key = self.key()?;
        let end = offset + len as u64;
        let first = extents.partition_point(|(index, _)| *index < offset / EXTENT);
        for (index, version) in &extents[first..] {
            let begin = index * EXTENT;
            if begin >= end {
                break;
            }
            let content = match self.read_extent(&key, ino, *index, *version) {
                Err(SpaceError::Io(err)) if err.kind() == ErrorKind::NotFound => return Ok(None),
                read => read?,
            };
            copy_part(&mut out, offset, begin, &content);
        }
        Ok(Some(out))
    }
}

/// Copy the part of `content`, which begins at `begin` of a file, that is in `out`, which begins
/// at `offset`.
pub(super) fn copy_part(out: &mut [u8], offset: u64, begin: u64, content: &[u8]) {
    let end = offset + out.len() as u64;
    let content_end = begin + content.len() as u64;
    let (from, to) = (offset.max(begin), end.min(content_end));
    if from >= to {
        return;
    }
    let within = |at: u64, base: u64| usize::try_from(at - base).unwrap_or(usize::MAX);
    out[within(from, offset)..within(to, offset)]
        .copy_from_slice(&content[within(from, begin)..within(to, begin)]);
}

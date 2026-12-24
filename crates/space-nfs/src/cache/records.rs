//! Records of the cached chunks on disk, from which the index is loaded when a store is opened.

use super::index::CachedChunk;
use crate::{
    limits::CACHE_RECORDS_MEMORY_BYTES,
    storage::{disk::DatabaseFile, map_redb},
};
use redb::{Builder, Database, Durability, ReadableTable, ReadableTableMetadata, TableDefinition};
use space_core::{
    crypto::{open_local_blob, seal_local_blob},
    limits::AEAD_KEY_BYTES,
    model::Blake3Digest,
    Result,
};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

/// Sealed records by digest. The keys are not encrypted, like those of the store's other tables.
const CHUNKS: TableDefinition<&[u8; 32], &[u8]> = TableDefinition::new("chunks");

/// `used_seq`, `bytes` and `unread`.
const RECORD_BYTES: usize = 8 + 4 + 1;

/// Database of its own, so that a full disk or a damaged file costs nothing but the cache.
pub(super) struct CacheRecords {
    db: Database,
}

fn aad(digest: &[u8; 32]) -> Vec<u8> {
    [b"cache:record:", digest.as_slice()].concat()
}

fn encode(chunk: &CachedChunk) -> [u8; RECORD_BYTES] {
    let mut record = [0; RECORD_BYTES];
    record[..8].copy_from_slice(&chunk.used_seq.to_be_bytes());
    record[8..12].copy_from_slice(&chunk.bytes.to_be_bytes());
    record[12] = u8::from(chunk.unread);
    record
}

fn decode(digest: [u8; 32], record: &[u8]) -> Option<CachedChunk> {
    let record: &[u8; RECORD_BYTES] = record.try_into().ok()?;
    let (used_seq, rest) = record.split_first_chunk()?;
    let (bytes, unread) = rest.split_first_chunk()?;
    Some(CachedChunk {
        digest: Blake3Digest::from_bytes(digest),
        bytes: u32::from_be_bytes(*bytes),
        used_seq: u64::from_be_bytes(*used_seq),
        unread: unread == [1],
    })
}

impl CacheRecords {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let mut builder = Builder::new();
        builder.set_cache_size(CACHE_RECORDS_MEMORY_BYTES);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = options.mode(0o600).open(path)?;
        let file = DatabaseFile::new(path, file)?.that_may_lag();
        let db = builder.create_with_backend(file).map_err(map_redb)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let tx = db.begin_write().map_err(map_redb)?;
        let _ = tx.open_table(CHUNKS).map_err(map_redb)?;
        tx.commit().map_err(map_redb)?;
        Ok(Self { db })
    }

    /// Every record in the order of use, and the keys of those that cannot be read.
    pub(super) fn load(
        &self,
        key: &[u8; AEAD_KEY_BYTES],
    ) -> Result<(Vec<CachedChunk>, Vec<Blake3Digest>)> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let table = tx.open_table(CHUNKS).map_err(map_redb)?;
        let count = usize::try_from(table.len().map_err(map_redb)?).unwrap_or(0);
        let (mut chunks, mut unreadable) = (Vec::with_capacity(count), Vec::new());
        for row in table.iter().map_err(map_redb)? {
            let (digest, sealed) = row.map_err(map_redb)?;
            let digest = *digest.value();
            let record = open_local_blob(key, &aad(&digest), sealed.value()).ok();
            match record.and_then(|record| decode(digest, &record)) {
                Some(chunk) => chunks.push(chunk),
                None => unreadable.push(Blake3Digest::from_bytes(digest)),
            }
        }
        chunks.sort_unstable_by_key(|chunk| chunk.used_seq);
        Ok((chunks, unreadable))
    }

    /// Remove all records, for which no key is needed.
    pub(super) fn clear(&self) -> Result<()> {
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut table = tx.open_table(CHUNKS).map_err(map_redb)?;
            table.retain(|_, _| false).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)
    }

    /// Remove the records of `gone` and then write those of `changed`, in one transaction.
    ///
    /// It is not forced to the disk. What a power failure takes back are chunks that can be
    /// fetched again.
    pub(super) fn update(
        &self,
        key: &[u8; AEAD_KEY_BYTES],
        gone: &[Blake3Digest],
        changed: &[CachedChunk],
    ) -> Result<()> {
        let mut tx = self.db.begin_write().map_err(map_redb)?;
        tx.set_durability(Durability::Eventual);
        {
            let mut table = tx.open_table(CHUNKS).map_err(map_redb)?;
            for digest in gone {
                let _ = table.remove(digest.as_bytes()).map_err(map_redb)?;
            }
            for chunk in changed {
                let digest = chunk.digest.as_bytes();
                let sealed = seal_local_blob(key, &aad(digest), &encode(chunk))?;
                table.insert(digest, sealed.as_slice()).map_err(map_redb)?;
            }
        }
        tx.commit().map_err(map_redb)
    }
}

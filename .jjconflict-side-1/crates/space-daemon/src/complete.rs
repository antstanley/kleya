//! Whether every object that a snapshot needs is stored.
//!
//! The check reads packlet headers, not chunks: it proves that a packlet of the right size holds
//! each chunk. Only `kleya space recover` uses it, so whatever is not certain is an error.

use crate::{
    packlets::{all_done, is_damage, lock, parse_digest_key, read_packlet_header, Reader},
    snapshot_sync::empty_workspace_digest,
    worker::escape_control,
};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::RECOVER_READS_MAX,
    model::Blake3Digest,
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};

/// Reads of a packlet header before the packlet counts as damaged.
const HEADER_READS: usize = 2;

/// Read the `.snap` object `digest`, or `None` if it is certain not to be stored.
///
/// An object is missing only if a request does not find it and a listing omits it.
pub async fn read_snapshot_object(
    store: &dyn ObjectStore,
    digest: &Blake3Digest,
) -> Result<Option<Vec<u8>>> {
    assert_ne!(*digest, empty_workspace_digest());
    let key = s3_keys::snapshot(digest);
    if let Some(object) = store.get(&key).await? {
        return Ok(Some(object.bytes));
    }
    let listed = store.list(&key).await?;
    if listed.iter().any(|meta| meta.key == key) {
        return Err(vanished(&key));
    }
    Ok(None)
}

/// Return those of `wanted` that no stored packlet holds.
///
/// A packlet whose header cannot be verified twice in a row, or whose size is not the one its
/// header implies, does not hold its chunks. Every other failure is an error.
pub async fn missing_chunks(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    wanted: BTreeSet<Blake3Digest>,
) -> Result<BTreeSet<Blake3Digest>> {
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let wanted_count = wanted.len();
    let search = Search {
        store,
        keys,
        unread: Mutex::new(store.list("packlets/").await?),
        missing: Mutex::new(wanted),
    };
    let readers =
        (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(search.read_packlets()) });
    all_done(readers.collect()).await?;
    let missing = search.missing.into_inner();
    let missing = missing.unwrap_or_else(PoisonError::into_inner);
    assert!(missing.len() <= wanted_count);
    Ok(missing)
}

/// The chunks of many snapshots, each once and under a number.
///
/// The snapshots of a workspace or a slice share most of their chunks, and there may be thousands
/// of snapshots with a hundred thousand chunks each.
#[derive(Default)]
pub(crate) struct ChunkTable(BTreeMap<Blake3Digest, u32>);

/// Those chunks of a [`ChunkTable`] that no packlet holds.
#[derive(Debug, Default)]
pub(crate) struct MissingChunks {
    pub(crate) chunks: BTreeSet<Blake3Digest>,
    numbers: BTreeSet<u32>,
}

impl ChunkTable {
    pub(crate) fn numbers(&mut self, chunks: &BTreeSet<Blake3Digest>) -> Result<Vec<u32>> {
        let mut numbers = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let count = self.0.len();
            let next = u32::try_from(count).map_err(|_| SpaceError::PayloadTooLarge {
                kind: "chunks of a repair",
                bytes: count,
                max: u32::MAX as usize,
            })?;
            numbers.push(*self.0.entry(*chunk).or_insert(next));
        }
        assert_eq!(numbers.len(), chunks.len());
        Ok(numbers)
    }

    pub(crate) async fn find_missing(
        self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
    ) -> Result<MissingChunks> {
        let wanted = self.0.keys().copied().collect();
        let chunks = missing_chunks(store, keys, wanted).await?;
        let numbers = chunks.iter().filter_map(|chunk| self.0.get(chunk));
        let numbers: BTreeSet<u32> = numbers.copied().collect();
        assert_eq!(numbers.len(), chunks.len());
        Ok(MissingChunks { chunks, numbers })
    }
}

impl MissingChunks {
    /// Whether one of the chunks with these numbers is missing.
    pub(crate) fn is_needed_by(&self, numbers: &[u32]) -> bool {
        numbers.iter().any(|number| self.numbers.contains(number))
    }
}

struct Search<'a> {
    store: &'a dyn ObjectStore,
    keys: &'a SpaceDomainKeys,
    unread: Mutex<Vec<ObjectMeta>>,
    missing: Mutex<BTreeSet<Blake3Digest>>,
}

impl Search<'_> {
    /// Read one packlet header after the other until none is left.
    async fn read_packlets(&self) -> Result<()> {
        loop {
            let next = lock(&self.unread).pop();
            let Some(meta) = next else {
                return Ok(());
            };
            let Some(digest) = parse_digest_key(&meta.key, "packlets/", ".spack") else {
                continue;
            };
            let held = self.chunks_of(&meta, &digest).await?;
            let mut missing = lock(&self.missing);
            for chunk in held {
                missing.remove(&chunk);
            }
        }
    }

    async fn chunks_of(
        &self,
        meta: &ObjectMeta,
        digest: &Blake3Digest,
    ) -> Result<Vec<Blake3Digest>> {
        let key = &meta.key;
        for _ in 0..HEADER_READS {
            let read = read_packlet_header(self.store, self.keys, key, digest, Some(meta.size));
            match read.await {
                Ok(packlet) if packlet.size == meta.size => {
                    let entries = packlet.header.entries.into_iter();
                    return Ok(entries.map(|entry| entry.chunk).collect());
                }
                Ok(packlet) => {
                    let (size, implied) = (meta.size, packlet.size);
                    tracing::warn!(%key, size, implied, "packlet has the wrong size");
                }
                Err(SpaceError::NotFound { .. }) => return Err(vanished(key)),
                Err(err) if is_damage(&err) => {
                    tracing::warn!(%key, error = %err, "packlet cannot be read");
                }
                Err(err) => return Err(err),
            }
        }
        Ok(Vec::new())
    }
}

/// The store lists an object and does not find it, so its answers cannot be relied on.
fn vanished(key: &str) -> SpaceError {
    let reason = format!("the store lists '{key}' but does not find it; run the command again");
    SpaceError::Io(std::io::Error::other(escape_control(&reason)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_has_the_same_number_in_every_snapshot() {
        let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
        let mut table = ChunkTable::default();
        let first = table.numbers(&[digest(5), digest(7)].into()).unwrap();
        let second = table.numbers(&[digest(1), digest(7)].into()).unwrap();
        assert_eq!((first, second), (vec![0, 1], vec![2, 1]));
        assert_eq!(table.0.len(), 3);
    }
}

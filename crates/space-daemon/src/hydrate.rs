//! Which `.spack` packlet holds which chunk, and reading one chunk with a single `Range GET`.
//!
//! [`crate::discovery`] fills the index in the background.

use crate::packlets::{lock, parse_digest_key, read_packlet_header, StoredPacklet};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    model::{Blake3Digest, PackletIndexEntry},
    packlet::{decode_chunk_frame, SealedUnder},
    ports::{ObjectMeta, ObjectStore},
    progress::Progress,
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard},
};

/// Maximum chunk locations retained in the in-memory packlet index.
pub const PACKLET_INDEX_ENTRIES_MAX: usize = 1_000_000;

const FULL_INDEX: &str = "packlet index";

#[derive(Clone)]
struct ChunkLocation {
    packlet: Blake3Digest,
    sealed_under: SealedUnder,
    index: usize,
    entry: PackletIndexEntry,
}

/// Result of reading one chunk at the location the index has for it.
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Verified chunk bytes.
    Found(Vec<u8>),
    /// No indexed packlet holds the chunk.
    NotIndexed,
    /// This packlet held the chunk and no longer exists.
    PackletGone(Blake3Digest),
}

/// What has been learned from packlet headers. One lock guards all parts, so that a packlet
/// never counts as read while its chunks are not in the index.
#[derive(Default)]
struct Known {
    chunks: BTreeMap<Blake3Digest, ChunkLocation>,
    packlets: BTreeSet<Blake3Digest>,
    /// Packlets that were logged as missing or damaged.
    skipped: BTreeSet<Blake3Digest>,
    /// Whether a packlet is gone. A chunk has one location here, so what else holds it is not
    /// known, and the next listing has every header read again.
    read_again: bool,
}

/// Chunk → `.spack` frame location index populated from decrypted packlet headers.
#[derive(Default)]
pub struct PackletIndex {
    known: Mutex<Known>,
}

impl PackletIndex {
    /// Create an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        lock(&self.known)
    }

    /// Clear all indexed chunk and packlet locations (called on unmount / grant expiry).
    pub fn clear(&self) {
        *self.known() = Known::default();
    }

    /// Number of indexed chunks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.known().chunks.len()
    }

    /// Whether the index is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether a packlet is known that holds `digest`.
    #[must_use]
    pub fn contains(&self, digest: &Blake3Digest) -> bool {
        self.known().chunks.contains_key(digest)
    }

    /// Whether `err` says that the index has no room for the chunks of another packlet.
    #[must_use]
    pub const fn is_full(err: &SpaceError) -> bool {
        matches!(err, SpaceError::PayloadTooLarge { max, .. } if *max == PACKLET_INDEX_ENTRIES_MAX)
    }

    /// Read and decrypt one packlet's header with two `Range GET`s and index its chunks.
    pub async fn index_packlet(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        packlet: &Blake3Digest,
    ) -> Result<usize> {
        let key = s3_keys::packlet(packlet);
        let read = read_packlet_header(store, keys, &key, packlet, None).await?;
        self.insert(packlet, &read)
    }

    /// Index the chunks of `packlet`, whose header has been read. Returns how many it holds.
    pub(crate) fn insert(&self, packlet: &Blake3Digest, read: &StoredPacklet) -> Result<usize> {
        let entries = &read.header.entries;
        let mut known = self.known();
        let new = entries.iter();
        let new = new.filter(|entry| !known.chunks.contains_key(&entry.chunk));
        let bytes = known.chunks.len() + new.count();
        if bytes > PACKLET_INDEX_ENTRIES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: FULL_INDEX,
                bytes,
                max: PACKLET_INDEX_ENTRIES_MAX,
            });
        }
        for (index, entry) in entries.iter().enumerate() {
            let location = ChunkLocation {
                packlet: *packlet,
                sealed_under: read.sealed_under,
                index,
                entry: entry.clone(),
            };
            known.chunks.insert(entry.chunk, location);
        }
        known.packlets.insert(*packlet);
        known.skipped.remove(packlet);
        debug_assert!(known.chunks.len() <= PACKLET_INDEX_ENTRIES_MAX);
        Ok(entries.len())
    }

    /// Prepare for a listing that is about to be requested.
    ///
    /// If a packlet was forgotten since the last one, every header counts as unread from here on.
    /// Returns the packlets that were read before, for [`Self::keep_listed`].
    pub(crate) fn begin_listing(&self) -> Option<BTreeSet<Blake3Digest>> {
        let mut known = self.known();
        let read_again = std::mem::take(&mut known.read_again);
        read_again.then(|| std::mem::take(&mut known.packlets))
    }

    /// Forget the packlets of `before` that are not in `listed`. One that was indexed since the
    /// listing began is not in `before`, and stays.
    pub(crate) fn keep_listed(&self, before: &BTreeSet<Blake3Digest>, listed: &[ObjectMeta]) {
        let listed: BTreeSet<Blake3Digest> = packlets(listed).map(|(digest, _)| digest).collect();
        let mut known = self.known();
        known
            .chunks
            .retain(|_, at| listed.contains(&at.packlet) || !before.contains(&at.packlet));
    }

    /// The packlets in `listed` whose header has not been read, with their sizes.
    pub(crate) fn unread(&self, listed: &[ObjectMeta]) -> Vec<(Blake3Digest, u64)> {
        let known = self.known();
        let unread = packlets(listed).filter(|(digest, _)| !known.packlets.contains(digest));
        unread.collect()
    }

    /// Note that the header of `packlet` cannot be read. Returns whether that is new.
    pub(crate) fn skip(&self, packlet: &Blake3Digest) -> bool {
        self.known().skipped.insert(*packlet)
    }

    /// Forget `gone`, and have the next listing read every header again.
    ///
    /// Returns `false` and changes nothing if `gone` was forgotten before.
    pub(crate) fn forget(&self, gone: &Blake3Digest) -> bool {
        let mut known = self.known();
        let before = known.chunks.len();
        known.chunks.retain(|_, at| at.packlet != *gone);
        if known.chunks.len() == before {
            return false;
        }
        known.packlets.remove(gone);
        known.read_again = true;
        true
    }

    /// Read one chunk with a single `Range GET`, verifying AEAD and `BLAKE3`.
    pub async fn lookup(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
        progress: &Progress,
    ) -> Result<Lookup> {
        let at = self.known().chunks.get(digest).cloned();
        let Some(at) = at else {
            return Ok(Lookup::NotIndexed);
        };
        let (start, len) = (at.entry.frame_offset, u64::from(at.entry.frame_len));
        let end = len.checked_sub(1).and_then(|last| start.checked_add(last));
        let end = end.ok_or_else(|| SpaceError::Validation {
            reason: "the frame of a packlet entry is empty or out of range".into(),
        })?;
        let key = s3_keys::packlet(&at.packlet);
        let frame = store.get_range_watched(&key, start, end, progress).await?;
        let Some(frame) = frame else {
            return Ok(Lookup::PackletGone(at.packlet));
        };
        decode_chunk_frame(keys, &at.sealed_under, at.index, &at.entry, &frame).map(Lookup::Found)
    }
}

/// The packlets among `listed` objects, with their sizes.
fn packlets(listed: &[ObjectMeta]) -> impl Iterator<Item = (Blake3Digest, u64)> + '_ {
    let digest = |meta: &ObjectMeta| parse_digest_key(&meta.key, "packlets/", ".spack");
    listed
        .iter()
        .filter_map(move |meta| Some((digest(meta)?, meta.size)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        fakes::InMemoryObjectStore,
        model::{KeyId, PackletHeader},
        packlet::PackletBuilder,
        ports::{PutCondition, SystemClock},
    };
    use std::sync::Arc;

    #[tokio::test]
    async fn packlet_index_hydrates_single_chunk_with_range_reads() {
        let keys = SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST);
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        let a = b"alpha chunk ".repeat(700);
        let b = b"beta chunk ".repeat(900);
        let mut builder = PackletBuilder::new();
        builder
            .push_chunk(Blake3Digest::hash(&a), a.clone())
            .unwrap();
        builder
            .push_chunk(Blake3Digest::hash(&b), b.clone())
            .unwrap();
        let packlet = builder.finish(&keys).unwrap();
        store
            .put(
                &s3_keys::packlet(&packlet.packlet_blake3),
                packlet.bytes.clone(),
                PutCondition::IfNoneMatchStar,
            )
            .await
            .unwrap();

        let index = PackletIndex::new();
        assert_eq!(
            index
                .index_packlet(&store, &keys, &packlet.packlet_blake3)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            index
                .lookup(&store, &keys, &Blake3Digest::hash(&b), &Progress::default())
                .await
                .unwrap(),
            Lookup::Found(b)
        );
        assert_eq!(
            index
                .lookup(
                    &store,
                    &keys,
                    &Blake3Digest::hash(b"missing"),
                    &Progress::default()
                )
                .await
                .unwrap(),
            Lookup::NotIndexed
        );
        assert!(index.contains(&Blake3Digest::hash(&a)));
        // Wrong keys cannot decrypt the header.
        let other = SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST);
        assert!(PackletIndex::new()
            .index_packlet(&store, &other, &packlet.packlet_blake3)
            .await
            .is_err());
    }

    /// Header of a packlet that claims to hold the chunks numbered `chunks`.
    fn stored(chunks: std::ops::Range<usize>) -> StoredPacklet {
        let entry = |number: usize| PackletIndexEntry {
            chunk: Blake3Digest::hash(&number.to_be_bytes()),
            frame_offset: 1_000,
            frame_len: 100,
            uncompressed_len: 100,
        };
        StoredPacklet {
            sealed_under: SealedUnder {
                salt: [1; 32],
                key_id: KeyId::FIRST,
            },
            header: PackletHeader {
                version: 1,
                packlet_blake3: Blake3Digest::hash(b"packlet"),
                entries: chunks.map(entry).collect(),
            },
            size: 2_000,
        }
    }

    #[test]
    fn the_index_takes_a_million_chunks_and_says_when_it_is_full() {
        let index = PackletIndex::new();
        let packlet = |number: u8| Blake3Digest::hash(&[number]);
        let below = PACKLET_INDEX_ENTRIES_MAX - 1;
        index.insert(&packlet(1), &stored(0..below)).unwrap();
        assert_eq!(index.len(), below);
        let last = stored(below..below + 1);
        index.insert(&packlet(2), &last).unwrap();
        assert_eq!(index.len(), PACKLET_INDEX_ENTRIES_MAX);
        // Chunks that are indexed already take no room.
        index.insert(&packlet(3), &stored(5..9)).unwrap();
        let two = stored(below..below + 2);
        let full = index.insert(&packlet(4), &two).unwrap_err();
        assert!(PackletIndex::is_full(&full), "{full}");
        assert_eq!(index.len(), PACKLET_INDEX_ENTRIES_MAX);
        let damaged = SpaceError::PayloadTooLarge {
            kind: "packlet header",
            bytes: 2,
            max: 1,
        };
        assert!(!PackletIndex::is_full(&damaged));

        // Without the largest packlet there is room again, once.
        assert!(index.forget(&packlet(1)));
        assert!(!index.forget(&packlet(1)));
        index.insert(&packlet(4), &two).unwrap();
    }
}

//! Which `.spack` packlet holds which chunk, and where.
//!
//! [`crate::discovery`] fills the index in the background.

use crate::packlets::{lock, parse_digest_key, read_packlet_header, StoredPacklet};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{
        PACKED_READ_BYTES_MAX, PACKED_READ_CHUNKS_MAX, PACKED_READ_CONTENT_BYTES_MAX,
        PACKED_READ_GAP_BYTES_MAX,
    },
    model::{Blake3Digest, PackletIndexEntry},
    packlet::{decode_chunk_frame, SealedUnder},
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{Mutex, MutexGuard},
};

/// Maximum chunk locations retained in the in-memory packlet index.
pub const PACKLET_INDEX_ENTRIES_MAX: usize = 1_000_000;

const FULL_INDEX: &str = "packlet index";

/// Where S3 has a chunk.
#[derive(Clone)]
pub(crate) struct ChunkLocation {
    pub(crate) packlet: Blake3Digest,
    sealed_under: SealedUnder,
    index: usize,
    pub(crate) entry: PackletIndexEntry,
}

impl ChunkLocation {
    /// The first byte of the frame and the one behind it.
    pub(crate) fn range(&self) -> Result<Range<u64>> {
        let (start, len) = (self.entry.frame_offset, u64::from(self.entry.frame_len));
        let end = start.checked_add(len).filter(|end| *end > start);
        let end = end.ok_or_else(|| SpaceError::Validation {
            reason: "the frame of a packlet entry is empty or out of range".into(),
        })?;
        Ok(start..end)
    }

    /// Open `frame`, and verify the chunk in it.
    pub(crate) fn decode(&self, keys: &SpaceDomainKeys, frame: &[u8]) -> Result<Vec<u8>> {
        decode_chunk_frame(keys, &self.sealed_under, self.index, &self.entry, frame)
    }
}

/// Size of a chunk in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkSize {
    /// What it takes when it is sent.
    pub(crate) sent: usize,
    pub(crate) content: usize,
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

    /// Where `digest` is, if an indexed packlet holds it.
    pub(crate) fn locate(&self, digest: &Blake3Digest) -> Option<ChunkLocation> {
        self.known().chunks.get(digest).cloned()
    }

    /// Those of `wanted` that a request which begins with the chunk at `first` brings as well, in
    /// the order in which they are stored. They lie behind it in the same packlet, each within
    /// [`PACKED_READ_GAP_BYTES_MAX`] of the one before, and all within [`PACKED_READ_BYTES_MAX`].
    /// Their content has at most [`PACKED_READ_CONTENT_BYTES_MAX`].
    pub(crate) fn behind(
        &self,
        first: &ChunkLocation,
        wanted: &[Blake3Digest],
    ) -> Vec<ChunkLocation> {
        let Ok(Range { start, mut end }) = first.range() else {
            return Vec::new();
        };
        let limit = start.saturating_add(PACKED_READ_BYTES_MAX as u64);
        let mut near: Vec<ChunkLocation> = {
            let known = self.known();
            let at = wanted.iter().filter_map(|digest| known.chunks.get(digest));
            let is_near = |at: &&ChunkLocation| {
                at.packlet == first.packlet && (end..limit).contains(&at.entry.frame_offset)
            };
            at.filter(is_near).cloned().collect()
        };
        near.sort_unstable_by_key(|at| at.entry.frame_offset);
        near.truncate(PACKED_READ_CHUNKS_MAX);
        let (mut reached, mut content) = (0, 0);
        for at in &near {
            let gap = at.entry.frame_offset.saturating_sub(end);
            content += u64::from(at.entry.uncompressed_len);
            let is_near = gap <= PACKED_READ_GAP_BYTES_MAX as u64;
            let has_room = content <= PACKED_READ_CONTENT_BYTES_MAX as u64;
            match at.range() {
                Ok(range) if is_near && has_room && range.end <= limit => {
                    end = range.end;
                    reached += 1;
                }
                _ => break,
            }
        }
        near.truncate(reached);
        assert!(near.is_empty() || end <= limit);
        near
    }

    /// How large the chunk is, if that is known.
    pub(crate) fn size(&self, digest: &Blake3Digest) -> Option<ChunkSize> {
        let known = self.known();
        let entry = &known.chunks.get(digest)?.entry;
        Some(ChunkSize {
            sent: usize::try_from(entry.frame_len).ok()?,
            content: usize::try_from(entry.uncompressed_len).ok()?,
        })
    }
}

/// The packlets among `listed` objects, with their sizes.
pub(crate) fn packlets(listed: &[ObjectMeta]) -> impl Iterator<Item = (Blake3Digest, u64)> + '_ {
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
    async fn a_chunk_can_be_read_where_the_index_has_it() {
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
        let at = index.locate(&Blake3Digest::hash(&b)).unwrap();
        let range = at.range().unwrap();
        let key = s3_keys::packlet(&at.packlet);
        let frame = store.get_range(&key, range.start, range.end - 1).await;
        assert_eq!(at.decode(&keys, &frame.unwrap().unwrap()).unwrap(), b);
        assert!(index.locate(&Blake3Digest::hash(b"missing")).is_none());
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

    /// Index of one packlet with frames at `frames`, as offset and length. The chunk of each is
    /// the hash of its number.
    fn index_of(frames: &[(u64, u32)]) -> PackletIndex {
        let mut packlet = stored(0..frames.len());
        for (entry, (offset, len)) in packlet.header.entries.iter_mut().zip(frames) {
            (entry.frame_offset, entry.frame_len) = (*offset, *len);
        }
        let index = PackletIndex::new();
        let name = Blake3Digest::hash(b"packlet");
        index.insert(&name, &packlet).unwrap();
        index
    }

    fn numbered(number: usize) -> Blake3Digest {
        Blake3Digest::hash(&number.to_be_bytes())
    }

    /// Those of all other chunks that a request for the first of `frames` brings.
    fn behind(frames: &[(u64, u32)]) -> Vec<usize> {
        let index = index_of(frames);
        let wanted: Vec<_> = (1..frames.len()).rev().map(numbered).collect();
        let first = index.locate(&numbered(0)).unwrap();
        let behind = index.behind(&first, &wanted);
        let number =
            |at: &ChunkLocation| (0..frames.len()).find(|n| numbered(*n) == at.entry.chunk);
        behind.iter().map(|at| number(at).unwrap()).collect()
    }

    #[test]
    fn one_request_spans_a_gap_up_to_the_limit() {
        let gap = PACKED_READ_GAP_BYTES_MAX as u64;
        for (gap, reached) in [(gap - 1, 2), (gap, 2), (gap + 1, 0)] {
            let second = 1_100 + gap;
            let brought = behind(&[(1_000, 100), (second, 50), (second + 50, 50)]);
            assert_eq!(brought, (1..=reached).collect::<Vec<_>>(), "{gap}");
        }
    }

    #[test]
    fn one_request_covers_no_more_bytes_than_the_limit() {
        let limit = u32::try_from(PACKED_READ_BYTES_MAX).unwrap();
        for (bytes, reached) in [(limit - 1, 1), (limit, 1), (limit + 1, 0)] {
            let brought = behind(&[(1_000, 100), (1_100, bytes - 100)]);
            assert_eq!(brought.len(), reached, "{bytes}");
        }
        // One that is larger by itself is read, and nothing with it.
        let alone = behind(&[(1_000, limit + 1), (1_001 + u64::from(limit), 20)]);
        assert_eq!(alone.len(), 0);
    }

    #[test]
    fn one_request_brings_no_more_chunks_than_the_limit() {
        let limit = PACKED_READ_CHUNKS_MAX;
        for others in [limit - 1, limit, limit + 1] {
            let frames: Vec<_> = (0..=others as u64).map(|n| (1_000 + n * 20, 20)).collect();
            let expected: Vec<_> = (1..=others.min(limit)).collect();
            assert_eq!(behind(&frames), expected);
        }
    }

    #[test]
    fn one_request_brings_no_more_content_than_the_limit() {
        let half = u32::try_from(PACKED_READ_CONTENT_BYTES_MAX / 2).unwrap();
        for (last, reached) in [(half - 1, 2), (half, 2), (half + 1, 1)] {
            let mut packlet = stored(0..3);
            for (number, content) in [1, half, last].into_iter().enumerate() {
                packlet.header.entries[number].frame_offset += 100 * number as u64;
                packlet.header.entries[number].uncompressed_len = content;
            }
            let index = PackletIndex::new();
            let name = Blake3Digest::hash(b"packlet");
            index.insert(&name, &packlet).unwrap();
            let first = index.locate(&numbered(0)).unwrap();
            let behind = index.behind(&first, &[numbered(1), numbered(2)]);
            assert_eq!(behind.len(), reached, "{last}");
        }
    }

    #[test]
    fn a_request_brings_only_wanted_chunks_behind_its_own() {
        let index = index_of(&[(1_000, 100), (1_100, 100), (1_200, 100), (1_300, 100)]);
        let other = PackletIndex::new();
        other
            .insert(&Blake3Digest::hash(b"other"), &stored(7..8))
            .unwrap();
        let second = index.locate(&numbered(1)).unwrap();
        let wanted = [numbered(0), numbered(3), numbered(7), numbered(9)];
        let brought = index.behind(&second, &wanted);
        assert_eq!(brought.len(), 1);
        assert_eq!(brought[0].entry.chunk, numbered(3));
        // The same offsets in another packlet say nothing.
        let elsewhere = other.locate(&numbered(7)).unwrap();
        assert!(index.behind(&elsewhere, &wanted).is_empty());
        let size = ChunkSize {
            sent: 100,
            content: 100,
        };
        assert_eq!(index.size(&numbered(3)), Some(size));
        assert_eq!(index.size(&numbered(9)), None);
    }
}

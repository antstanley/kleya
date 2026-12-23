//! Cold-chunk hydration for `space-nfs`: authenticated mesh peers first, then a single
//! S3 `Range GET` per chunk against cached `.spack` packlet headers.

use crate::{
    mesh::Mesh,
    packlets::{is_damage, parse_digest_key, read_packlet_header},
};
use async_trait::async_trait;
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    model::{Blake3Digest, PackletIndexEntry},
    packlet::{decode_chunk_frame, SealedUnder},
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};
use space_nfs::ChunkHydrator;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock},
};
use tracing::warn;

/// Maximum chunk locations retained in the in-memory packlet index.
pub const PACKLET_INDEX_ENTRIES_MAX: usize = 1_000_000;

#[derive(Clone)]
struct ChunkLocation {
    key: String,
    sealed_under: SealedUnder,
    index: usize,
    entry: PackletIndexEntry,
}

/// Result of reading one chunk at the location the index has for it.
enum Lookup {
    /// Verified chunk bytes.
    Found(Vec<u8>),
    /// No indexed packlet holds the chunk.
    NotIndexed,
    /// The packlet at this key held the chunk and no longer exists.
    PackletGone(String),
}

/// What has been learned from packlet headers. One lock guards both parts, so that a packlet
/// never counts as read while its chunks are not in the index.
#[derive(Default)]
struct Known {
    chunks: BTreeMap<Blake3Digest, ChunkLocation>,
    packlets: BTreeSet<Blake3Digest>,
}

impl Known {
    /// Forget the packlet at `gone` and all that are not in `listed`, and have every other header
    /// read again: a chunk has one location here, so what else holds it is not known.
    fn start_again(&mut self, gone: &str, listed: &[ObjectMeta]) {
        let stored = listed.iter().map(|meta| meta.key.as_str());
        let stored: BTreeSet<&str> = stored.filter(|key| *key != gone).collect();
        self.chunks.retain(|_, at| stored.contains(at.key.as_str()));
        self.packlets.clear();
    }
}

/// Chunk → `.spack` frame location index populated from decrypted packlet headers.
#[derive(Default)]
pub struct PackletIndex {
    known: Mutex<Known>,
    /// Held while the listing is read and indexed. Without it, one read could forget what another
    /// has just indexed, which would then report a stored chunk as missing.
    discovery: tokio::sync::Mutex<()>,
}

impl PackletIndex {
    /// Create an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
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

    /// Read and decrypt one packlet's header with two `Range GET`s and index its chunks.
    pub async fn index_packlet(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        packlet: &Blake3Digest,
    ) -> Result<usize> {
        let key = s3_keys::packlet(packlet);
        let read = read_packlet_header(store, keys, &key, packlet, None).await?;
        let (sealed_under, header) = (read.sealed_under, read.header);
        let mut known = self.known();
        let new = header.entries.iter();
        let new = new.filter(|entry| !known.chunks.contains_key(&entry.chunk));
        let bytes = known.chunks.len() + new.count();
        if bytes > PACKLET_INDEX_ENTRIES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "packlet index",
                bytes,
                max: PACKLET_INDEX_ENTRIES_MAX,
            });
        }
        for (index, entry) in header.entries.iter().enumerate() {
            let location = ChunkLocation {
                key: key.clone(),
                sealed_under,
                index,
                entry: entry.clone(),
            };
            known.chunks.insert(entry.chunk, location);
        }
        known.packlets.insert(*packlet);
        debug_assert!(known.chunks.len() <= PACKLET_INDEX_ENTRIES_MAX);
        Ok(header.entries.len())
    }

    /// Hydrate one chunk with a single `Range GET`, verifying AEAD and `BLAKE3`.
    pub async fn fetch(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
    ) -> Result<Option<Vec<u8>>> {
        Ok(match self.lookup(store, keys, digest).await? {
            Lookup::Found(bytes) => Some(bytes),
            Lookup::NotIndexed | Lookup::PackletGone(_) => None,
        })
    }

    async fn lookup(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
    ) -> Result<Lookup> {
        let loc = self.known().chunks.get(digest).cloned();
        let Some(loc) = loc else {
            return Ok(Lookup::NotIndexed);
        };
        if loc.entry.frame_len == 0 {
            return Err(SpaceError::Validation {
                reason: "packlet entry frame_len must be non-zero".into(),
            });
        }
        let end = loc
            .entry
            .frame_offset
            .checked_add(u64::from(loc.entry.frame_len) - 1)
            .ok_or_else(|| SpaceError::Validation {
                reason: "packlet frame range overflow".into(),
            })?;
        let Some(frame) = store
            .get_range(&loc.key, loc.entry.frame_offset, end)
            .await?
        else {
            return Ok(Lookup::PackletGone(loc.key));
        };
        decode_chunk_frame(keys, &loc.sealed_under, loc.index, &loc.entry, &frame)
            .map(Lookup::Found)
    }

    /// Hydrate `digest` via a single `Range GET`, lazily indexing any newly uploaded
    /// `packlets/*.spack` headers via `Range GET` if `digest` is not yet indexed.
    ///
    /// If the indexed packlet no longer exists, the index is rebuilt from the current listing
    /// and the chunk looked up once more, because another packlet may still hold it.
    ///
    /// If the chunk is not found and a packlet is of a generation that `keys` do not have, the
    /// result is `UnknownKeyId`: the chunk may be in there.
    pub async fn fetch_or_discover(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
    ) -> Result<Option<Vec<u8>>> {
        if let Lookup::Found(bytes) = self.lookup(store, keys, digest).await? {
            return Ok(Some(bytes));
        }
        let _discovery = self.discovery.lock().await;
        // Whoever held the lock before may have indexed the chunk.
        let gone = match self.lookup(store, keys, digest).await? {
            Lookup::Found(bytes) => return Ok(Some(bytes)),
            Lookup::NotIndexed => None,
            Lookup::PackletGone(key) => Some(key),
        };
        let listed = store.list("packlets/").await?;
        if let Some(gone) = gone {
            self.known().start_again(&gone, &listed);
        }
        let mut unknown = None;
        for obj in listed {
            let Some(packlet_digest) = parse_digest_key(&obj.key, "packlets/", ".spack") else {
                continue;
            };
            if self.known().packlets.contains(&packlet_digest) {
                continue;
            }
            match self.index_packlet(store, keys, &packlet_digest).await {
                Ok(_) => {}
                // Collected since it was listed, or damaged: other packlets still count.
                // A full index is neither, and must not be mistaken for a missing chunk.
                Err(err @ SpaceError::PayloadTooLarge { .. }) => return Err(err),
                Err(err) if matches!(err, SpaceError::NotFound { .. }) || is_damage(&err) => {
                    warn!(key = %obj.key, error = %err, "packlet skipped");
                    if matches!(err, SpaceError::UnknownKeyId { .. }) {
                        unknown = Some(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        match self.fetch(store, keys, digest).await? {
            Some(bytes) => Ok(Some(bytes)),
            None => unknown.map_or(Ok(None), Err),
        }
    }
}

/// S3 fallback context (store + subkeys) installed after `AttachGrant`.
pub struct S3Fallback {
    /// Object store adapter.
    pub store: Arc<dyn ObjectStore>,
    /// Derived domain subkeys.
    pub keys: Arc<SpaceDomainKeys>,
}

/// [`ChunkHydrator`] trying authenticated peers, then indexed S3 packlets.
pub struct MeshHydrator {
    mesh: Arc<Mesh>,
    index: Arc<PackletIndex>,
    s3: RwLock<Option<S3Fallback>>,
}

impl MeshHydrator {
    /// Create a hydrator over `mesh` and `index`.
    #[must_use]
    pub fn new(mesh: Arc<Mesh>, index: Arc<PackletIndex>) -> Self {
        Self {
            mesh,
            index,
            s3: RwLock::new(None),
        }
    }

    /// Install or clear the S3 fallback.
    pub fn set_s3(&self, s3: Option<S3Fallback>) {
        *self.s3.write().unwrap_or_else(PoisonError::into_inner) = s3;
    }

    fn s3(&self) -> Option<(Arc<dyn ObjectStore>, Arc<SpaceDomainKeys>)> {
        self.s3
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|s| (Arc::clone(&s.store), Arc::clone(&s.keys)))
    }
}

#[async_trait]
impl ChunkHydrator for MeshHydrator {
    async fn fetch_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        for peer in self.mesh.peers().await {
            if let Ok(found) = peer.fetch_chunks(std::slice::from_ref(digest)).await {
                if let Some((_, bytes)) = found.into_iter().find(|(d, _)| d == digest) {
                    return Ok(Some(bytes));
                }
            }
        }
        match self.s3() {
            Some((store, keys)) => {
                self.index
                    .fetch_or_discover(store.as_ref(), &keys, digest)
                    .await
            }
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        fakes::InMemoryObjectStore,
        model::KeyId,
        packlet::PackletBuilder,
        ports::{Conditional, ObjectData, PutCondition, StoredRecord, SystemClock},
    };
    use std::{
        sync::atomic::{AtomicU32, Ordering},
        time::Duration,
    };

    /// Store whose first listing arrives after 2 s, and whose range requests for the packlet with
    /// the last key take 4 s.
    struct Slow {
        inner: InMemoryObjectStore,
        listings: AtomicU32,
    }

    #[async_trait]
    impl ObjectStore for Slow {
        async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
            self.inner.get(key).await
        }

        async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
            self.inner.get_record(key).await
        }

        async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
            self.inner.get_if_changed(key, etag).await
        }

        async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
            let listed = self.inner.list("packlets/").await?;
            if listed.last().is_some_and(|last| last.key == key) {
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
            self.inner.get_range(key, start, end).await
        }

        async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
            self.inner.put(key, body, condition).await
        }

        async fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key).await
        }

        async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
            let listed = self.inner.list(prefix).await;
            if self.listings.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            listed
        }
    }

    /// Store `chunk` in a packlet of its own and return the packlet's digest.
    async fn put_packlet(
        store: &InMemoryObjectStore,
        keys: &SpaceDomainKeys,
        chunk: &[u8],
    ) -> Blake3Digest {
        let mut builder = PackletBuilder::new();
        let digest = Blake3Digest::hash(chunk);
        builder.push_chunk(digest, chunk.to_vec()).unwrap();
        let packlet = builder.finish(keys).unwrap();
        let key = s3_keys::packlet(&packlet.packlet_blake3);
        let any = PutCondition::Unconditional;
        store.put(&key, packlet.bytes, any).await.unwrap();
        packlet.packlet_blake3
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_starts_again_does_not_make_another_miss_its_chunk() {
        let keys = SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST);
        let inner = InMemoryObjectStore::new(Arc::new(SystemClock));
        let index = PackletIndex::new();
        let gone = put_packlet(&inner, &keys, &[1; 9_000]).await;
        index.index_packlet(&inner, &keys, &gone).await.unwrap();
        inner.delete(&s3_keys::packlet(&gone)).await.unwrap();
        let store = Slow {
            inner,
            listings: AtomicU32::new(0),
        };

        let gone = Blake3Digest::hash(&[1; 9_000]);
        let starts_again = index.fetch_or_discover(&store, &keys, &gone);
        // The other read is of a packlet that is stored after the listing was made, and before
        // it arrives.
        let discovers = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut stored = Vec::new();
            for chunk in [vec![2; 9_000], vec![3; 9_000]] {
                stored.push((put_packlet(&store.inner, &keys, &chunk).await, chunk));
            }
            stored.sort();
            let digest = Blake3Digest::hash(&stored[0].1);
            let found = index.fetch_or_discover(&store, &keys, &digest).await;
            assert_eq!(found.unwrap().as_ref(), Some(&stored[0].1));
        };
        let (missing, ()) = tokio::join!(starts_again, discovers);
        assert_eq!(missing.unwrap(), None);
        // Afterwards the index knows both packlets that are left, and nothing else.
        assert_eq!(index.len(), 2);
    }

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
                .fetch(&store, &keys, &Blake3Digest::hash(&b))
                .await
                .unwrap(),
            Some(b)
        );
        assert_eq!(
            index
                .fetch(&store, &keys, &Blake3Digest::hash(b"missing"))
                .await
                .unwrap(),
            None
        );
        // Wrong keys cannot decrypt the header.
        let other = SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST);
        assert!(PackletIndex::new()
            .index_packlet(&store, &other, &packlet.packlet_blake3)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_chunk_survives_the_loss_of_one_of_two_packlets_that_hold_it() {
        let keys = SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST);
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        let shared = b"in both packlets ".repeat(500);
        let shared_digest = Blake3Digest::hash(&shared);
        let index = PackletIndex::new();
        let mut packlets = Vec::new();
        for other in [b"first ".repeat(900), b"second ".repeat(900)] {
            let mut builder = PackletBuilder::new();
            for chunk in [shared.clone(), other] {
                builder
                    .push_chunk(Blake3Digest::hash(&chunk), chunk)
                    .unwrap();
            }
            let packlet = builder.finish(&keys).unwrap();
            let digest = packlet.packlet_blake3;
            let any = PutCondition::Unconditional;
            let key = s3_keys::packlet(&digest);
            store.put(&key, packlet.bytes, any).await.unwrap();
            index.index_packlet(&store, &keys, &digest).await.unwrap();
            packlets.push(key);
        }

        // The index points to the packlet that was read last.
        store.delete(&packlets[1]).await.unwrap();
        let found = index.fetch_or_discover(&store, &keys, &shared_digest);
        assert_eq!(found.await.unwrap(), Some(shared));
        store.delete(&packlets[0]).await.unwrap();
        let found = index.fetch_or_discover(&store, &keys, &shared_digest);
        assert_eq!(found.await.unwrap(), None);
        assert!(index.is_empty());
    }
}

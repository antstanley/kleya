//! Cold-chunk hydration for `space-nfs`: authenticated mesh peers first, then a single
//! S3 `Range GET` per chunk against cached `.spack` packlet headers.

use crate::mesh::Mesh;
use async_trait::async_trait;
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{AEAD_SALT_BYTES, PACKLET_PREFIX_BYTES},
    model::{Blake3Digest, PackletIndexEntry},
    packlet::{decode_chunk_frame, decode_header, parse_prefix},
    ports::ObjectStore,
    Result, SpaceError,
};
use space_nfs::ChunkHydrator;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, RwLock},
};

/// Maximum chunk locations retained in the in-memory packlet index.
pub const PACKLET_INDEX_ENTRIES_MAX: usize = 1_000_000;

#[derive(Clone)]
struct ChunkLocation {
    key: String,
    salt: [u8; AEAD_SALT_BYTES],
    index: usize,
    entry: PackletIndexEntry,
}

/// Chunk → `.spack` frame location index populated from decrypted packlet headers.
#[derive(Default)]
pub struct PackletIndex {
    entries: Mutex<BTreeMap<Blake3Digest, ChunkLocation>>,
    known_packlets: Mutex<BTreeSet<Blake3Digest>>,
}

impl PackletIndex {
    /// Create an empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear all indexed chunk and packlet locations (called on unmount / grant expiry).
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.known_packlets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Number of indexed chunks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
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
        let last_prefix = u64::try_from(PACKLET_PREFIX_BYTES - 1).unwrap_or(39);
        let prefix = store
            .get_range(&key, 0, last_prefix)
            .await?
            .ok_or_else(|| SpaceError::NotFound { key: key.clone() })?;
        let (header_len, salt) = parse_prefix(&prefix)?;
        if header_len == 0 {
            return Err(SpaceError::Validation {
                reason: "packlet header_len must be non-zero".into(),
            });
        }
        let start = u64::try_from(PACKLET_PREFIX_BYTES).unwrap_or(40);
        let end = start
            .checked_add(u64::from(header_len) - 1)
            .ok_or_else(|| SpaceError::Validation {
                reason: "packlet header range overflow".into(),
            })?;
        let header_bytes = store
            .get_range(&key, start, end)
            .await?
            .ok_or_else(|| SpaceError::NotFound { key: key.clone() })?;
        let header = decode_header(keys, &salt, &header_bytes)?;
        if header.packlet_blake3 != *packlet {
            return Err(SpaceError::IntegrityMismatch {
                expected: packlet.to_hex(),
                actual: header.packlet_blake3.to_hex(),
            });
        }
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() + header.entries.len() > PACKLET_INDEX_ENTRIES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "packlet index",
                bytes: map.len() + header.entries.len(),
                max: PACKLET_INDEX_ENTRIES_MAX,
            });
        }
        for (index, entry) in header.entries.iter().enumerate() {
            map.insert(
                entry.chunk,
                ChunkLocation {
                    key: key.clone(),
                    salt,
                    index,
                    entry: entry.clone(),
                },
            );
        }
        drop(map);
        self.known_packlets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(*packlet);
        Ok(header.entries.len())
    }

    /// Hydrate one chunk with a single `Range GET`, verifying AEAD and `BLAKE3`.
    pub async fn fetch(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
    ) -> Result<Option<Vec<u8>>> {
        let loc = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(digest)
            .cloned();
        let Some(loc) = loc else {
            return Ok(None);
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
            return Ok(None);
        };
        decode_chunk_frame(keys, &loc.salt, loc.index, &loc.entry, &frame).map(Some)
    }

    /// Hydrate `digest` via a single `Range GET`, lazily indexing any newly uploaded
    /// `packlets/*.spack` headers via `Range GET` if `digest` is not yet indexed.
    pub async fn fetch_or_discover(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        digest: &Blake3Digest,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(found) = self.fetch(store, keys, digest).await? {
            return Ok(Some(found));
        }
        for obj in store.list("packlets/").await? {
            let Some(hex) = obj
                .key
                .strip_prefix("packlets/")
                .and_then(|s| s.strip_suffix(".spack"))
            else {
                continue;
            };
            let Ok(packlet_digest) = Blake3Digest::from_hex(hex) else {
                continue;
            };
            let already_known = self
                .known_packlets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&packlet_digest);
            if !already_known {
                let _ = self.index_packlet(store, keys, &packlet_digest).await?;
            }
        }
        self.fetch(store, keys, digest).await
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
        packlet::PackletBuilder,
        ports::{PutCondition, SystemClock},
    };

    #[tokio::test]
    async fn packlet_index_hydrates_single_chunk_with_range_reads() {
        let keys = SpaceDomainKeys::derive_from_master(&[2; 32]);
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
        let other = SpaceDomainKeys::derive_from_master(&[3; 32]);
        assert!(PackletIndex::new()
            .index_packlet(&store, &other, &packlet.packlet_blake3)
            .await
            .is_err());
    }
}

//! The sources that a chunk can come from: the connected peers and S3.
//!
//! [`crate::selection`] asks them, in the order and at the times that
//! [`space_core::hydration`] decides.

use crate::{
    discovery::{Discovery, Mark},
    hydrate::{Lookup, PackletIndex},
    mesh::{Mesh, PeerClient},
    selection::{failure, ChunkSource, Reply, Selection, Sources},
};
use async_trait::async_trait;
use space_core::{
    crypto::SpaceDomainKeys,
    model::{
        Blake3Digest, ChunkSourceId, HydrationPolicy, HydrationSourceStatus, IrohEndpointId,
        ReaderIdentity, SiteLabel,
    },
    ports::ObjectStore,
    progress::Progress,
    Result, SpaceError,
};
use space_nfs::{ChunkHydrator, FetchIntent};
use std::sync::{Arc, PoisonError, RwLock};

/// S3 access (store + subkeys) installed after `AttachGrant`.
pub struct S3Access {
    /// Object store adapter.
    pub store: Arc<dyn ObjectStore>,
    /// Derived domain subkeys.
    pub keys: Arc<SpaceDomainKeys>,
}

/// S3 as a source of chunks, with the discovery task that belongs to this access.
struct S3Source {
    access: S3Access,
    index: Arc<PackletIndex>,
    discovery: Discovery,
}

impl S3Source {
    fn new(access: S3Access, index: Arc<PackletIndex>) -> Self {
        let (store, keys) = (Arc::clone(&access.store), Arc::clone(&access.keys));
        Self {
            access,
            discovery: Discovery::start(Arc::clone(&index), store, keys),
            index,
        }
    }
}

/// S3 for a flight that began at `mark`.
struct StoreForFlight {
    s3: Arc<S3Source>,
    mark: Mark,
}

#[async_trait]
impl ChunkSource for StoreForFlight {
    async fn ask(&self, digest: &Blake3Digest, progress: &Progress) -> Result<Reply> {
        let (store, keys) = (self.s3.access.store.as_ref(), &self.s3.access.keys);
        let found = self.s3.index.lookup(store, keys, digest, progress).await?;
        Ok(match found {
            Lookup::Found(bytes) => Reply::Chunk(bytes),
            // Another flight has forgotten the packlet meanwhile.
            Lookup::NotIndexed => Reply::PackletGone,
            Lookup::PackletGone(gone) => {
                self.s3.discovery.forget(&gone);
                Reply::PackletGone
            }
        })
    }

    fn knows(&self, digest: &Blake3Digest) -> bool {
        self.s3.index.contains(digest)
    }

    /// `Ok(false)` is a miss: discovery has seen every packlet stored before the flight began,
    /// and none holds the chunk.
    async fn locate(&self, digest: &Blake3Digest) -> Result<bool> {
        self.s3.discovery.locate(digest, self.mark).await
    }
}

#[async_trait]
impl ChunkSource for PeerClient {
    async fn ask(&self, digest: &Blake3Digest, progress: &Progress) -> Result<Reply> {
        let digests = std::slice::from_ref(digest);
        let found = self.fetch_chunks(digests, progress).await;
        let found = found.map_err(|err| peer_failure(&err))?;
        let mut found = found.into_iter().filter(|(got, _)| got == digest);
        Ok(found
            .next()
            .map_or(Reply::Missing, |(_, bytes)| Reply::Chunk(bytes)))
    }

    fn site(&self) -> Option<SiteLabel> {
        self.site().cloned()
    }
}

/// `err` as a failure that leaves open whether the peer has the chunk. Whatever a peer sends, or a
/// session that is no longer valid, says nothing about the content, so nobody may give it up.
fn peer_failure(err: &SpaceError) -> SpaceError {
    failure(&format!("a peer did not deliver the chunk: {err}"))
}

/// [`ChunkHydrator`] over the connected peers and S3.
pub struct MeshHydrator {
    mesh: Arc<Mesh>,
    index: Arc<PackletIndex>,
    s3: RwLock<Option<Arc<S3Source>>>,
    selection: Selection,
}

impl MeshHydrator {
    /// Create a hydrator over `mesh` and `index`, without rules.
    #[must_use]
    pub fn new(mesh: Arc<Mesh>, index: Arc<PackletIndex>) -> Self {
        // Replaced before there is a source: a host is known only once it is attached.
        let nobody = ReaderIdentity {
            endpoint: IrohEndpointId::from_bytes([0; 32]),
            site: None,
        };
        Self {
            mesh,
            index,
            s3: RwLock::new(None),
            selection: Selection::new(HydrationPolicy::default(), nobody),
        }
    }

    /// Apply the rules of the Space, seen from this host.
    pub fn configure(&self, policy: HydrationPolicy, reader: ReaderIdentity) {
        self.selection.configure(policy, reader);
    }

    /// Label of this host, every connected source, and the reads that failed because of rules.
    pub async fn status(&self) -> (Option<SiteLabel>, Vec<HydrationSourceStatus>, u64) {
        let sources = self.connected().await;
        self.selection.status(&sources)
    }

    /// Install S3 access, which starts packlet discovery, or take it away, which ends discovery
    /// and every wait for it.
    ///
    /// Has to be called within a `tokio` runtime.
    pub fn set_s3(&self, access: Option<S3Access>) {
        let next = access.map(|access| Arc::new(S3Source::new(access, Arc::clone(&self.index))));
        let has_access = next.is_some();
        let mut s3 = self.s3.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = std::mem::replace(&mut *s3, next) {
            previous.discovery.stop();
        }
        // A probe holds the access it was started with, and so may a flight that is not over yet.
        self.selection.allow_probes(false);
        self.selection.allow_probes(has_access);
    }

    fn s3(&self) -> Option<Arc<S3Source>> {
        self.s3
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The sources for a flight that begins now.
    async fn connected(&self) -> Sources {
        // The mark is taken first: a chunk that a peer stores in S3 meanwhile is found by a later
        // run.
        let s3 = self.s3().map(|s3| StoreForFlight {
            mark: s3.discovery.mark(),
            s3,
        });
        let mut sources = Sources::new();
        for peer in self.mesh.peers().await {
            sources.insert(ChunkSourceId::Peer(*peer.peer()), peer);
        }
        if let Some(s3) = s3 {
            sources.insert(ChunkSourceId::S3, Arc::new(s3));
        }
        sources
    }
}

#[async_trait]
impl ChunkHydrator for MeshHydrator {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        let sources = self.connected().await;
        let found = self.selection.fetch(&sources, digest, intent).await?;
        if found.is_none() && !sources.contains_key(&ChunkSourceId::S3) {
            // Nobody has looked where the chunk ought to be.
            return Err(failure("there is no access to the store"));
        }
        Ok(found)
    }

    fn may_still_find(&self, digest: &Blake3Digest) -> bool {
        self.s3()
            .is_some_and(|s3| s3.discovery.may_still_find(digest))
    }

    fn read_failed(&self, digest: &Blake3Digest) {
        self.selection.read_failed(digest);
    }

    fn can_find(&self, digest: &Blake3Digest) -> bool {
        self.selection.may_use_store() && self.index.contains(digest)
    }
}

#[cfg(test)]
mod slow_link_tests;
#[cfg(test)]
mod tests;

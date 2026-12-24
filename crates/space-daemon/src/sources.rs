//! The sources that a chunk can come from, and the order in which a flight asks them.
//!
//! [`MeshHydrator::plan`] decides the order, and [`ask_in_turn`] puts off the peers that have
//! failed a short time ago, and all other peers once one has failed the flight. A source is asked
//! with [`Source::attempt`], which takes no longer than [`ATTEMPT_TIMEOUT`] for the transfer.

use crate::{
    discovery::{Discovery, Mark},
    hydrate::{Lookup, PackletIndex},
    limits::{ATTEMPT_TIMEOUT, PEER_LAST_AFTER_FAILURE},
    mesh::{Mesh, PeerClient},
    packlets::is_unusable,
};
use async_trait::async_trait;
use space_core::{
    crypto::SpaceDomainKeys,
    model::{Blake3Digest, IrohEndpointId},
    ports::ObjectStore,
    Result, SpaceError,
};
use space_nfs::{ChunkHydrator, FetchIntent};
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    sync::{Arc, Mutex, PoisonError, RwLock},
};
use tokio::time::Instant;
use tracing::debug;

/// How often one attempt looks up its chunk in S3: once more after a packlet was found gone.
const S3_LOOKUPS_MAX: usize = 2;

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

    /// Read `digest` from the packlet that holds it, after waiting until that is known.
    ///
    /// `Ok(None)` is a miss: discovery has seen every packlet stored before the flight that
    /// began at `mark`, and none holds the chunk.
    async fn fetch(&self, digest: &Blake3Digest, mark: Mark) -> Result<Option<Vec<u8>>> {
        let (store, keys) = (self.access.store.as_ref(), &self.access.keys);
        for _ in 0..S3_LOOKUPS_MAX {
            let located = self.discovery.locate(digest, mark);
            if !in_time("packlet discovery", located).await? {
                return Ok(None);
            }
            let read = self.index.lookup(store, keys, digest);
            match in_time("reading a chunk from S3", read).await? {
                Lookup::Found(bytes) => return Ok(Some(bytes)),
                // Another flight has forgotten the packlet meanwhile.
                Lookup::NotIndexed => {}
                Lookup::PackletGone(gone) => self.discovery.forget(&gone),
            }
        }
        Err(failure("the packlets that held the chunk are gone"))
    }
}

/// Something that may have a chunk.
trait Ask {
    /// The peer that this is, or `None` for S3.
    fn peer(&self) -> Option<IrohEndpointId>;

    /// Whether it is known where S3 has `digest`. Never for a peer.
    fn has_located(&self, digest: &Blake3Digest) -> bool;

    /// Ask once for `digest`. `Ok(None)` says that this source does not have it.
    ///
    /// Dropping the attempt at any time leaves the source usable.
    fn attempt(
        &self,
        digest: &Blake3Digest,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;
}

/// One source that a flight can ask.
enum Source {
    Peer(Arc<PeerClient>),
    S3(Arc<S3Source>, Mark),
}

impl Ask for Source {
    fn peer(&self) -> Option<IrohEndpointId> {
        match self {
            Self::Peer(peer) => Some(*peer.peer()),
            Self::S3(..) => None,
        }
    }

    fn has_located(&self, digest: &Blake3Digest) -> bool {
        match self {
            Self::Peer(_) => false,
            Self::S3(s3, _) => s3.index.contains(digest),
        }
    }

    async fn attempt(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Peer(peer) => {
                let found = peer.fetch_chunks(std::slice::from_ref(digest));
                let found = in_time("reading a chunk from a peer", found).await?;
                let mut found = found.into_iter().filter(|(got, _)| got == digest);
                Ok(found.next().map(|(_, bytes)| bytes))
            }
            Self::S3(s3, mark) => s3.fetch(digest, *mark).await,
        }
    }
}

/// Peers that failed a short time ago, with the time of the last failure.
#[derive(Default)]
struct Failures(Mutex<BTreeMap<IrohEndpointId, Instant>>);

impl Failures {
    /// Position of the source to ask next: the first one that has not failed lately, or else the
    /// first one.
    fn next<S: Ask>(&self, sources: &[S]) -> usize {
        assert!(!sources.is_empty());
        let failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is_put_off = |peer: IrohEndpointId| {
            let at = failed.get(&peer);
            at.is_some_and(|at| at.elapsed() < PEER_LAST_AFTER_FAILURE)
        };
        let next = sources
            .iter()
            .position(|source| !source.peer().is_some_and(is_put_off));
        next.unwrap_or(0)
    }

    /// Remember whether `peer` has answered.
    fn record(&self, peer: IrohEndpointId, answered: bool) {
        let mut failed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        failed.retain(|_, at| at.elapsed() < PEER_LAST_AFTER_FAILURE);
        if answered {
            failed.remove(&peer);
        } else {
            failed.insert(peer, Instant::now());
        }
    }
}

/// Ask `sources` for `digest`, one after another, until one has it.
///
/// Which one is next is decided after each attempt, so a flight also passes over a peer that has
/// failed another flight meanwhile. Once a peer has failed this one, S3 is next if it is known to
/// have the chunk. Peers often hang together, when the network between the hosts does, and three
/// attempts take all the time that a cold read has.
///
/// If none has it, an error that leaves open whether the chunk can still be had is returned rather
/// than one that says that a source has it damaged. Callers give up content for the latter.
async fn ask_in_turn<S: Ask>(
    mut sources: Vec<S>,
    failures: &Failures,
    digest: &Blake3Digest,
) -> Result<Option<Vec<u8>>> {
    let mut last_error: Option<SpaceError> = None;
    while !sources.is_empty() {
        let located = sources
            .iter()
            .position(|source| last_error.is_some() && source.has_located(digest));
        let source = sources.remove(located.unwrap_or_else(|| failures.next(&sources)));
        let answer = source.attempt(digest).await;
        if let Some(peer) = source.peer() {
            failures.record(peer, answer.is_ok());
        }
        match answer {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => {}
            Err(err) => {
                debug!(chunk = %digest.to_hex(), error = %err, "a source failed");
                if last_error.as_ref().is_none_or(is_unusable) {
                    last_error = Some(err);
                }
            }
        }
    }
    // A source that failed may have the chunk, so this is a miss only if all of them missed.
    last_error.map_or(Ok(None), Err)
}

/// [`ChunkHydrator`] over the connected peers and S3.
pub struct MeshHydrator {
    mesh: Arc<Mesh>,
    index: Arc<PackletIndex>,
    s3: RwLock<Option<Arc<S3Source>>>,
    failures: Failures,
}

impl MeshHydrator {
    /// Create a hydrator over `mesh` and `index`.
    #[must_use]
    pub fn new(mesh: Arc<Mesh>, index: Arc<PackletIndex>) -> Self {
        Self {
            mesh,
            index,
            s3: RwLock::new(None),
            failures: Failures::default(),
        }
    }

    /// Install S3 access, which starts packlet discovery, or take it away, which ends discovery
    /// and every wait for it.
    ///
    /// Has to be called within a `tokio` runtime.
    pub fn set_s3(&self, access: Option<S3Access>) {
        let next = access.map(|access| Arc::new(S3Source::new(access, Arc::clone(&self.index))));
        let mut s3 = self.s3.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = std::mem::replace(&mut *s3, next) {
            previous.discovery.stop();
        }
    }

    fn s3(&self) -> Option<Arc<S3Source>> {
        self.s3
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The sources for a flight that begins now, in the order to ask them: peers by endpoint,
    /// then S3.
    async fn plan(&self) -> Vec<Source> {
        // Taken first: a chunk that a peer stores in S3 meanwhile is found by a later run.
        let s3 = self.s3().map(|s3| {
            let mark = s3.discovery.mark();
            Source::S3(s3, mark)
        });
        let peers = self.mesh.peers().await.into_iter().map(Source::Peer);
        peers.chain(s3).collect()
    }
}

#[async_trait]
impl ChunkHydrator for MeshHydrator {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        _intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        let sources = self.plan().await;
        let has_s3 = sources.iter().any(|source| source.peer().is_none());
        let found = ask_in_turn(sources, &self.failures, digest).await?;
        if found.is_none() && !has_s3 {
            // Nobody has looked where the chunk ought to be.
            return Err(failure("there is no access to the store"));
        }
        Ok(found)
    }

    fn may_still_find(&self, digest: &Blake3Digest) -> bool {
        self.s3()
            .is_some_and(|s3| s3.discovery.may_still_find(digest))
    }
}

async fn in_time<T>(what: &str, attempt: impl Future<Output = Result<T>>) -> Result<T> {
    let answer = tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await;
    answer.unwrap_or_else(|_| Err(failure(&format!("{what} took too long"))))
}

fn failure(reason: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(reason.to_owned()))
}

#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod slow_link_tests;
#[cfg(test)]
mod tests;

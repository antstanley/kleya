//! Hosts of a Space that find each other through `peers/`, and what they read from each other.

use super::*;
use async_trait::async_trait;
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{HYDRATION_PREFETCH_INFLIGHT_MAX, PEER_REFRESH_SECONDS},
    model::{ChunkSourceId, KeyId},
    packlet::PackletBuilder,
};
use space_daemon::{
    hydrate::PackletIndex,
    limits::PEER_DIAL_TIMEOUT,
    selection::{ChunkSource, Request},
    sources::{MeshHydrator, PeerSource},
};
use space_nfs::{ChunkFlights, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Longest wait for a connection, which is dialed right after an attach.
pub(super) const PATIENCE: Duration = Duration::from_secs(20);
const _: () = assert!(PATIENCE.as_secs() < PEER_DIAL_TIMEOUT.as_secs());

/// One host with its own `kleyad` and `kleya-spaced`.
pub(super) struct Host {
    _tmp: TempDir,
    pub(super) kleyad: TestKleyad,
    pub(super) daemon: RunningDaemon,
}

impl Host {
    pub(super) async fn start(store: &Arc<InMemoryObjectStore>) -> Self {
        let tmp = short_tmp();
        let kleyad = TestKleyad::start(tmp.path().join("run")).await;
        let state = tmp.path().join("state");
        let daemon = spawn_daemon("alpha", &kleyad.run_dir, &state, Arc::clone(store));
        Self {
            _tmp: tmp,
            kleyad,
            daemon,
        }
    }

    /// Attach the Space, and wait until other hosts can reach it here.
    pub(super) async fn attach(&self, auth: &SpaceAuthority) {
        attach_via_ipc(&self.daemon, auth, None).await;
        let mesh = self.daemon.daemon().mesh();
        wait_until(PATIENCE, || async { mesh.is_registered() }).await;
    }

    /// Wait until this host has dialed exactly `peers` itself.
    pub(super) async fn dials(&self, peers: &[&Self]) {
        let expected = peers.iter().map(|peer| peer.kleyad.endpoint_id).collect();
        wait_until(PATIENCE, || {
            let mesh = Arc::clone(self.daemon.daemon().mesh());
            let expected = &expected;
            async move { mesh.outbound_peers().await == *expected }
        })
        .await;
    }

    async fn online_peers(&self) -> u64 {
        self.daemon.daemon().mesh().online_peer_count().await
    }

    /// Read `content`, which only a peer has, through the mounted file system.
    async fn reads(&self, name: &str, content: &[u8]) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let blake3 = Blake3Digest::hash(content);
        let payload = InodePayload::SingleChunk { blake3 };
        let path = format!("artifacts/{name}");
        let size = content.len() as u64;
        let ino = vfs
            .seed_remote_file(&path, 0o444, size, payload, None, true)
            .unwrap();
        let count = u32::try_from(content.len()).unwrap();
        let read = vfs.read(ino, 0, count).await.unwrap();
        assert_eq!(read.data, content);
    }

    pub(super) async fn stop(self) {
        self.daemon.shutdown().await.unwrap();
        self.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_attached_hosts_connect_without_help_and_fetch_from_each_other() {
    let auth = SpaceAuthority::new("alpha", 0x31);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    a.attach(&auth).await;
    a.dials(&[]).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;
    // An attach looks for peers again, without waiting for the next refresh.
    a.attach(&auth).await;
    a.dials(&[&b]).await;
    for host in [&a, &b] {
        wait_until(PATIENCE, || async {
            host.daemon.daemon().mesh().authenticated_inbound_count() == 1
        })
        .await;
        // One session in each direction is one peer.
        assert_eq!(host.online_peers().await, 1);
    }

    let from_a = b"held by a ".repeat(2_000);
    let from_b = b"held by b ".repeat(2_000);
    a.daemon.daemon().publish_chunk(&from_a).unwrap();
    b.daemon.daemon().publish_chunk(&from_b).unwrap();
    b.reads("from-a", &from_a).await;
    a.reads("from-b", &from_b).await;
    b.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_does_not_dial_itself_a_stranger_or_a_peer_that_has_left() {
    let auth = SpaceAuthority::new("alpha", 0x32);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    // Not signed for this Space, and not even a record.
    let any = PutCondition::Unconditional;
    let key = format!("peers/{}.sealed", "ab".repeat(32));
    store.put(&key, b"no record".to_vec(), any).await.unwrap();
    a.attach(&auth).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;

    a.stop().await;
    wait_until(PATIENCE, || async { b.online_peers().await == 0 }).await;
    b.attach(&auth).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.online_peers().await, 0);
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_dialed_while_the_space_is_detached_is_not_kept() {
    let auth = SpaceAuthority::new("alpha", 0x34);
    // With a store of its own, neither host finds the other and dials it before the test does.
    let store = || {
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        auth.init(&store);
        Arc::new(store)
    };
    let (a, b) = (Host::start(&store()).await, Host::start(&store()).await);
    a.attach(&auth).await;
    b.attach(&auth).await;
    let addrs = a.kleyad.direct_addrs.clone();
    let mesh = b.daemon.daemon().mesh();
    // The dial has begun with the grant when that is taken away.
    let (dialed, detached) = tokio::join!(
        mesh.connect_peer(a.kleyad.endpoint_id, None, addrs),
        mesh.set_auth(None)
    );
    detached.unwrap();
    let refusal = dialed.err().unwrap().to_string();
    assert!(refusal.contains("was detached"), "{refusal}");
    assert!(mesh.outbound_peers().await.is_empty());
    wait_until(PATIENCE, || async { a.online_peers().await == 0 }).await;
    b.stop().await;
    a.stop().await;
}

/// A flush gives up content that is damaged, and a peer that was not asked has not said so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_is_no_longer_valid_leaves_open_whether_the_peer_has_a_chunk() {
    let auth = SpaceAuthority::new("alpha", 0x36);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    a.attach(&auth).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;
    let digest = a.daemon.daemon().publish_chunk(b"only there").unwrap();
    let peer = b.daemon.daemon().mesh().peers().await.remove(0);
    b.stop().await;
    let refused = peer.fetch_chunks(&[digest], &Progress::default()).await;
    let refused = refused.unwrap_err();
    assert!(
        matches!(refused, SpaceError::Unauthorized { .. }),
        "{refused}"
    );
    let request = Request::single(ChunkSourceId::Peer(*peer.peer()));
    let source = PeerSource::new(peer, Arc::default());
    let failed = source.ask(&digest, &request).await;
    let failed = failed.unwrap_err();
    assert!(matches!(failed, SpaceError::Io(_)), "{failed}");
    assert!(failed.to_string().contains(&refused.to_string()));
    a.stop().await;
}

/// The refresh would do it later than this test waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_whose_session_has_ended_is_dialed_again_without_waiting_for_the_refresh() {
    const { assert!(PATIENCE.as_secs() < PEER_REFRESH_SECONDS) };
    let auth = SpaceAuthority::new("alpha", 0x38);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    a.attach(&auth).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;
    for round in 0..2 {
        let session = b.daemon.daemon().mesh().peers().await.remove(0);
        a.daemon.daemon().mesh().disconnect_all().await;
        wait_until(PATIENCE, || async { !session.is_alive() }).await;
        b.dials(&[&a]).await;
        let content = format!("only at the peer, {round}").into_bytes();
        a.daemon.daemon().publish_chunk(&content).unwrap();
        b.reads(&format!("file-{round}"), &content).await;
    }
    b.stop().await;
    a.stop().await;
}

/// Counts the chunks that flights ask `inner` for.
struct Counted {
    inner: MeshHydrator,
    asked: AtomicUsize,
}

#[async_trait]
impl ChunkHydrator for Counted {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> space_core::Result<Option<Vec<u8>>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch_chunk(digest, intent).await
    }
}

/// Which chunks are small is known from the packlets in S3. The peer has them before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_sends_many_small_chunks_for_one_request() {
    const CHUNKS: usize = 4 * HYDRATION_PREFETCH_INFLIGHT_MAX;
    // Shown if the test fails. It says why a request has not brought what it took along.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("space_daemon=debug,space_nfs=debug")
        .with_test_writer()
        .try_init();
    let auth = SpaceAuthority::new("alpha", 0x37);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    a.attach(&auth).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;
    let mut packlet = PackletBuilder::new();
    let mut digests = Vec::new();
    for number in 0..CHUNKS {
        let content = format!("small chunk {number}").into_bytes();
        let digest = a.daemon.daemon().publish_chunk(&content).unwrap();
        packlet.push_chunk(digest, content).unwrap();
        digests.push(digest);
    }
    let gone = b"not at the peer".to_vec();
    digests.push(Blake3Digest::hash(&gone));
    packlet.push_chunk(digests[CHUNKS], gone).unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST);
    let packlet = packlet.finish(&keys).unwrap();
    let elsewhere = InMemoryObjectStore::new(Arc::new(SystemClock));
    let key = s3_keys::packlet(&packlet.packlet_blake3);
    let any = PutCondition::Unconditional;
    elsewhere.put(&key, packlet.bytes, any).await.unwrap();
    let index = Arc::new(PackletIndex::new());
    let indexed = index.index_packlet(&elsewhere, &keys, &packlet.packlet_blake3);
    assert_eq!(indexed.await.unwrap(), CHUNKS + 1);

    let mesh = Arc::clone(b.daemon.daemon().mesh());
    let hydrator = Arc::new(Counted {
        inner: MeshHydrator::new(mesh, index),
        asked: AtomicUsize::new(0),
    });
    let dir = tempfile::tempdir().unwrap();
    let cache = EncryptedLocalStore::open(dir.path(), [3; 32], 1 << 30).unwrap();
    let cache = Arc::new(cache);
    let source = Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>;
    let flights = ChunkFlights::new(Arc::clone(&cache), source, ColdReadPolicy::default());
    flights.prefetch(&digests);
    wait_until(PATIENCE, || async { flights.is_empty() }).await;
    let (last, others) = digests.split_last().unwrap();
    for digest in others {
        assert!(cache.get_cached_chunk(digest).unwrap().is_some());
    }
    assert!(cache.get_cached_chunk(last).unwrap().is_none());
    let (_, sources, _) = hydrator.inner.status().await;
    let at_peer = sources.iter().find(|at| at.source != ChunkSourceId::S3);
    let at_peer = at_peer.unwrap();
    // Those that came along have never asked for themselves. The others are as many as can begin
    // before the first request takes chunks along, and the one that the peer does not have.
    let asked = hydrator.asked.load(Ordering::SeqCst);
    assert!(
        asked <= HYDRATION_PREFETCH_INFLIGHT_MAX + 1,
        "{asked} flights asked, so some chunks were left behind by the request that took them \
         along; the log above says why: {at_peer:?}"
    );
    // The peer has sent no chunk twice.
    assert_eq!(at_peer.hits, CHUNKS as u64, "{at_peer:?}");
    b.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_fetch_leaves_the_session_usable() {
    let auth = SpaceAuthority::new("alpha", 0x33);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (a, b) = (Host::start(&store).await, Host::start(&store).await);
    a.attach(&auth).await;
    b.attach(&auth).await;
    b.dials(&[&a]).await;
    let content = b"wanted in the end ".repeat(4_000);
    let digest = a.daemon.daemon().publish_chunk(&content).unwrap();
    let peer = b.daemon.daemon().mesh().peers().await.remove(0);

    // More than a peer lets this host have open at once.
    for round in 0..300_u64 {
        let limit = Duration::from_micros(20 * (round % 50));
        let _ =
            tokio::time::timeout(limit, peer.fetch_chunks(&[digest], &Progress::default())).await;
    }
    let got =
        tokio::time::timeout(PATIENCE, peer.fetch_chunks(&[digest], &Progress::default())).await;
    assert_eq!(got.unwrap().unwrap(), vec![(digest, content)]);
    assert!(peer.is_alive());
    b.stop().await;
    a.stop().await;
}

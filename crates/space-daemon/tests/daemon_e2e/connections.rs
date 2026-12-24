//! Hosts of a Space that find each other through `peers/`, and what they read from each other.

use super::*;
use space_daemon::{limits::PEER_DIAL_TIMEOUT, selection::ChunkSource};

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
    let store = || Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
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
    let failed = ChunkSource::ask(peer.as_ref(), &digest, &Progress::default()).await;
    let failed = failed.unwrap_err();
    assert!(matches!(failed, SpaceError::Io(_)), "{failed}");
    assert!(failed.to_string().contains(&refused.to_string()));
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_fetch_leaves_the_session_usable() {
    let auth = SpaceAuthority::new("alpha", 0x33);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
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

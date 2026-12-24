//! Calls of one NFS connection are served at the same time, within bounds.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use async_trait::async_trait;
use space_core::{
    limits::HYDRATION_INFLIGHT_CHUNKS_MAX,
    model::{Blake3Digest, InodePayload, SpaceName, WorkspaceName},
    Result,
};
use space_nfs::{
    limits::{NFS_COLD_RPCS_MAX, NFS_INFLIGHT_RPCS_MAX},
    proto::{nfs_proc, NfsStat3, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    ChunkHydrator, ChunkOrigin, ColdReadPolicy, EncryptedLocalStore, FetchIntent, NfsEndpoint,
    NfsServer, NfsServerHandle, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use support::{accepted, endpoints, private_dir, read_args, space, RpcClient};
use tokio::{sync::watch, time::timeout};

/// Far longer than anything here takes, so that only a hang reaches it.
const LIMIT: Duration = Duration::from_secs(30);

/// Source of chunks that answers nothing until it is opened.
struct Gate {
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
    open: watch::Sender<bool>,
    fetching: AtomicUsize,
}

/// Counts a fetch until it ends or is given up.
struct Fetching<'a>(&'a AtomicUsize);

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChunkHydrator for Gate {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.fetching.fetch_add(1, Ordering::SeqCst);
        let _fetching = Fetching(&self.fetching);
        let _ = self.open.subscribe().wait_for(|open| *open).await;
        Ok(self.chunks.get(digest).cloned())
    }

    fn may_still_find(&self, digest: &Blake3Digest) -> bool {
        assert!(self.chunks.contains_key(digest), "the source fails");
        false
    }
}

impl Gate {
    async fn wait_for_fetches(&self, count: usize) {
        let fetching = || self.fetching.load(Ordering::SeqCst);
        wait_until(count, fetching).await;
    }
}

async fn wait_until(count: usize, now: impl Fn() -> usize) {
    let reached = async {
        while now() != count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let waited = timeout(LIMIT, reached).await;
    assert!(waited.is_ok(), "{} and not {count} fetches", now());
}

/// Source that has nothing at first, and has everything after `failures` fetches.
struct Late {
    chunk: Vec<u8>,
    failures: usize,
    fetches: AtomicUsize,
}

#[async_trait]
impl ChunkHydrator for Late {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        assert_eq!(*digest, Blake3Digest::hash(&self.chunk));
        let fetch = self.fetches.fetch_add(1, Ordering::SeqCst);
        Ok((fetch >= self.failures).then(|| self.chunk.clone()))
    }
}

/// Without a window for `NFS3ERR_JUKEBOX`, as on macOS, the reply waits until a source has the
/// chunk. Within such a window, the client is told to repeat the call.
#[tokio::test]
async fn a_cold_read_is_held_or_repeated_until_a_source_has_the_chunk() {
    for (window, expected) in [(Duration::ZERO, NfsStat3::Ok), (LIMIT, NfsStat3::Jukebox)] {
        let dir = private_dir();
        let source = Arc::new(Late {
            chunk: cold_content(0),
            failures: 3,
            fetches: AtomicUsize::new(0),
        });
        let store = EncryptedLocalStore::open(dir.path(), [1; 32], 1 << 20).unwrap();
        let policy = ColdReadPolicy {
            jukebox_window: window,
            timeout_window: LIMIT,
        };
        let name = SpaceName::new("alpha").unwrap();
        let hydrator = Arc::clone(&source) as _;
        let vfs = Arc::new(SpaceVfs::new(name, Arc::new(store), hydrator, policy).unwrap());
        seed_cold(&vfs, "cold", &source.chunk);
        let ino = vfs.lookup_rel_path("cold").unwrap().unwrap();
        let read = timeout(2 * LIMIT, vfs.read(ino, 0, 65_536)).await.unwrap();
        let fetches = source.fetches.load(Ordering::SeqCst);
        match read {
            Ok(read) => assert!(read.data == source.chunk && fetches == 4, "{fetches}"),
            Err((status, _)) => assert_eq!((status, fetches), (expected, 1)),
        }
    }
}

#[test]
fn only_apples_client_is_never_told_to_repeat_a_cold_read() {
    let policy = ColdReadPolicy::default();
    assert_eq!(policy.jukebox_window.is_zero(), cfg!(target_os = "macos"));
    assert_eq!(policy.timeout_window, Duration::from_secs(15));
}

fn cold_content(index: usize) -> Vec<u8> {
    format!("cold file {index} ").repeat(400).into_bytes()
}

/// A mounted Space with `ws/dev/warm`, and with files `ws/dev/<n>/cold` whose content is remote.
/// Each has a directory of its own, so that a read of one does not fetch the others as well.
struct Mounted {
    gate: Arc<Gate>,
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    client: RpcClient,
    /// Handle of `ws/dev`.
    dev: Vec<u8>,
    warm: Vec<u8>,
    cold: Vec<Vec<u8>>,
    _dir: tempfile::TempDir,
}

impl Mounted {
    async fn new(endpoint: NfsEndpoint, cold_files: usize) -> Self {
        Self::with_policy(endpoint, cold_files, ColdReadPolicy::default()).await
    }

    async fn with_policy(endpoint: NfsEndpoint, cold_files: usize, policy: ColdReadPolicy) -> Self {
        let dir = private_dir();
        let contents = (0..cold_files).map(cold_content);
        let gate = Arc::new(Gate {
            chunks: contents.map(|c| (Blake3Digest::hash(&c), c)).collect(),
            open: watch::channel(false).0,
            fetching: AtomicUsize::new(0),
        });
        let store = EncryptedLocalStore::open(dir.path(), [1; 32], 1 << 30).unwrap();
        let name = SpaceName::new("alpha").unwrap();
        let vfs = SpaceVfs::new(name, Arc::new(store), Arc::clone(&gate) as _, policy);
        let vfs = Arc::new(vfs.unwrap());
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        for index in 0..cold_files {
            seed_cold(&vfs, &format!("ws/dev/{index}/cold"), &cold_content(index));
        }
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let mut at = client.mount("alpha", &server).await;
        for name in ["ws", "dev"] {
            at = client.lookup(&at, name).await.1.unwrap();
        }
        let warm = client.create_unchecked(&at, "warm").await.1.unwrap();
        assert_eq!(client.write_file(&warm, 0, b"warm").await.0, 0);
        let mut cold = Vec::new();
        for index in 0..cold_files {
            let directory = client.lookup(&at, &index.to_string()).await.1.unwrap();
            cold.push(client.lookup(&directory, "cold").await.1.unwrap());
        }
        Self {
            gate,
            vfs,
            server,
            client,
            dev: at,
            warm,
            cold,
            _dir: dir,
        }
    }

    /// Ask for the start of a cold file without waiting for the reply.
    async fn send_cold_read(&mut self, index: usize) -> u32 {
        let args = read_args(&self.cold[index], 0, 65_536);
        let sent = self.client.send(NFS_PROGRAM, nfs_proc::READ, &args);
        sent.await.unwrap()
    }

    async fn receive(&mut self) -> (u32, Vec<u8>) {
        let (xid, reply) = timeout(LIMIT, self.client.receive())
            .await
            .unwrap()
            .unwrap();
        (xid, accepted(&reply))
    }

    async fn read_warm(&mut self) {
        let read = self.client.read_file(&self.warm, 0, 100);
        assert_eq!(timeout(LIMIT, read).await.unwrap(), (0, b"warm".to_vec()));
    }
}

fn seed_cold(vfs: &SpaceVfs, path: &str, content: &[u8]) {
    let blake3 = Blake3Digest::hash(content);
    let payload = InodePayload::SingleChunk { blake3 };
    let size = content.len() as u64;
    vfs.seed_remote_file(path, 0o644, size, payload, None, false)
        .unwrap();
}

fn status(result: &[u8]) -> u32 {
    XdrReader::new(result).read_u32().unwrap()
}

/// The data in the result of a `READ3` that succeeded.
fn data(result: &[u8]) -> Vec<u8> {
    assert_eq!(status(result), 0);
    // Status, attributes with the word that announces them, count and end of file.
    let mut r = XdrReader::new(&result[4 + 4 + 84 + 4 + 4..]);
    r.read_opaque(65_536).unwrap()
}

#[tokio::test]
async fn a_stalled_cold_read_does_not_delay_a_warm_one() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 1).await;
        let cold = space.send_cold_read(0).await;
        space.gate.wait_for_fetches(1).await;
        // `read_file` checks that the next reply is its own.
        space.read_warm().await;
        space.gate.open.send_replace(true);
        let (xid, result) = space.receive().await;
        assert_eq!(xid, cold);
        assert_eq!(data(&result), cold_content(0));
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn warm_reads_go_on_while_as_many_cold_ones_wait_as_may() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, NFS_COLD_RPCS_MAX + 1).await;
        let mut waiting = BTreeMap::new();
        for count in [NFS_COLD_RPCS_MAX - 1, NFS_COLD_RPCS_MAX] {
            for index in waiting.len()..count {
                waiting.insert(space.send_cold_read(index).await, index);
            }
            wait_until(count, || space.vfs.flights().len()).await;
            space.read_warm().await;
        }
        // Those that wait are more than the fetches that run.
        let running = HYDRATION_INFLIGHT_CHUNKS_MAX;
        const { assert!(HYDRATION_INFLIGHT_CHUNKS_MAX < NFS_COLD_RPCS_MAX) };
        space.gate.wait_for_fetches(running).await;
        // One more is put off at once, a read as well as a change.
        let late = space.cold[NFS_COLD_RPCS_MAX].clone();
        let read = space.client.read_file(&late, 0, 10).await;
        assert_eq!(read, (NfsStat3::Jukebox as u32, Vec::new()));
        let before = space.client.getattr(&late).await;
        let written = space.client.write_file(&late, 0, b"changed").await;
        assert_eq!(written.0, NfsStat3::Jukebox as u32);
        assert_eq!(space.client.getattr(&late).await, before);
        space.gate.wait_for_fetches(running).await;

        space.gate.open.send_replace(true);
        while !waiting.is_empty() {
            let (xid, result) = space.receive().await;
            let index = waiting.remove(&xid).unwrap();
            assert_eq!(data(&result), cold_content(index));
        }
        let read = space.client.read_file(&late, 0, 9).await;
        assert_eq!(read, (0, b"cold file".to_vec()));
        space.server.shutdown().await;
    }
}

/// Send `count` writes of one letter each to a file, next to one another.
async fn send_writes(space: &mut Mounted, file: &[u8], count: usize) -> BTreeSet<u32> {
    let mut sent = BTreeSet::new();
    for offset in 0..count {
        let mut w = XdrWriter::new();
        w.write_opaque(file);
        w.write_u64(offset as u64);
        w.write_u32(1);
        w.write_u32(2);
        w.write_opaque(b"x");
        let args = w.into_bytes();
        let write = space.client.send(NFS_PROGRAM, nfs_proc::WRITE, &args);
        sent.insert(write.await.unwrap());
    }
    sent
}

/// A client writes a large file with as many calls at a time as it may have.
#[tokio::test]
async fn writes_that_wait_only_for_one_another_are_never_put_off() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 0).await;
        let file = space.client.create_unchecked(&space.dev, "large").await;
        let file = file.1.unwrap();
        let ino = space.vfs.lookup_rel_path("ws/dev/large").unwrap().unwrap();
        let count = NFS_INFLIGHT_RPCS_MAX - 1;
        const { assert!(NFS_INFLIGHT_RPCS_MAX - 1 > NFS_COLD_RPCS_MAX) };
        let locks = space.vfs.inode_locks().clone();
        let first = locks.exclusive(ino).await;
        let mut sent = send_writes(&mut space, &file, count).await;
        wait_until(1 + count, || locks.users(ino)).await;
        space.read_warm().await;
        drop(first);
        while !sent.is_empty() {
            let (xid, result) = space.receive().await;
            assert_eq!(status(&result), 0);
            assert!(sent.remove(&xid));
        }
        let content = space.client.read_file(&file, 0, 1_000).await;
        assert_eq!(content, (0, vec![b'x'; count]));
        space.server.shutdown().await;
    }
}

/// They wait for as long as the chunk that the first one needs, so they leave places for others.
#[tokio::test]
async fn writes_behind_one_that_waits_for_a_chunk_are_put_off_beyond_the_limit() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 1).await;
        let file = space.cold[0].clone();
        let count = NFS_INFLIGHT_RPCS_MAX - 1;
        let mut sent = send_writes(&mut space, &file, count).await;
        for _ in NFS_COLD_RPCS_MAX..count {
            let (xid, result) = space.receive().await;
            assert_eq!(status(&result), NfsStat3::Jukebox as u32);
            assert!(sent.remove(&xid));
        }
        assert_eq!(sent.len(), NFS_COLD_RPCS_MAX);
        space.read_warm().await;
        space.gate.open.send_replace(true);
        while !sent.is_empty() {
            let (xid, result) = space.receive().await;
            assert_eq!(status(&result), 0);
            assert!(sent.remove(&xid));
        }
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn a_client_that_leaves_takes_its_waiting_calls_along() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 2).await;
        space.send_cold_read(0).await;
        let mut w = XdrWriter::new();
        w.write_opaque(&space.cold[1]);
        w.write_u64(0);
        w.write_u32(7);
        w.write_u32(2);
        w.write_opaque(b"changed");
        let write = w.into_bytes();
        let sent = space.client.send(NFS_PROGRAM, nfs_proc::WRITE, &write);
        sent.await.unwrap();
        space.gate.wait_for_fetches(2).await;
        let ino = space.vfs.lookup_rel_path("ws/dev/1/cold").unwrap().unwrap();
        assert!(space.vfs.inode_locks().try_exclusive(ino).is_none());
        space.client = RpcClient::connect(space.server.address()).await;
        // The write has let go of the file. Its fetch belongs to the Space and goes on.
        let unlocked = space.vfs.inode_locks().exclusive(ino);
        drop(timeout(LIMIT, unlocked).await.unwrap());
        assert_eq!(space.gate.fetching.load(Ordering::SeqCst), 2);
        space.gate.open.send_replace(true);
        let read = space.client.read_file(&space.cold[1], 0, 9).await;
        assert_eq!(read, (0, b"cold file".to_vec()), "a dropped call wrote");
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn a_shutdown_gives_up_only_what_waits() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 1).await;
        let cold = space.send_cold_read(0).await;
        space.gate.wait_for_fetches(1).await;
        let ino = space.vfs.lookup_rel_path("ws/dev/warm").unwrap().unwrap();
        timeout(LIMIT, space.server.shutdown()).await.unwrap();
        space.gate.wait_for_fetches(0).await;
        // The reply may still arrive before the connection is closed.
        if let Some((xid, reply)) = space.client.receive().await {
            assert_eq!(xid, cold);
            assert_eq!(status(&accepted(&reply)), NfsStat3::Stale as u32);
        }
        assert!(space.client.receive().await.is_none());
        assert_eq!(space.vfs.read(ino, 0, 10).await.unwrap().data, b"warm");
    }
}

/// Source whose fetches take a while to end after they have been given up.
struct Lingering {
    begun: AtomicUsize,
    ended: Arc<AtomicUsize>,
}

struct Linger(Arc<AtomicUsize>);

impl Drop for Linger {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(300));
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChunkHydrator for Lingering {
    async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        let _linger = Linger(Arc::clone(&self.ended));
        self.begun.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}

/// What a teardown does next must not meet a call that is still at work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_has_ended_every_call_when_it_says_so() {
    for (is_revoked, unread) in [(true, 0), (false, 0), (false, 32)] {
        let dir = private_dir();
        let source = Arc::new(Lingering {
            begun: AtomicUsize::new(0),
            ended: Arc::default(),
        });
        let vfs = space(dir.path(), "alpha", Arc::clone(&source) as _);
        for index in 0..3 {
            seed_cold(&vfs, &format!("cold-{index}"), &cold_content(index));
        }
        let content = vec![1; 60_000];
        seed_cold(&vfs, "warm", &content);
        let digest = Blake3Digest::hash(&content);
        let cached = vfs
            .store()
            .put_cached_chunk(&digest, &content, ChunkOrigin::Read);
        cached.unwrap();
        let endpoint = NfsEndpoint::UnixSocket(dir.path().join("nfs.sock"));
        let server = NfsServer::bind(endpoint, vfs).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("alpha", &server).await;
        let warm = client.lookup(&root, "warm").await.1.unwrap();
        let mut calls = Vec::new();
        for index in 0..3 {
            let file = client.lookup(&root, &format!("cold-{index}")).await;
            calls.push(read_args(&file.1.unwrap(), 0, 10));
        }
        // Replies that the client does not read, so that none can be written any more.
        for _ in 0..unread {
            calls.push(read_args(&warm, 0, 60_000));
        }
        for args in calls {
            let sent = client.send(NFS_PROGRAM, nfs_proc::READ, &args);
            sent.await.unwrap();
        }
        let waiting = async {
            while source.begun.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(LIMIT, waiting).await.unwrap();
        if is_revoked {
            timeout(LIMIT, server.revoke()).await.unwrap();
            assert_eq!(source.ended.load(Ordering::SeqCst), 3);
        }
        timeout(LIMIT, server.shutdown()).await.unwrap();
        assert_eq!(source.ended.load(Ordering::SeqCst), 3);
    }
}

/// The client then repeats what is unanswered on a new connection, and is not left to wait.
#[tokio::test]
async fn a_call_that_cannot_be_answered_closes_the_connection() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        // A chunk that is not there at once is given up, and before that the gate is asked
        // whether it may turn up. It panics if it does not have the chunk.
        let policy = ColdReadPolicy {
            jukebox_window: Duration::ZERO,
            timeout_window: Duration::ZERO,
        };
        let mut space = Mounted::with_policy(endpoint, 0, policy).await;
        seed_cold(&space.vfs, "ws/dev/broken", b"has no source");
        space.gate.open.send_replace(true);
        let broken = space.client.lookup(&space.dev, "broken").await;
        let args = read_args(&broken.1.unwrap(), 0, 10);
        let sent = space.client.send(NFS_PROGRAM, nfs_proc::READ, &args);
        sent.await.unwrap();
        let closed = timeout(LIMIT, space.client.receive()).await.unwrap();
        assert!(closed.is_none(), "{closed:?}");
        space.client = RpcClient::connect(space.server.address()).await;
        space.read_warm().await;
        space.server.shutdown().await;
    }
}

/// Large and small replies that are ready together are not mixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_reply_is_written_as_a_whole() {
    const ROUNDS: usize = 20;
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, 0).await;
        let large = vec![7; 1024 * 1024];
        let warm = space.warm.clone();
        assert_eq!(space.client.write_file(&warm, 0, &large).await.0, 0);
        let mut expected = BTreeSet::new();
        for round in 0..ROUNDS * 2 {
            let count = if round % 2 == 0 { 65_536 } else { 5 };
            let args = read_args(&warm, 0, count);
            let sent = space.client.send(NFS_PROGRAM, nfs_proc::READ, &args);
            expected.insert((sent.await.unwrap(), count as usize));
        }
        for _ in 0..ROUNDS * 2 {
            let (xid, result) = space.receive().await;
            let data = data(&result);
            assert!(data.iter().all(|byte| *byte == 7));
            assert!(expected.remove(&(xid, data.len())));
        }
        assert!(expected.is_empty());
        space.server.shutdown().await;
    }
}

//! Reading files whose chunks are elsewhere: side by side, in order, and not after the server has
//! stopped.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use async_trait::async_trait;
use space_core::{
    limits::{
        COLD_READ_JUKEBOX_SECONDS, COLD_READ_TIMEOUT_SECONDS, HYDRATION_FILE_INFLIGHT_MAX,
        PREFETCH_MAX_FILES,
    },
    merkle::hash_manifest,
    model::{Blake3Digest, ChunkRef, InodePayload},
    Result,
};
use space_nfs::{
    proto::{nfs_proc, NfsStat3, NFS_PROGRAM},
    xdr::XdrWriter,
    ChunkHydrator, ColdReadPolicy, FetchIntent, NfsServer, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use support::{endpoints, private_dir, space, space_with_policy, RpcClient};
use tokio::{
    sync::{watch, Notify},
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(20);

/// Source that answers no request before `needed` of them are under way.
struct Together {
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
    needed: usize,
    running: watch::Sender<usize>,
    /// Whether that many were. A request that wakes up late has to be answered too.
    reached: AtomicBool,
    running_max: AtomicUsize,
    asked: Mutex<Vec<Blake3Digest>>,
    ended: Notify,
}

struct Running<'a>(&'a Together);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.send_modify(|now| *now -= 1);
        self.0.ended.notify_one();
    }
}

impl Together {
    fn new(chunks: &[Vec<u8>], needed: usize) -> Arc<Self> {
        let chunks = chunks.iter();
        Arc::new(Self {
            chunks: chunks.map(|c| (Blake3Digest::hash(c), c.clone())).collect(),
            needed,
            running: watch::channel(0).0,
            reached: AtomicBool::new(false),
            running_max: AtomicUsize::new(0),
            asked: Mutex::default(),
            ended: Notify::new(),
        })
    }

    fn asked(&self) -> Vec<Blake3Digest> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChunkHydrator for Together {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.asked.lock().unwrap().push(*digest);
        let mut running = self.running.subscribe();
        self.running.send_modify(|now| {
            *now += 1;
            self.running_max.fetch_max(*now, Ordering::SeqCst);
            self.reached.fetch_or(*now >= self.needed, Ordering::SeqCst);
        });
        let _running = Running(self);
        let is_reached = |_: &usize| self.reached.load(Ordering::SeqCst);
        drop(running.wait_for(is_reached).await.unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok(self.chunks.get(digest).cloned())
    }
}

/// Distinct chunks of different sizes.
fn chunks(count: usize) -> Vec<Vec<u8>> {
    let chunk = |n: usize| format!("{n:05} ").repeat(100 + n % 7).into_bytes();
    (0..count).map(chunk).collect()
}

/// Seed `artifacts/<name>` with the content `chunks`, none of which is here.
fn seed_chunked(vfs: &SpaceVfs, name: &str, chunks: &[Vec<u8>]) -> u64 {
    let mut offset = 0;
    let mut manifest = Vec::new();
    for chunk in chunks {
        let size = u32::try_from(chunk.len()).unwrap();
        manifest.push(ChunkRef {
            offset,
            len: size,
            blake3: Blake3Digest::hash(chunk),
        });
        offset += u64::from(size);
    }
    let payload = InodePayload::Chunked {
        manifest_blake3: hash_manifest(&manifest).unwrap(),
    };
    let path = format!("artifacts/{name}");
    vfs.seed_remote_file(&path, 0o444, offset, payload, Some(manifest), true)
        .unwrap()
}

/// Seed `artifacts/<name>` with one chunk, which is not here.
fn seed_single(vfs: &SpaceVfs, name: &str, chunk: &[u8]) -> u64 {
    let blake3 = Blake3Digest::hash(chunk);
    let payload = InodePayload::SingleChunk { blake3 };
    let (path, size) = (format!("artifacts/{name}"), chunk.len() as u64);
    vfs.seed_remote_file(&path, 0o444, size, payload, None, true)
        .unwrap()
}

fn open(dir: &Path, source: &Arc<Together>) -> Arc<SpaceVfs> {
    space(dir, "docs", Arc::clone(source) as Arc<dyn ChunkHydrator>)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chunks_of_one_read_are_fetched_side_by_side_and_returned_in_order() {
    for count in [
        2,
        HYDRATION_FILE_INFLIGHT_MAX - 1,
        HYDRATION_FILE_INFLIGHT_MAX,
    ] {
        let dir = private_dir();
        let chunks = chunks(count);
        // One at a time, this read would never end.
        let source = Together::new(&chunks, count);
        let vfs = open(dir.path(), &source);
        let ino = seed_chunked(&vfs, "large.bin", &chunks);
        let content = chunks.concat();
        let read = vfs.read(ino, 0, u32::try_from(content.len()).unwrap());
        let read = timeout(PATIENCE, read).await.unwrap().unwrap();
        assert!(read.eof && read.data == content);
        assert_eq!(source.asked().len(), count);
        // Now they are all here.
        let part = vfs.read(ino, 500, 600).await.unwrap();
        assert_eq!(part.data, content[500..1_100]);
        assert_eq!(source.asked().len(), count);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_waits_for_16_chunks_at_most_and_leaves_places_for_other_files() {
    for count in [
        HYDRATION_FILE_INFLIGHT_MAX + 1,
        3 * HYDRATION_FILE_INFLIGHT_MAX + 1,
    ] {
        let dir = private_dir();
        let chunks = chunks(count);
        let source = Together::new(&chunks, 1);
        let vfs = open(dir.path(), &source);
        let ino = seed_chunked(&vfs, "large.bin", &chunks);
        let content = chunks.concat();
        let read = vfs.read(ino, 0, u32::try_from(content.len()).unwrap());
        let read = timeout(PATIENCE, read).await.unwrap().unwrap();
        assert!(read.data == content);
        let most = source.running_max.load(Ordering::SeqCst);
        assert!(most <= HYDRATION_FILE_INFLIGHT_MAX, "{most}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn siblings_are_prefetched_once_also_if_reads_are_told_to_come_back() {
    prefetches_siblings_once(ColdReadPolicy {
        jukebox_window: Duration::from_secs(COLD_READ_JUKEBOX_SECONDS),
        timeout_window: Duration::from_secs(COLD_READ_TIMEOUT_SECONDS),
    })
    .await;
}

/// As on macOS, where no read is put off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn siblings_are_prefetched_once_also_if_reads_are_held() {
    prefetches_siblings_once(ColdReadPolicy {
        jukebox_window: Duration::ZERO,
        timeout_window: Duration::from_secs(2),
    })
    .await;
}

async fn prefetches_siblings_once(policy: ColdReadPolicy) {
    let dir = private_dir();
    let chunks = chunks(5);
    let here: Vec<_> = [0, 1, 2, 4].map(|number| chunks[number].clone()).into();
    let source = Together::new(&here, 1);
    let hydrator = Arc::clone(&source) as Arc<dyn ChunkHydrator>;
    let vfs = space_with_policy(dir.path(), "docs", hydrator, policy);
    let first = seed_single(&vfs, "first.bin", &chunks[0]);
    seed_single(&vfs, "second.bin", &chunks[1]);

    // The client gives up on the read, whose chunk arrives all the same.
    tokio::select! {
        biased;
        read = vfs.read(first, 0, 9) => panic!("{}", read.is_ok()),
        () = std::future::ready(()) => {}
    }
    let cached = |chunk: &[u8]| {
        let cached = vfs.store().get_cached_chunk(&Blake3Digest::hash(chunk));
        cached.unwrap().is_some()
    };
    let arrives = |number: usize| {
        let chunk = &chunks[number];
        async move {
            while !cached(chunk) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    timeout(PATIENCE, arrives(0)).await.unwrap();
    timeout(PATIENCE, arrives(1)).await.unwrap();
    vfs.read(first, 0, 9).await.unwrap();
    assert_eq!(source.asked().len(), 2);

    // Another cold file in the same directory changes nothing.
    let third = seed_single(&vfs, "third.bin", &chunks[2]);
    let asked = source.asked().len();
    vfs.read(third, 0, 9).await.unwrap();
    vfs.read(third, 0, 9).await.unwrap();
    assert_eq!(source.asked().len(), asked + 1);

    // This chunk is nowhere. The next cold read begins with the directory again.
    let nowhere = seed_single(&vfs, "nowhere.bin", &chunks[3]);
    let refused = vfs.read(nowhere, 0, 9).await.unwrap_err().0;
    if policy.jukebox_window.is_zero() {
        assert_eq!(refused, NfsStat3::Io);
        seed_single(&vfs, "fourth.bin", &chunks[4]);
        vfs.read(nowhere, 0, 9).await.unwrap_err();
        timeout(PATIENCE, arrives(4)).await.unwrap();
    } else {
        assert_eq!(refused, NfsStat3::Jukebox);
    }
}

/// Whoever reads the files one by one waits for the first one only, which brings the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_files_of_a_directory_arrive_before_they_are_read() {
    let dir = private_dir();
    let chunks = chunks(4 * PREFETCH_MAX_FILES);
    let source = Together::new(&chunks, 1);
    let vfs = open(dir.path(), &source);
    let seed =
        |(number, chunk): (usize, &Vec<u8>)| seed_single(&vfs, &format!("{number:04}"), chunk);
    let files: Vec<u64> = chunks.iter().enumerate().map(seed).collect();
    for (number, ino) in files.iter().enumerate() {
        assert_eq!(is_cached(&vfs, &chunks[number]), number > 0, "{number}");
        let count = u32::try_from(chunks[number].len()).unwrap();
        assert_eq!(vfs.read(*ino, 0, count).await.unwrap().data, chunks[number]);
        settled(&vfs).await;
    }
    // Each was fetched once.
    assert_eq!(source.asked().len(), files.len());
}

fn is_cached(vfs: &SpaceVfs, chunk: &[u8]) -> bool {
    let cached = vfs.store().get_cached_chunk(&Blake3Digest::hash(chunk));
    cached.unwrap().is_some()
}

/// Wait until no chunk is being fetched any more.
async fn settled(vfs: &SpaceVfs) {
    let settled = async {
        while !vfs.flights().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(PATIENCE, settled).await.unwrap();
}

/// Read the chunk `number` of a file whose chunks all have `size` bytes.
async fn read_chunk(vfs: &SpaceVfs, ino: u64, number: usize, size: usize) {
    let count = u32::try_from(size).unwrap();
    let read = vfs.read(ino, (number * size) as u64, count);
    let read = timeout(PATIENCE, read).await.unwrap().unwrap();
    assert_eq!(read.data.len(), size);
}

/// Chunks of 16 KiB whose content depends on `seed`.
fn even_chunks(seed: u8, count: usize) -> Vec<Vec<u8>> {
    let chunk = |n: usize| {
        [
            vec![seed; 16_380],
            u32::try_from(n).unwrap().to_be_bytes().into(),
        ]
    };
    (0..count).map(|n| chunk(n).concat()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sequential_read_brings_the_chunks_that_follow_and_a_random_one_does_not() {
    let dir = private_dir();
    let chunks = even_chunks(1, 60);
    let source = Together::new(&chunks, 1);
    let vfs = open(dir.path(), &source);
    let ino = seed_chunked(&vfs, "large.bin", &chunks);
    let asked = |source: &Together| {
        let mut numbers: Vec<usize> = source
            .asked()
            .iter()
            .map(|digest| {
                let mut all = chunks.iter();
                all.position(|c| Blake3Digest::hash(c) == *digest).unwrap()
            })
            .collect();
        numbers.sort_unstable();
        numbers
    };
    let size = chunks[0].len();
    for number in [50, 20, 0] {
        read_chunk(&vfs, ino, number, size).await;
    }
    settled(&vfs).await;
    assert_eq!(asked(&source), [0, 20, 50]);
    read_chunk(&vfs, ino, 1, size).await;
    settled(&vfs).await;
    assert_eq!(asked(&source), [0, 1, 2, 3, 4, 5, 20, 50]);
    // The rest of the file comes without a read that has to wait for the source, and what is here
    // is not fetched again.
    for number in 2..60 {
        read_chunk(&vfs, ino, number, size).await;
        settled(&vfs).await;
    }
    assert_eq!(asked(&source), (0..60).collect::<Vec<_>>());
    // Whoever writes needs the whole file anyway.
    let copied = seed_chunked(&vfs, "copy.bin", &chunks);
    let before = source.asked().len();
    vfs.store_content(copied).await.unwrap();
    assert_eq!(source.asked().len(), before);
}

/// The cache of these tests has room for 1 MiB.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_ahead_does_not_evict_chunks_that_were_read_recently() {
    let dir = private_dir();
    let [old, recent, long] = [(1, 40), (2, 8), (3, 40)].map(|(seed, n)| even_chunks(seed, n));
    let source = Together::new(&[old.clone(), recent.clone(), long.clone()].concat(), 1);
    let vfs = open(dir.path(), &source);
    let size = old[0].len();
    for (name, chunks) in [("old", &old), ("recent", &recent)] {
        let ino = seed_chunked(&vfs, name, chunks);
        for number in 0..chunks.len() {
            read_chunk(&vfs, ino, number, size).await;
        }
    }
    let ino = seed_chunked(&vfs, "long", &long);
    // The window has its full size after five reads.
    for number in 0..6 {
        read_chunk(&vfs, ino, number, size).await;
    }
    settled(&vfs).await;
    // The cache makes room beside the reads. To look at a chunk is to use it, so wait first.
    let is_done = || {
        let stats = vfs.store().cache_stats();
        stats.evicted_chunks > 0 && stats.used_bytes <= stats.limit_bytes
    };
    let made_room = async {
        while !is_done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(PATIENCE, made_room).await.unwrap();
    assert!(long[..6 + 32].iter().all(|chunk| is_cached(&vfs, chunk)));
    assert!(recent.iter().all(|chunk| is_cached(&vfs, chunk)));
}

/// How a server ends.
#[derive(Debug, Clone, Copy)]
enum End {
    Shutdown,
    Revoke,
    Drop,
}

#[tokio::test]
async fn a_stopped_server_ends_the_fetches_of_its_cold_reads() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        for end in [End::Shutdown, End::Revoke, End::Drop] {
            let state = dir.path().join(format!("state-{index}-{end:?}"));
            let chunks = chunks(1);
            // It never answers.
            let source = Together::new(&chunks, usize::MAX);
            let vfs = open(&state, &source);
            seed_single(&vfs, "cold.bin", &chunks[0]);
            let server = NfsServer::bind(endpoint.clone(), Arc::clone(&vfs))
                .await
                .unwrap();
            let mut cli = RpcClient::connect(server.address()).await;
            let root = cli.mount("docs", &server).await;
            let artifacts = cli.lookup(&root, "artifacts").await.1.unwrap();
            let cold = cli.lookup(&artifacts, "cold.bin").await.1.unwrap();
            let mut args = XdrWriter::new();
            args.write_opaque(&cold);
            args.write_u64(0);
            args.write_u32(9);
            let read = tokio::spawn(async move {
                let args = args.into_bytes();
                // Either an answer, or the end of the connection.
                let _ = cli.exchange(NFS_PROGRAM, nfs_proc::READ, &args).await;
            });
            let mut running = source.running.subscribe();
            timeout(PATIENCE, running.wait_for(|now| *now == 1))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(vfs.flights().len(), 1);
            match end {
                End::Shutdown => timeout(PATIENCE, server.shutdown()).await.unwrap(),
                End::Revoke => {
                    timeout(PATIENCE, server.revoke()).await.unwrap();
                    assert!(vfs.flights().is_empty());
                    server.shutdown().await;
                }
                End::Drop => drop(server),
            }
            assert!(vfs.flights().is_empty());
            timeout(PATIENCE, running.wait_for(|now| *now == 0))
                .await
                .unwrap()
                .unwrap();
            timeout(PATIENCE, read).await.unwrap().unwrap();
        }
    }
}

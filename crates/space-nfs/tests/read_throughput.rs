//! Throughput of cold and warm reads through the `NFSv3` endpoint, with a chunk source of a given
//! round trip and bandwidth. It is a measurement and not a check of speed, so it runs on demand:
//!
//! ```text
//! cargo test --release -p space-nfs --test read_throughput -- --ignored --nocapture
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `READ_BENCH_MIB` | `32` | Size of the file |
//! | `READ_BENCH_RTT_MS` | `0,10,50` | Round trips of the chunk source |
//! | `READ_BENCH_MBIT` | `1000` | Bandwidth of the chunk source |
//! | `READ_BENCH_OUTSTANDING` | `1,8` | `READ3` calls the client keeps outstanding |
//! | `READ_BENCH_RUNS` | `3` | Runs of each case, of which the median is printed |
//!
//! The store is in `TMPDIR`. Its commits wait for the disk, so set `TMPDIR` to a directory on the
//! kind of disk that a Space uses, and compare only numbers from the same machine.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_precision_loss)]
// The measurements are the result of this program.
#![allow(clippy::print_stdout)]

mod support;

use async_trait::async_trait;
use space_core::{
    crypto::random_bytes,
    merkle::build_file_entry,
    model::{Blake3Digest, SpaceName},
    Result,
};
use space_nfs::{
    proto::{nfs_proc, NFS_PROGRAM},
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, NfsServer, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use support::{accepted, endpoints, parse_read_reply, private_dir, read_args, RpcClient};

/// Bytes in one `READ3`, the size that `FSINFO` prefers.
const READ_BYTES: usize = 65_536;
const MIB: usize = 1024 * 1024;

/// Chunk source at the other end of a link. A chunk arrives one round trip after it is asked for,
/// and chunks share the bandwidth of the link.
struct ShapedHydrator {
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
    round_trip: Duration,
    bits_per_second: u64,
    /// When the link has carried everything that was asked for.
    link_free: Mutex<Instant>,
    fetches: AtomicU64,
}

#[async_trait]
impl ChunkHydrator for ShapedHydrator {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let Some(chunk) = self.chunks.get(digest) else {
            return Ok(None);
        };
        let nanos = chunk.len() as u64 * 8 * 1_000_000_000 / self.bits_per_second;
        let arrival = {
            let mut link_free = self.link_free.lock().unwrap();
            let first_byte = (Instant::now() + self.round_trip).max(*link_free);
            *link_free = first_byte + Duration::from_nanos(nanos);
            *link_free
        };
        tokio::time::sleep_until(arrival.into()).await;
        Ok(Some(chunk.clone()))
    }
}

/// The file that is read, and the link it comes over.
struct Setup {
    bytes: Vec<u8>,
    round_trip: Duration,
    bits_per_second: u64,
    outstanding: usize,
}

/// What reading the whole file once took.
struct Pass {
    mib_per_second: f64,
    /// Time from each call to its reply, in ascending order.
    latencies: Vec<Duration>,
    fetches: u64,
}

fn numbers(name: &str, default: &str) -> Vec<u64> {
    let text = std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let parsed: Vec<u64> = text.split(',').map(|n| n.trim().parse().unwrap()).collect();
    assert!(parsed.iter().all(|number| *number < 1_000_000));
    parsed
}

/// Offsets of all reads of the file, in the order of the file.
fn in_order(file_bytes: usize) -> Vec<usize> {
    (0..file_bytes).step_by(READ_BYTES).collect()
}

/// The same offsets in an order that looks random and is the same in every run.
fn shuffled(file_bytes: usize) -> Vec<usize> {
    let mut offsets = in_order(file_bytes);
    offsets.sort_by_key(|offset| *blake3::hash(&offset.to_be_bytes()).as_bytes());
    offsets
}

/// Serve the file from a new store whose cache holds `cache_bytes`, and read it once in the
/// order of each list of offsets.
async fn passes(setup: &Setup, cache_bytes: usize, orders: &[Vec<usize>]) -> Vec<Pass> {
    let dir = private_dir();
    let built = build_file_entry("data.bin", 0o444, 1, &setup.bytes).unwrap();
    let hydrator = Arc::new(ShapedHydrator {
        chunks: built.chunks.into_iter().collect(),
        round_trip: setup.round_trip,
        bits_per_second: setup.bits_per_second,
        link_free: Mutex::new(Instant::now()),
        fetches: AtomicU64::new(0),
    });
    let state = dir.path().join("state");
    let key = random_bytes().unwrap();
    let store = EncryptedLocalStore::open(&state, key, cache_bytes as u64).unwrap();
    let source = Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>;
    let name = SpaceName::new("bench").unwrap();
    let policy = ColdReadPolicy::default();
    let vfs = Arc::new(SpaceVfs::new(name, Arc::new(store), source, policy).unwrap());
    let refs = built.manifest.map(|(_, refs)| refs);
    let size = setup.bytes.len() as u64;
    let path = "artifacts/data.bin";
    vfs.seed_remote_file(path, 0o444, size, built.entry.payload, refs, true)
        .unwrap();

    // TCP where the system mounts over it, as the kernel client does.
    let endpoint = endpoints(dir.path()).pop().unwrap();
    let server = NfsServer::bind(endpoint, vfs).await.unwrap();
    let mut client = RpcClient::connect(server.address()).await;
    let root = client.mount("bench", &server).await;
    let (_, artifacts) = client.lookup(&root, "artifacts").await;
    let (_, file) = client.lookup(&artifacts.unwrap(), "data.bin").await;
    let file = file.unwrap();
    let mut done = Vec::new();
    for offsets in orders {
        let before = hydrator.fetches.load(Ordering::SeqCst);
        let mut pass = read_all(&mut client, &file, setup, offsets).await;
        pass.fetches = hydrator.fetches.load(Ordering::SeqCst) - before;
        done.push(pass);
    }
    server.shutdown().await;
    done
}

/// Read at every offset with `outstanding` calls in flight, and check what arrives.
async fn read_all(client: &mut RpcClient, file: &[u8], setup: &Setup, offsets: &[usize]) -> Pass {
    let count = u32::try_from(READ_BYTES).unwrap();
    let mut in_flight: BTreeMap<u32, (usize, Instant)> = BTreeMap::new();
    let mut latencies = Vec::with_capacity(offsets.len());
    let mut waiting = offsets.iter();
    let started = Instant::now();
    while latencies.len() < offsets.len() {
        while in_flight.len() < setup.outstanding {
            let Some(&offset) = waiting.next() else { break };
            let args = read_args(file, offset as u64, count);
            let sent = client.send(NFS_PROGRAM, nfs_proc::READ, &args).await;
            in_flight.insert(sent.unwrap(), (offset, Instant::now()));
        }
        let (xid, reply) = client.receive().await.unwrap();
        let (offset, sent) = in_flight.remove(&xid).unwrap();
        latencies.push(sent.elapsed());
        let (stat, data) = parse_read_reply(&accepted(&reply));
        assert_eq!(stat, 0);
        let end = (offset + READ_BYTES).min(setup.bytes.len());
        assert!(data == setup.bytes[offset..end], "wrong data at {offset}");
    }
    let seconds = started.elapsed().as_secs_f64();
    latencies.sort_unstable();
    Pass {
        mib_per_second: setup.bytes.len() as f64 / MIB as f64 / seconds,
        latencies,
        fetches: 0,
    }
}

/// Print the median run of one case, with the slowest and the fastest beside it.
fn report(case: &str, setup: &Setup, mut runs: Vec<Pass>) {
    runs.sort_by(|a, b| a.mib_per_second.total_cmp(&b.mib_per_second));
    let median = &runs[runs.len() / 2];
    let millis = |percent: usize| {
        let at = (median.latencies.len() * percent / 100).min(median.latencies.len() - 1);
        median.latencies[at].as_secs_f64() * 1_000.0
    };
    println!(
        "| {case} | {} | {} | {:.1} | {:.1}-{:.1} | {:.2} | {:.2} | {} |",
        setup.round_trip.as_millis(),
        setup.outstanding,
        median.mib_per_second,
        runs[0].mib_per_second,
        runs[runs.len() - 1].mib_per_second,
        millis(50),
        millis(99),
        median.fetches,
    );
}

/// Measure every case for one link and one client.
async fn measure(setup: &Setup, runs: u64) {
    let size = setup.bytes.len();
    let (mut sequential, mut warm) = (Vec::new(), Vec::new());
    let (mut random, mut full_cache) = (Vec::new(), Vec::new());
    for _ in 0..runs {
        let twice = [in_order(size), in_order(size)];
        let mut both = passes(setup, 2 * size, &twice).await;
        warm.push(both.pop().unwrap());
        sequential.push(both.pop().unwrap());
        random.append(&mut passes(setup, 2 * size, &[shuffled(size)]).await);
        // The cache fills after a quarter of the file, and then evicts.
        full_cache.append(&mut passes(setup, size / 4, &[in_order(size)]).await);
    }
    assert!(warm.iter().all(|pass| pass.fetches == 0));
    report("cold sequential", setup, sequential);
    report("cold random", setup, random);
    report("cold sequential, full cache", setup, full_cache);
    report("warm sequential", setup, warm);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement that takes minutes; run it with --release and --nocapture"]
async fn read_throughput() {
    let mib = numbers("READ_BENCH_MIB", "32")[0];
    let runs = numbers("READ_BENCH_RUNS", "3")[0];
    let megabits = numbers("READ_BENCH_MBIT", "1000")[0];
    assert!(mib > 0 && runs > 0 && megabits > 0);
    let mut bytes = vec![0; usize::try_from(mib).unwrap() * MIB];
    blake3::Hasher::new_derive_key("read-throughput")
        .finalize_xof()
        .fill(&mut bytes);
    println!("{mib} MiB file, {megabits} Mbit/s, median of {runs} runs");
    println!("| Case | RTT ms | Outstanding | MiB/s | Range | p50 ms | p99 ms | Fetches |");
    println!("|---|---|---|---|---|---|---|---|");
    for round_trip in numbers("READ_BENCH_RTT_MS", "0,10,50") {
        for outstanding in numbers("READ_BENCH_OUTSTANDING", "1,8") {
            let setup = Setup {
                bytes: bytes.clone(),
                round_trip: Duration::from_millis(round_trip),
                bits_per_second: megabits * 1_000_000,
                outstanding: usize::try_from(outstanding).unwrap(),
            };
            measure(&setup, runs).await;
        }
    }
}

//! Time from a `WRITE3`, `COMMIT3` or `REMOVE3` to its reply, by the stability that is asked for,
//! and that of a bare sync of the same disk to compare them with. It is a measurement and not a
//! check of speed, so it runs on demand:
//!
//! ```text
//! cargo test --release -p space-nfs --test sync_latency -- --ignored --nocapture
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `SYNC_BENCH_SAMPLES` | `2000` | Calls that are timed in each case |
//! | `SYNC_BENCH_CLIENTS` | `1,8` | Connections that each make one call at a time |
//!
//! The store is in `TMPDIR`, and nearly all the time is that of the disk. So set `TMPDIR` to a
//! directory on the kind of disk that a Space uses, and compare only numbers from the same
//! machine.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_precision_loss)]
// The measurements are the result of this program.
#![allow(clippy::print_stdout)]

mod support;

use space_nfs::{
    proto::{nfs_proc, FILE_SYNC, NFS_PROGRAM, UNSTABLE},
    xdr::{XdrReader, XdrWriter},
    NfsServer, OfflineChunkHydrator, SpaceVfs,
};
use std::{
    io::{Seek, SeekFrom, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use support::{endpoints, private_dir, space, RpcClient};

/// Bytes in one `WRITE3` of a large file, the size that `FSINFO` prefers.
const BLOCK_BYTES: usize = 65_536;
/// Blocks after which a client writes to the start of its file again.
const FILE_BLOCKS: usize = 64;

/// What a client does again and again.
#[derive(Debug, Clone, Copy)]
enum Case {
    /// Write a block, which need not be stable.
    Unstable,
    /// Write 4 KiB that have to be stable.
    SmallSynced,
    /// Write a block that has to be stable.
    Synced,
    /// Commit after so many blocks, which are not timed.
    Commit(usize),
    /// Remove a file of its own from a directory that all clients share.
    Remove,
}

fn numbers(name: &str, default: &str) -> Vec<usize> {
    let text = std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let parsed = text.split(',').map(|n| n.trim().parse().unwrap());
    parsed.collect()
}

/// Make a call that succeeds, and return how long it took.
async fn timed(client: &mut RpcClient, proc_num: u32, args: &[u8]) -> Duration {
    let started = Instant::now();
    let reply = client.call(NFS_PROGRAM, proc_num, args).await;
    let took = started.elapsed();
    assert_eq!(XdrReader::new(&reply).read_u32().unwrap(), 0);
    took
}

fn write_args(file: &[u8], block: usize, bytes: usize, stable: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(file);
    w.write_u64((block % FILE_BLOCKS * BLOCK_BYTES) as u64);
    w.write_u32(u32::try_from(bytes).unwrap());
    w.write_u32(stable);
    w.write_opaque(&vec![block.to_le_bytes()[0]; bytes]);
    w.into_bytes()
}

fn commit_args(file: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(file);
    w.write_u64(0);
    w.write_u32(0);
    w.into_bytes()
}

async fn use_file(
    mut client: RpcClient,
    file: Vec<u8>,
    case: Case,
    samples: usize,
) -> Vec<Duration> {
    let mut latencies = Vec::with_capacity(samples);
    let mut block = 0;
    while latencies.len() < samples {
        block += 1;
        let (bytes, stable, unstable_blocks) = match case {
            Case::Unstable => (BLOCK_BYTES, UNSTABLE, 0),
            Case::SmallSynced => (4_096, FILE_SYNC, 0),
            Case::Synced => (BLOCK_BYTES, FILE_SYNC, 0),
            Case::Commit(blocks) => (BLOCK_BYTES, UNSTABLE, blocks),
            Case::Remove => unreachable!("removes files and does not write them"),
        };
        let args = write_args(&file, block, bytes, stable);
        let took = timed(&mut client, nfs_proc::WRITE, &args).await;
        if unstable_blocks == 0 {
            latencies.push(took);
        } else if block % unstable_blocks == 0 {
            let args = commit_args(&file);
            latencies.push(timed(&mut client, nfs_proc::COMMIT, &args).await);
        }
    }
    latencies
}

/// Remove what [`make_files`] has made for this client.
async fn remove_files(
    mut client: RpcClient,
    dir: Vec<u8>,
    number: usize,
    samples: usize,
) -> Vec<Duration> {
    let mut latencies = Vec::with_capacity(samples);
    for index in 0..samples {
        let mut args = XdrWriter::new();
        args.write_opaque(&dir);
        args.write_string(&format!("{number}-{index}"));
        latencies.push(timed(&mut client, nfs_proc::REMOVE, &args.into_bytes()).await);
    }
    latencies
}

/// Make a directory with `samples` small files for each client.
async fn make_files(
    client: &mut RpcClient,
    shared: &[u8],
    clients: usize,
    samples: usize,
) -> Vec<u8> {
    let dir = client.mkdir(shared, "many").await.1.unwrap();
    for number in 0..clients {
        for index in 0..samples {
            let made = client
                .create_unchecked(&dir, &format!("{number}-{index}"))
                .await;
            let args = write_args(&made.1.unwrap(), 0, 4, UNSTABLE);
            timed(client, nfs_proc::WRITE, &args).await;
        }
    }
    dir
}

/// Time that the disk takes for a program that writes 4 KiB and syncs them.
fn measure_disk(samples: usize) {
    let dir = private_dir();
    let mut file = std::fs::File::create(dir.path().join("bare")).unwrap();
    file.write_all(&vec![1; 1 << 20]).unwrap();
    file.sync_all().unwrap();
    let mut latencies: Vec<Duration> = (0..samples)
        .map(|index| {
            let started = Instant::now();
            file.seek(SeekFrom::Start(4_096 * (index % 256) as u64))
                .unwrap();
            file.write_all(&[2; 4_096]).unwrap();
            file.sync_data().unwrap();
            started.elapsed()
        })
        .collect();
    latencies.sort_unstable();
    let at = |permille: usize| latencies[(samples * permille / 1_000).min(samples - 1)];
    println!(
        "a bare sync: {:?} at the median, {:?} at p99",
        at(500),
        at(990)
    );
}

async fn measure(case: Case, clients: usize, samples: usize) {
    let dir = private_dir();
    let state = dir.path().join("store");
    let vfs: Arc<SpaceVfs> = space(&state, "bench", Arc::new(OfflineChunkHydrator));
    // TCP where the system mounts over it, as the kernel client does.
    let endpoint = endpoints(dir.path()).pop().unwrap();
    let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
    let mut first = RpcClient::connect(server.address()).await;
    let root = first.mount("bench", &server).await;
    let shared = first.lookup(&root, "shared").await.1.unwrap();
    let each = samples.div_ceil(clients);
    let many = match case {
        Case::Remove => Some(make_files(&mut first, &shared, clients, each).await),
        _ => None,
    };
    let mut files = Vec::new();
    for number in 0..clients {
        let made = first.create_unchecked(&shared, &number.to_string()).await;
        files.push(made.1.unwrap());
    }

    let before = vfs.store().sync_stats();
    let started = Instant::now();
    let mut running = tokio::task::JoinSet::new();
    for (number, file) in files.into_iter().enumerate() {
        let client = RpcClient::connect(server.address()).await;
        match many.clone() {
            Some(dir) => running.spawn(remove_files(client, dir, number, each)),
            None => running.spawn(use_file(client, file, case, each)),
        };
    }
    let mut latencies: Vec<Duration> = running.join_all().await.concat();
    let seconds = started.elapsed().as_secs_f64();
    let after = vfs.store().sync_stats();
    latencies.sort_unstable();
    let millis = |permille: usize| {
        let at = (latencies.len() * permille / 1_000).min(latencies.len() - 1);
        latencies[at].as_secs_f64() * 1_000.0
    };
    println!(
        "| {case:?} | {clients} | {} | {:.2} | {:.2} | {:.2} | {} | {} | {} | {seconds:.1} |",
        latencies.len(),
        millis(500),
        millis(990),
        millis(1_000),
        after.changes - before.changes,
        after.rounds - before.rounds,
        after.extents - before.extents,
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, which depends on the disk"]
async fn latency_of_writes_and_commits() {
    let samples = numbers("SYNC_BENCH_SAMPLES", "2000")[0];
    measure_disk(samples);
    println!(
        "| Case | Clients | Samples | p50 ms | p99 ms | Slowest ms | Changes | Rounds | Extents | s |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for clients in numbers("SYNC_BENCH_CLIENTS", "1,8") {
        for case in [
            Case::Unstable,
            Case::SmallSynced,
            Case::Synced,
            Case::Commit(1),
            Case::Commit(16),
            Case::Remove,
        ] {
            measure(case, clients, samples).await;
        }
    }
}

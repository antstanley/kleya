//! Time from a `WRITE3` or `COMMIT3` to its reply, by the stability that is asked for. It is a
//! measurement and not a check of speed, so it runs on demand:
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
    let mut files = Vec::new();
    for number in 0..clients {
        let made = first.create_unchecked(&shared, &number.to_string()).await;
        files.push(made.1.unwrap());
    }

    let before = vfs.store().sync_stats();
    let started = Instant::now();
    let mut running = tokio::task::JoinSet::new();
    for file in files {
        let client = RpcClient::connect(server.address()).await;
        running.spawn(use_file(client, file, case, samples.div_ceil(clients)));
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
        ] {
            measure(case, clients, samples).await;
        }
    }
}

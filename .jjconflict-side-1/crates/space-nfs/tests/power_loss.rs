//! Power failures of the disk below the local store, on Linux and with a real file system.
//!
//! The store is on a file system above `dm-log-writes`, which records each block that is written
//! and each flush of the disk. Clients change files through the server meanwhile, and note what
//! they were told is stable. Afterwards the disk is built again as a power failure at a random
//! moment leaves it: with every write before the last flush, and a random part of the later ones.
//! The file system is mounted, the store is opened, and each client must find its directory as
//! one of its changes has left it, which is no older than the last one that was stable.
//!
//! It needs `sudo` without a password, `dmsetup`, `losetup`, the kernel module `dm-log-writes`
//! and several GiB in `TMPDIR`, and takes minutes, so it runs on demand:
//!
//! ```text
//! cargo test --release -p space-nfs --test power_loss -- --ignored --nocapture
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `POWER_LOSS_FILE_SYSTEMS` | `ext4,xfs` | File systems below the store |
//! | `POWER_LOSS_RUNS` | `5` | Recordings of each file system |
//! | `POWER_LOSS_FAILURES` | `100` | Failures of each recording |
//! | `POWER_LOSS_SECONDS` | `4` | Least length of a recording |
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// The counts are the result of this program.
#![allow(clippy::print_stdout)]

#[path = "power_loss/disk.rs"]
mod disk;
#[path = "power_loss/log.rs"]
mod log;
mod support;
#[path = "power_loss/workload.rs"]
mod workload;

use disk::{sudo, Image, LoggedDisk};
use log::{Dice, WriteLog};
use std::{path::Path, time::Duration};
use support::private_dir;
use workload::{Told, Workload};

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |text| text.parse().unwrap())
}

/// Changes that clients are told are stable during a recording, at least.
const STABLE_CHANGES_MIN: usize = 200;

/// What became of the failures of one recording.
#[derive(Default)]
struct Outcome {
    failures: u64,
    /// Failures that took writes which the disk had not been told to keep.
    lossy: u64,
    /// Changes that a client was told are stable, over all failures.
    stable: u64,
}

async fn record_and_fail(kind: &str, seed: u64, dir: &Path, sum: &mut Outcome) {
    let disk = LoggedDisk::new(dir, kind, seed);
    let store = disk.mountpoint().join("store");
    let workload = Workload::start(&store, seed).await;
    let mut told: Vec<Told> = vec![workload.told()];
    disk.mark(0);
    let first = told.len();
    let end = std::time::Instant::now() + Duration::from_secs(number("POWER_LOSS_SECONDS", 4));
    let has_enough = |told: &Told| told.iter().sum::<usize>() >= STABLE_CHANGES_MIN;
    while std::time::Instant::now() < end || !told.last().is_some_and(has_enough) {
        // What is told before a mark is in the log before it, if it is on the disk at all.
        let now = workload.told();
        disk.mark(told.len());
        told.push(now);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let histories = workload.stop().await;
    let recorded = disk.end();

    let mut log = WriteLog::open(&recorded.log);
    let mut dice = Dice::new(seed);
    let (begun, ended) = (log.position_of(0), log.len());
    assert!(first == 1 && ended - begun > told.len(), "{ended} entries");
    let failures = number("POWER_LOSS_FAILURES", 100);
    let mut moments: Vec<usize> = (0..failures)
        .map(|_| begun + 1 + dice.below(ended - begun))
        .collect();
    moments.sort_unstable();
    let base = Image::empty_like(&recorded.data, &dir.join("base.img"));
    let mut flushed = 0;
    for moment in moments {
        let last_flush = log.last_flush_before(moment);
        log.replay(flushed..last_flush, &base, || true);
        flushed = flushed.max(last_flush);
        let failed = base.copy(&dir.join("failed.img"));
        let lost = log.replay(last_flush..moment, &failed, || dice.below(2) == 0);
        let mounted = failed.mount(kind, &dir.join("after"));
        let mark = log.last_mark_before(moment);
        let store = mounted.path().join("store");
        if let Err(why) = histories.check(&store, &told[mark]).await {
            panic!("{kind}, seed {seed}, entry {moment} of {ended}, {lost} lost: {why}");
        }
        sum.failures += 1;
        sum.lossy += u64::from(lost > 0);
        sum.stable += told[mark].iter().map(|step| *step as u64).sum::<u64>();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs device-mapper, much space and minutes"]
async fn no_power_failure_takes_what_a_client_was_told_is_stable() {
    sudo(&["modprobe", "dm-log-writes"]);
    let kinds = std::env::var("POWER_LOSS_FILE_SYSTEMS").unwrap_or("ext4,xfs".into());
    for kind in kinds.split(',') {
        let mut sum = Outcome::default();
        for seed in 0..number("POWER_LOSS_RUNS", 5) {
            let dir = private_dir();
            record_and_fail(kind, seed, dir.path(), &mut sum).await;
        }
        let Outcome {
            failures,
            lossy,
            stable,
        } = sum;
        println!(
            "{kind}: {failures} failures, of which {lossy} took writes of the disk; {stable} \
             stable changes were looked for, and none was lost"
        );
        assert!(lossy > 0, "the failures have tested nothing");
    }
}

//! How close the choice of sources is to the best single source, and what hedging saves.
//!
//! The sources are simulated on a paused clock, so the numbers are the same on every machine:
//! `cargo test --release -p space-daemon --test source_selection -- --ignored --nocapture`
//! prints them. The traces next to this file say which files `git status` and a build of this
//! repository opened: task, time since the last file of the task in µs, directory, size.
#![allow(clippy::unwrap_used, clippy::cast_precision_loss, clippy::print_stdout)]

#[allow(dead_code)] // `daemon_e2e` replays the traces over real sources with the rest of this.
#[path = "source_selection/replay.rs"]
mod replay;
#[path = "source_selection/simulated.rs"]
mod simulated;

use replay::{percentile, replay, Run, Trace};
use simulated::Link;
use space_core::{
    limits::{HEDGE_ALLOWANCE, HEDGE_BUDGET_PERCENT, HYDRATION_EXPLORE_INTERVAL_UNKNOWN},
    model::{ChunkSourceId, IrohEndpointId},
};
use std::time::Duration;

/// Foreground chunks at the start that are not judged, because nothing is measured yet.
const WARM_UP: usize = 64;
const RUNS: u64 = 8;
/// File that is read over slow links.
const SLOW_BYTES: usize = 64 << 20;

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

const fn peer(byte: u8) -> ChunkSourceId {
    ChunkSourceId::Peer(IrohEndpointId::from_bytes([byte; 32]))
}

const S3: ChunkSourceId = ChunkSourceId::S3;
/// A bucket that is reached over a line of 100 Mbit/s.
const REMOTE_S3: Link = Link::new(ms(40), ms(25), 100);
/// A bucket in the region of the host.
const NEAR_S3: Link = Link::new(ms(1), ms(18), 5_000);
const LAN_PEER: Link = Link::new(ms(1), ms(1), 1_000);
const FAR_PEER: Link = Link::new(ms(80), ms(2), 50);
/// A peer behind a relay that lets 5 Mbit/s through.
const RELAYED_PEER: Link = Link::new(ms(120), ms(2), 5);

/// The three places a host can be in, each with a peer and S3.
const PROFILES: [(&str, [(ChunkSourceId, Link); 2]); 3] = [
    ("LAN peer", [(peer(1), LAN_PEER), (S3, REMOTE_S3)]),
    ("near S3", [(peer(1), FAR_PEER), (S3, NEAR_S3)]),
    ("relayed peer", [(peer(1), RELAYED_PEER), (S3, REMOTE_S3)]),
];

fn traces() -> [(&'static str, Trace); 3] {
    let status = Trace::parse(include_str!("source_selection/status.trace"));
    let build = Trace::parse(include_str!("source_selection/build.trace"));
    [
        ("git status", status),
        ("build", build),
        ("sequential", Trace::sequential(64 << 20)),
    ]
}

/// Judged latencies of all runs with these sources, sorted, and the runs.
fn measure(trace: &Trace, links: &[(ChunkSourceId, Link)]) -> (Vec<Duration>, Vec<Run>) {
    let runs: Vec<Run> = std::thread::scope(|scope| {
        let run = |seed| scope.spawn(move || replay(trace, links, seed));
        let runs: Vec<_> = (0..RUNS).map(run).collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    runs.iter().for_each(assert_budget);
    let judged = runs
        .iter()
        .flat_map(|run| run.latencies.iter().skip(WARM_UP));
    let mut judged: Vec<Duration> = judged.copied().collect();
    judged.sort_unstable();
    (judged, runs)
}

/// Hedges have to stay within the budget. Each end of a run can have an allowance of its own,
/// because the window of the budget moves on.
fn assert_budget(run: &Run) {
    let allowed = HEDGE_ALLOWANCE.max(run.foreground * HEDGE_BUDGET_PERCENT / 100);
    let allowed = allowed + run.flights / HYDRATION_EXPLORE_INTERVAL_UNKNOWN;
    let hedges = run.hedges;
    assert!(hedges <= allowed + HEDGE_ALLOWANCE, "{hedges} > {allowed}");
}

fn millis(latency: Duration) -> f64 {
    latency.as_secs_f64() * 1_000.0
}

#[test]
#[ignore = "a measurement; prints a table"]
fn adaptive_selection_compared_with_the_best_single_source() {
    println!("| Profile | Trace | Chunks | p50 | p99 | Alone p50 | p99 | Ratio | Time | Alone |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (profile, links) in &PROFILES {
        for (name, trace) in &traces() {
            compare(profile, name, trace, links);
        }
    }
}

fn compare(profile: &str, name: &str, trace: &Trace, links: &[(ChunkSourceId, Link)]) {
    let (adaptive, runs) = measure(trace, links);
    let alone = links.iter().map(|link| measure(trace, &[*link]));
    let best = alone.min_by_key(|(judged, _)| percentile(judged, 99));
    let (best, best_runs) = best.unwrap();
    let took = |runs: &[Run]| {
        let took: Duration = runs.iter().map(|run| run.took).sum();
        took.as_secs_f64() / RUNS as f64
    };
    let p99 = [&adaptive, &best].map(|judged| millis(percentile(judged, 99)));
    println!(
        "| {profile} | {name} | {} | {:.1} ms | {:.1} ms | {:.1} ms | {:.1} ms | {:.2} \
         | {:.2} s | {:.2} s |",
        adaptive.len(),
        millis(percentile(&adaptive, 50)),
        p99[0],
        millis(percentile(&best, 50)),
        p99[1],
        p99[0] / p99[1],
        took(&runs),
        took(&best_runs),
    );
}

#[test]
fn the_choice_is_nearly_as_good_as_the_best_single_source() {
    let status = Trace::parse(include_str!("source_selection/status.trace"));
    for (profile, links) in &PROFILES {
        let p99 = |links| percentile(&measure(&status, links).0, 99);
        let alone = links.iter().map(|link| p99(std::slice::from_ref(link)));
        let (adaptive, best) = (p99(links), alone.min().unwrap());
        // The measurement aims at 1.1. This leaves room for what differs between runs.
        assert!(
            adaptive * 4 <= best * 5,
            "{profile}: {adaptive:?}, {best:?}"
        );
    }
}

#[test]
fn a_sequential_read_over_1_mbit_per_second_gets_every_chunk_in_time() {
    let trace = Trace::sequential(8 << 20);
    let mut run = replay(&trace, &[(peer(1), Link::slow(ms(200), 1_000))], 1);
    run.latencies.sort_unstable();
    assert_eq!(run.failed, 0);
    let p99 = percentile(&run.latencies, 99);
    assert!(p99 <= Duration::from_secs(10), "{p99:?}");
}

#[test]
#[ignore = "a measurement; prints a table"]
fn a_sequential_read_over_a_slow_link() {
    println!("| Link | Chunks | p50 | p99 | Longest | NFS3ERR_IO | Time | Of the bandwidth |");
    println!("|---|---|---|---|---|---|---|---|");
    let trace = Trace::sequential(SLOW_BYTES);
    for kilobits in [250, 500, 1_000, 2_000, 5_000, 20_000] {
        let run = replay(&trace, &[(peer(1), Link::slow(ms(200), kilobits))], 1);
        let mut latencies = run.latencies;
        latencies.sort_unstable();
        let at = |percent| percentile(&latencies, percent).as_secs_f64();
        let took = run.took.as_secs_f64();
        let ideal = SLOW_BYTES as f64 * 8.0 / (kilobits as f64 * 1_000.0);
        println!(
            "| {kilobits} kbit/s | {} | {:.1} s | {:.1} s | {:.1} s | {} | {took:.0} s | {:.0} % |",
            latencies.len(),
            at(50),
            at(99),
            at(100),
            run.failed,
            100.0 * ideal / took,
        );
    }
}

#[test]
#[ignore = "a measurement; prints a table"]
fn hedging_when_the_best_source_stalls() {
    println!("| Stalled | Chunks | p50 | p95 | p99 | Longest | Hedged |");
    println!("|---|---|---|---|---|---|---|");
    // Four tasks, each of which reads a file that no prefetch brings, then waits for 20 ms.
    let trace = Trace::independent(4, 2_000, ms(20));
    for per_mille in [0, 10, 20, 30, 50, 100] {
        let normal = Link::new(ms(30), ms(20), 10_000);
        let stalling = normal.stalling(per_mille, ms(2_000));
        let (judged, runs) = measure(&trace, &[(peer(1), stalling), (S3, normal)]);
        let hedges: u64 = runs.iter().map(|run| run.hedges).sum();
        let flights: u64 = runs.iter().map(|run| run.foreground).sum();
        let at = |percent| millis(percentile(&judged, percent));
        println!(
            "| {:.0} % | {} | {:.0} ms | {:.0} ms | {:.0} ms | {:.0} ms | {:.1} % |",
            per_mille as f64 / 10.0,
            judged.len(),
            at(50),
            at(95),
            at(99),
            at(100),
            100.0 * hedges as f64 / flights as f64,
        );
    }
}

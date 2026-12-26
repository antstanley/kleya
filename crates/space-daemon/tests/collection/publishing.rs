//! How large the listings of the shared slices get, and how hosts that publish at once get on.
//! Both use the simulated connection and the settings of [`super::costs`].
//!
//! `cost_of_large_listings` takes a repository from `COST_REPOSITORY`. `files.<n>` in it lists the
//! files below `repo/` after `<n>` commits, each as `path size`, for every 1,000 commits:
//!
//! ```text
//! COST_REPOSITORY=<directory> cargo test --release -p space-daemon --test daemon_e2e \
//!     cost_of_large_listings -- --ignored --nocapture
//! COST_HOSTS=5 COST_EVERY=60 COST_MINUTES=600 COST_UP_MBIT=1000 cargo test --release \
//!     -p space-daemon --test daemon_e2e cost_of_publishing_at_once -- --ignored --nocapture
//! ```
#![allow(clippy::print_stdout)] // The measurements are what this prints.

use super::{
    costs::{describe, setting, Bench, Ended},
    orders::Random,
    *,
};
use crate::nfs_client::kernel::{blocking, MountGuard};
use space_core::crypto::canonical_cbor;
use space_daemon::os_mount::SystemMounts;
use std::{
    path::PathBuf,
    process::{Command, Stdio},
};
use tokio::time::{sleep, Instant};

const MOUNT_LIMIT: Duration = Duration::from_secs(48 * HOUR);

/// Run a script with Git in `dir`, away from the threads that answer the kernel.
async fn sh(dir: &Path, script: String) -> String {
    let dir = dir.to_owned();
    blocking(move || {
        let mut command = Command::new("bash");
        command
            .args(["-euc", &format!("cd \"$1\"\n{script}"), "bash"])
            .arg(&dir)
            .current_dir("/")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null());
        for role in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{role}_NAME"), "Kleya");
            command.env(format!("GIT_{role}_EMAIL"), "k@example.com");
        }
        let ended = command.output().unwrap();
        let said = String::from_utf8_lossy(&ended.stderr).into_owned();
        assert!(ended.status.success(), "{script}: {said}");
        String::from_utf8(ended.stdout).unwrap().trim().to_owned()
    })
    .await
}

struct Mounted {
    host: Host,
    dir: PathBuf,
    guard: MountGuard,
}

async fn mounted(bench: &Bench) -> Mounted {
    let dir = tempfile::tempdir().unwrap().keep().join("mnt");
    let guard = MountGuard::with_limit(&dir, MOUNT_LIMIT);
    let host = bench.host(Some(&dir)).await;
    Mounted { host, dir, guard }
}

impl Lab {
    /// A host with a mount and a [`Line`] of its own.
    async fn mounted_host(self: &Arc<Self>) -> Mounted {
        let dir = tempfile::tempdir().unwrap().keep().join("mnt");
        let guard = MountGuard::with_limit(&dir, MOUNT_LIMIT);
        let mut host = self.idle_host().await;
        let options = daemon_options(
            "alpha",
            (&host.node.kleyad.run_dir, &host.node.state_dir()),
            Arc::clone(&host.line) as Arc<dyn ObjectStore>,
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            Arc::new(SystemMounts),
        );
        host.daemon = Some(run::start(options, CancellationToken::new()).unwrap());
        let ipc_version = IPC_VERSION_V1;
        let enroll = host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let (role, now) = (GrantRole::Writer, self.clock.now_unix());
        let until = now + 400 * DAY;
        let mut attach = build_custom_attach_request(&self.auth, &enroll, role, vec![], now, until);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut attach
        {
            *mountpoint = Some(dir.display().to_string());
            *headless = mountpoint.is_none();
        }
        assert_eq!(host.ipc(attach).await, SpaceIpcResponse::Ok);
        Mounted { host, dir, guard }
    }
}

impl Mounted {
    async fn stop(self) {
        self.host.stop().await;
        drop(self.guard);
        std::fs::remove_dir_all(self.dir.parent().unwrap()).unwrap();
    }
}

/// Uncompressed size of the listing of `slice` if it were one snapshot, and the number of parts
/// that it has.
async fn listing_bytes(lab: &Lab, slice: SharedSlice) -> (usize, usize) {
    let top = lab.root_snapshot(slice).await;
    let mut bundles = Vec::new();
    for part in &top.header.parts {
        let stored = lab.disk.get(&s3_keys::snapshot(part)).await.unwrap();
        bundles.push(decode_snapshot(&lab.seen(), &stored.unwrap().bytes).unwrap());
    }
    let parts = bundles.len();
    if bundles.is_empty() {
        bundles.push(top);
    }
    let sizes = bundles
        .iter()
        .map(|bundle| canonical_cbor(bundle).unwrap().len());
    (sizes.sum(), parts)
}

fn listed(dir: &Path, commits: usize) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join(format!("files.{commits}"))).unwrap();
    let paths = text.lines().map(|line| line.rsplit_once(' ').unwrap().0);
    let mut paths: Vec<_> = paths
        .filter_map(|path| {
            // Refs and heads of operations have been replaced since.
            let known = std::fs::metadata(dir.join("repo").join(path)).ok()?;
            Some((known.modified().unwrap(), path.to_owned()))
        })
        .collect();
    // An object is always written after those that it names.
    paths.sort();
    paths.into_iter().map(|(_, path)| path).collect()
}

/// Copy files of the repository at `from` into the mount.
async fn copy(from: &Path, to: &Mounted, paths: &[String]) {
    let (from, to, paths) = (from.join("repo"), to.dir.join("repo"), paths.to_vec());
    // One of the files is a pack of some 300 MB, which takes longer than a step may.
    let copied = tokio::task::spawn_blocking(move || {
        for path in paths {
            let to = to.join(&path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(from.join(&path), to).unwrap();
        }
    });
    copied.await.unwrap();
}

fn describe_uploads(log: &[Ended]) {
    let mut sums: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for request in log.iter().filter(|request| request.op == Op::Put) {
        let kind = request.key.split('/').next().unwrap();
        let sum = sums.entry(kind).or_default();
        *sum = (sum.0 + 1, sum.1 + request.bytes);
    }
    println!("uploads by prefix (number, bytes): {sums:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measures for hours with a repository of its own"]
async fn cost_of_large_listings() {
    let from = PathBuf::from(std::env::var("COST_REPOSITORY").unwrap());
    let bench = Bench::new().await;
    let host = mounted(&bench).await;
    sh(&host.dir, "git init -q --bare repo/.git".into()).await;
    let mut known = BTreeSet::new();
    let (step, last) = (1_000, setting("COMMITS", 10_000_usize));
    let singles = setting("SINGLES", 1_000_usize);
    let mut rest = Vec::new();
    for commits in (0..=last).step_by(step) {
        let mut new = listed(&from, commits);
        new.retain(|path| known.insert(path.clone()));
        if commits == last {
            rest = new;
            break;
        }
        copy(&from, &host, &new).await;
        let began = Instant::now();
        host.host.exchange().await;
        let took = began.elapsed().as_secs_f64();
        let (union, parts) = listing_bytes(&bench.lab, SharedSlice::UnionCas).await;
        let (coord, _) = listing_bytes(&bench.lab, SharedSlice::Coord).await;
        println!(
            "{commits} commits, {} files: union-cas {union} bytes in {parts} parts, \
             coord {coord} bytes, published in {took:.1} s without delays",
            known.len()
        );
    }
    let commits = sh(
        &from,
        format!("git -C repo/.git rev-list --reverse -n {} g", step / 2),
    )
    .await;
    let commits: Vec<&str> = commits.lines().collect();
    let per_commit = rest.len().div_ceil(singles);
    bench.slow_down();
    let (mut took, mut parts_written) = (Vec::new(), Vec::new());
    for (number, new) in rest.chunks(per_commit).enumerate() {
        copy(&from, &host, new).await;
        if let Some(commit) = (number / 2).checked_sub(2).and_then(|at| commits.get(at)) {
            let set = format!("git -C repo/.git update-ref refs/heads/g {commit}");
            sh(&host.dir, set).await;
        }
        let began = Instant::now();
        host.host.exchange().await;
        took.push(began.elapsed().as_secs_f64());
        let log = bench.link.take_log();
        if number < 3 {
            describe_uploads(&log);
        }
        #[allow(clippy::cast_precision_loss)] // They are few.
        let sent = log.iter().map(|request| request.bytes).sum::<usize>() as f64;
        parts_written.push(sent / 1e6);
    }
    describe("publication of one commit, seconds", took);
    describe("transfer of one publication, MB", parts_written);
    for slice in SharedSlice::ALL {
        println!("{slice}: {:?}", listing_bytes(&bench.lab, slice).await);
    }
    bench.stop();
    host.stop().await;
}

/// What the publications of one host came to.
#[derive(Default)]
struct Published {
    took: Vec<f64>,
    /// Writes of the root that was replaced most often, for each publication.
    attempts: Vec<f64>,
    failed: Vec<String>,
}

/// Commit to a branch of its own again and again, and publish each commit.
async fn publish_until(end: Instant, number: u64, mounted: &Mounted, link: &Line) -> Published {
    let every = setting("EVERY", 60.0_f64);
    let seed = 1_000 * setting("SEED", 0_u64) + number + 1;
    let (mut random, mut result) = (Random(seed), Published::default());
    let branch = format!("refs/heads/host-{number}");
    let mut round = 0;
    loop {
        #[allow(clippy::cast_precision_loss)] // It is a part of a second.
        let share = random.below(1_000) as f64 / 500.0;
        sleep(Duration::from_secs_f64(every * share)).await;
        if Instant::now() >= end {
            return result;
        }
        round += 1;
        let script = format!(
            "cd repo/.git
             blob=$(echo {number}-{round} | git hash-object -w --stdin)
             tree=$(printf '100644 blob %s\\tfile\\n' \"$blob\" | git mktree)
             parent=$(git rev-parse -q --verify {branch} || true)
             new=$(git commit-tree \"$tree\" ${{parent:+-p $parent}} -m {round})
             git update-ref {branch} \"$new\""
        );
        sh(&mounted.dir, script).await;
        link.clear();
        let round_trip = Duration::from_millis(setting("RTT_MS", 50));
        link.before_each(move |_| async move {
            sleep(round_trip).await;
            Act::Go
        });
        let began = Instant::now();
        let daemon = mounted.host.daemon().daemon();
        if let Err(err) = Box::pin(daemon.publish_shared()).await {
            result.failed.push(err.to_string());
        }
        result.took.push(began.elapsed().as_secs_f64());
        let writes = |slice: SharedSlice| link.count(Op::Put, slice.root_key());
        let most = SharedSlice::ALL.into_iter().map(writes).max().unwrap();
        #[allow(clippy::cast_precision_loss)] // They are few.
        result.attempts.push(most as f64);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "measures for COST_MINUTES"]
async fn cost_of_publishing_at_once() {
    let hosts = setting("HOSTS", 5_u64);
    let bench = Bench::new().await;
    let mut all = Vec::new();
    for _ in 0..hosts {
        all.push(Box::pin(bench.lab.mounted_host()).await);
    }
    sh(&all[0].dir, "git init -q --bare repo/.git".into()).await;
    all[0].host.exchange().await;
    for mounted in &all[1..] {
        mounted.host.exchange().await;
    }
    let end = Instant::now() + Duration::from_secs(60 * setting("MINUTES", 60));
    let publishing = all.iter().zip(0..).map(|(mounted, number)| {
        let link = Arc::clone(&mounted.host.line);
        async move { publish_until(end, number, mounted, &link).await }
    });
    let results = super::claims::all_at_once(publishing).await;
    let (mut total, mut expected) = (Published::default(), Vec::new());
    for (result, number) in results.into_iter().zip(0..) {
        expected.push((number, result.took.len()));
        total.took.extend(result.took);
        total.attempts.extend(result.attempts);
        total.failed.extend(result.failed);
    }
    let too_many = total.attempts.iter().filter(|count| **count > 8.0).count();
    println!(
        "{hosts} hosts: {} failed, {too_many} with more than 8 attempts {:?}",
        total.failed.len(),
        total.failed.iter().collect::<BTreeSet<_>>()
    );
    describe("publication, seconds", total.took);
    describe("attempts", total.attempts);
    for mounted in &all {
        mounted.host.line.clear();
    }
    for _ in 0..2 {
        for mounted in &all {
            mounted.host.exchange().await;
        }
    }
    // The kernel knows a directory for up to three seconds.
    sleep(Duration::from_secs(5)).await;
    for mounted in &all {
        for (number, commits) in &expected {
            let count = format!("git -C repo/.git rev-list --count refs/heads/host-{number}");
            assert_eq!(sh(&mounted.dir, count).await, commits.to_string());
        }
    }
    println!("every host has every commit");
    bench.stop();
    for mounted in all {
        mounted.stop().await;
    }
}

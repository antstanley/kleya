//! What flushes, reclamation and cold reads cost over a slow connection.
//!
//! The connection is simulated: requests of one direction share its bandwidth one after another,
//! and each takes a round trip as well. The files come from a directory, for example the sources
//! of public packages:
//!
//! ```text
//! COST_FILES=100000 COST_SOURCE=~/.cargo/registry/src COST_MINUTES=60 COST_EDITS=constant \
//!     cargo test --release -p space-daemon --test daemon_e2e cost_of_flushes -- --ignored \
//!     --nocapture
//! ```
#![allow(clippy::print_stdout)] // The measurements are what this prints.

use super::{orders::Random, *};
use crate::nfs_client::kernel::{blocking, MountGuard};
use space_core::{
    limits::{FLUSH_SNAPSHOT_GAP_FACTOR, RECLAIM_QUIET_SECONDS},
    ports::RangeParts,
};
use space_daemon::{
    bus::KleyadSockets,
    limits::LAST_WRITE_BACK_TIMEOUT,
    os_mount::{OsMounts, SystemMounts},
    service::DaemonOptions,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::time::{sleep, sleep_until, Instant};
use tokio_util::sync::CancellationToken;

const MBIT: f64 = 125_000.0;

pub(super) fn setting<T: std::str::FromStr>(name: &str, default: T) -> T {
    let given = std::env::var(format!("COST_{name}")).ok();
    given
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// One direction of a connection, which is free again at the given time.
struct Direction {
    bytes_per_second: f64,
    free_at: Mutex<Instant>,
}

impl Direction {
    fn new(mbits: f64) -> Self {
        Self {
            bytes_per_second: mbits * MBIT,
            free_at: Mutex::new(Instant::now()),
        }
    }

    async fn carry(&self, bytes: usize) {
        #[allow(clippy::cast_precision_loss)] // It is a simulation.
        let time = Duration::from_secs_f64(bytes as f64 / self.bytes_per_second);
        let done = {
            let mut free_at = self.free_at.lock().unwrap();
            *free_at = (*free_at).max(Instant::now()) + time;
            *free_at
        };
        sleep_until(done).await;
    }
}

/// A request that has ended.
#[derive(Clone)]
pub(super) struct Ended {
    pub(super) op: Op,
    pub(super) key: String,
    pub(super) bytes: usize,
    began: Instant,
    done: Instant,
}

/// The body of a reply, which shares the connection with others packet by packet.
struct Arriving {
    bytes: Vec<u8>,
    down: Option<Arc<Direction>>,
}

#[async_trait::async_trait]
impl RangeParts for Arriving {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        const PACKET_BYTES: usize = 4_096;
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let behind = self.bytes.split_off(PACKET_BYTES.min(self.bytes.len()));
        let part = std::mem::replace(&mut self.bytes, behind);
        if let Some(down) = &self.down {
            down.carry(part.len()).await;
        }
        Ok(Some(part))
    }
}

/// A bucket behind a slow connection.
pub(super) struct Slow {
    disk: Arc<InMemoryObjectStore>,
    delays: AtomicBool,
    round_trip: Duration,
    up: Direction,
    down: Arc<Direction>,
    log: Mutex<Vec<Ended>>,
}

impl Slow {
    async fn pass<T>(
        &self,
        (op, key, sent): (Op, &str, usize),
        request: impl Future<Output = Result<T>> + Send,
        received: impl Fn(&T) -> usize + Send,
    ) -> Result<T> {
        let began = Instant::now();
        let is_slow = self.delays.load(Ordering::SeqCst);
        if is_slow {
            self.up.carry(sent).await;
            sleep(self.round_trip).await;
        }
        let answer = request.await;
        let bytes = answer.as_ref().map_or(0, received);
        if is_slow {
            self.down.carry(bytes).await;
        }
        self.log.lock().unwrap().push(Ended {
            op,
            key: key.to_owned(),
            bytes: sent + bytes,
            began,
            done: Instant::now(),
        });
        answer
    }

    pub(super) fn take_log(&self) -> Vec<Ended> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl ObjectStore for Slow {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        let len = |found: &Option<ObjectData>| found.as_ref().map_or(0, |found| found.bytes.len());
        self.pass((Op::Get, key, 0), self.disk.get(key), len).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        let request = self.disk.get_record(key);
        self.pass((Op::Get, key, 0), request, |_| 0).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        let request = self.disk.get_if_changed(key, etag);
        self.pass((Op::Access, key, 0), request, |_| 0).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        let request = self.disk.get_range(key, start, end);
        let len = |found: &Option<Vec<u8>>| found.as_ref().map_or(0, Vec::len);
        self.pass((Op::Range, key, 0), request, len).await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        let request = self.disk.get_range(key, start, end);
        // The body arrives after the round trip, which is where the time of it counts.
        let found = self.pass((Op::Range, key, 0), request, |_| 0).await?;
        let is_slow = self.delays.load(Ordering::SeqCst);
        let parts = found.map(|bytes| Arriving {
            bytes,
            down: is_slow.then(|| Arc::clone(&self.down)),
        });
        Ok(parts.map(|parts| Box::new(parts) as Box<dyn RangeParts>))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let len = body.len();
        let request = self.disk.put(key, body, condition);
        self.pass((Op::Put, key, len), request, |_| 0).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.pass((Op::Delete, key, 0), self.disk.delete(key), |()| 0)
            .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.pass((Op::List, prefix, 0), self.disk.list(prefix), |_| 0)
            .await
    }
}

/// Files below `COST_SOURCE`, repeated under other names until there are `count`.
fn sources(count: usize) -> Vec<(String, Vec<u8>)> {
    let root = PathBuf::from(std::env::var("COST_SOURCE").expect("COST_SOURCE names a directory"));
    let (mut open, mut found) = (vec![root.clone()], Vec::new());
    while let Some(directory) = open.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                open.push(entry.path());
            } else if kind.is_file() && entry.metadata().unwrap().len() < 1 << 20 {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    let mut files = Vec::with_capacity(count);
    for n in 0..count {
        let (path, copy) = (&found[n % found.len()], n / found.len());
        let mut bytes = std::fs::read(path).unwrap();
        if copy > 0 {
            bytes.extend(copy.to_le_bytes());
        }
        let path = path.strip_prefix(&root).unwrap().to_str().unwrap();
        files.push((format!("copy-{copy}/{path}"), bytes));
    }
    files
}

pub(super) struct Bench {
    pub(super) lab: Arc<Lab>,
    pub(super) link: Arc<Slow>,
    ticking: tokio::task::JoinHandle<()>,
}

impl Bench {
    /// A bucket that is reached at once until [`Self::slow_down`].
    pub(super) async fn new() -> Self {
        let lab = Lab::new(0xE7).await;
        let link = Slow {
            disk: Arc::clone(&lab.disk),
            delays: AtomicBool::new(false),
            round_trip: Duration::from_millis(setting("RTT_MS", 50)),
            up: Direction::new(setting("UP_MBIT", 20.0)),
            down: Arc::new(Direction::new(setting("DOWN_MBIT", 100.0))),
            log: Mutex::new(Vec::new()),
        };
        let clock = Arc::clone(&lab.clock);
        let ticking = tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(1)).await;
                clock.advance(1);
            }
        });
        Self {
            lab,
            link: Arc::new(link),
            ticking,
        }
    }

    /// Let the clock of the Space stand still.
    pub(super) fn stop(&self) {
        self.ticking.abort();
    }

    pub(super) fn slow_down(&self) {
        self.link.take_log();
        self.link.delays.store(true, Ordering::SeqCst);
    }

    pub(super) async fn host(&self, mounts: Option<&Path>) -> Host {
        let mut host = self.lab.idle_host().await;
        let run_dir = host.node.kleyad.run_dir.clone();
        let os_mounts: Arc<dyn OsMounts> = match mounts {
            Some(_) => Arc::new(SystemMounts),
            None => host.node.mounts.clone(),
        };
        let options = DaemonOptions {
            space: self.lab.auth.config.space_name.clone(),
            sockets: KleyadSockets::in_run_dir(&run_dir),
            run_dir,
            state_dir: host.node.state_dir(),
            home_dir: None,
            cache_home: None,
            config_home: None,
            object_store_override: Some(Arc::clone(&self.link) as Arc<dyn ObjectStore>),
            cache_max_bytes_override: Some(setting("CACHE_MIB", 20 * 1_024) << 20),
            last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
            os_mounts,
            clock: Arc::clone(&self.lab.clock) as Arc<dyn Clock>,
            flushes_in_background: false,
            follows_contributions: false,
            space_format: space_core::limits::SPACE_FORMAT,
            heartbeats_on_request: true,
        };
        let daemon = space_daemon::run::start(options, CancellationToken::new()).unwrap();
        host.daemon = Some(daemon);
        let ipc_version = IPC_VERSION_V1;
        let enroll = host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let now = self.lab.clock.now_unix();
        let (role, auth) = (GrantRole::Writer, &self.lab.auth);
        let mut attach =
            build_custom_attach_request(auth, &enroll, role, vec![], now, now + 400 * DAY);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut attach
        {
            *mountpoint = mounts.map(|path| path.display().to_string());
            *headless = mountpoint.is_none();
        }
        assert_eq!(host.ipc(attach).await, SpaceIpcResponse::Ok);
        host
    }

    /// Store `files` from a host that is gone afterwards or goes on.
    async fn seeded(&self, files: &[(String, Vec<u8>)]) -> Host {
        let host = self.host(None).await;
        host.hold(false).await;
        for (path, bytes) in files {
            host.write_deep(path, bytes).await;
        }
        host.flush().await.unwrap();
        host
    }
}

impl Host {
    /// Write a file and make every directory that it needs.
    async fn write_deep(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let mut at = vfs.lookup_rel_path("ws/agent-1").unwrap().unwrap();
        let (directories, name) = path.rsplit_once('/').unwrap_or(("", path));
        for directory in directories.split('/').filter(|name| !name.is_empty()) {
            let made = vfs.mkdir(at, directory, SAttr3::default());
            at = match made {
                Ok(made) => made.ino,
                Err(_) => vfs.store().get_dirents(at).unwrap()[directory],
            };
        }
        let how = CreateHow3::Unchecked(SAttr3 {
            mode: Some(0o644),
            size: Some(0),
            ..SAttr3::default()
        });
        let file = vfs.create(at, name, how).await.unwrap();
        vfs.write(file.ino, 0, bytes).await.unwrap();
    }
}

pub(super) fn describe(name: &str, mut values: Vec<f64>) {
    values.sort_by(f64::total_cmp);
    let at = |percent: usize| values[(values.len() - 1) * percent / 100];
    println!(
        "{name}: {} samples, p50 {:.3}, p90 {:.3}, p99 {:.3}, max {:.3}",
        values.len(),
        at(50),
        at(90),
        at(99),
        at(100)
    );
}

/// Edit files as `COST_EDITS` says: `constant` is one every 200 ms, so that the workspace is never
/// quiet. `session` is a few files every 20 to 40 seconds, and 200 of them every five minutes.
/// Returns how long each write took.
async fn edit(host: &Host, files: &[(String, Vec<u8>)], end: Instant) -> Vec<f64> {
    let is_constant = std::env::var("COST_EDITS").is_ok_and(|edits| edits == "constant");
    // Work stays with some of the files for a while.
    let busy = setting("HOT_FILES", 300_u64).min(files.len() as u64);
    let (mut random, mut round, mut took) = (Random(7), 0_u64, Vec::new());
    while Instant::now() < end {
        round += 1;
        let count = match round % 10 {
            _ if is_constant => 1,
            0 => 200,
            _ => 1 + random.below(5),
        };
        for _ in 0..count {
            let area = round / 100 * busy % (files.len() as u64);
            let number = usize::try_from(area + random.below(busy)).unwrap() % files.len();
            let path = format!("ws/agent-1/{}", files[number].0);
            let vfs = host.daemon().daemon().vfs().await.unwrap();
            let file = vfs.lookup_rel_path(&path).unwrap().unwrap();
            // An edit within the file, which needs what the file had before.
            let began = Instant::now();
            vfs.write(file, 0, &round.to_le_bytes()).await.unwrap();
            took.push(began.elapsed().as_secs_f64() * 1e3);
        }
        let pause = if is_constant {
            200
        } else {
            20_000 + random.below(20_000)
        };
        sleep(Duration::from_millis(pause)).await;
    }
    took
}

/// When each snapshot was begun, and the oldest edit in it.
async fn watch_edits(vfs: Arc<SpaceVfs>, ws: WorkspaceName, seen: Arc<Mutex<Vec<Instant>>>) {
    let mut oldest = None;
    loop {
        let first = vfs.edit_times(&ws, false).map(|edits| edits.first);
        if oldest.is_some() && first != oldest {
            seen.lock().unwrap().extend(oldest);
        }
        oldest = first;
        sleep(Duration::from_millis(20)).await;
    }
}

/// What the requests of each flush took, from its first one to its confirmation.
fn report_flushes(log: &[Ended], oldest: &[Instant], ran: Duration) {
    let is = |ended: &Ended, op, prefix: &str| ended.op == op && ended.key.starts_with(prefix);
    let (mut took, mut ages, mut began, mut count) = (Vec::new(), Vec::new(), None, 0);
    let mut confirmed = None;
    for request in log {
        if is(request, Op::Get, "leases/") {
            began = Some(request.began);
        } else if is(request, Op::Put, "leases/") {
            confirmed = began.take();
        } else if is(request, Op::Range, "snapshots/") {
            if let Some(began) = confirmed.take() {
                took.push((request.done - began).as_secs_f64());
                ages.extend(
                    oldest
                        .get(count)
                        .map(|age| (request.done - *age).as_secs_f64()),
                );
                count += 1;
            }
        }
    }
    describe("flush, seconds", took);
    describe("age of the oldest edit, seconds", ages);
    let mut listing_time = Duration::ZERO;
    for prefix in ["snapshots/", "packlets/", "leases/"] {
        let puts = log.iter().filter(|request| is(request, Op::Put, prefix));
        let (number, bytes) = puts
            .clone()
            .fold((0, 0), |(n, b), put| (n + 1, b + put.bytes));
        println!("{prefix} {number} objects, {bytes} bytes");
        if prefix == "snapshots/" {
            listing_time = puts.map(|put| put.done - put.began).sum();
        }
    }
    let share = listing_time.as_secs_f64() / ran.as_secs_f64();
    println!(
        "listings use {:.1} % of the time of the connection",
        share * 100.0
    );
    let factor = f64::from(FLUSH_SNAPSHOT_GAP_FACTOR);
    assert!(share <= 1.1 / factor, "{share}");
}

/// Give up what was quiet for `quiet` seconds, and note what still waits, once a minute.
async fn reclaim_after(vfs: Arc<SpaceVfs>, quiet: u64, waiting: Arc<Mutex<Vec<f64>>>) {
    let quiet = Duration::from_secs(quiet);
    // The change times of files do not follow a simulated clock, but they are in order.
    let mut marks = Vec::new();
    loop {
        marks.push((Instant::now(), vfs.store().next_monotonic_ns()));
        sleep(Duration::from_secs(60)).await;
        let is_quiet = |mark: &&(Instant, u64)| mark.0.elapsed() >= quiet;
        if let Some((_, until_ns)) = marks.iter().rev().find(is_quiet).copied() {
            let reclaiming = Arc::clone(&vfs);
            let now_ns = until_ns + RECLAIM_QUIET_SECONDS * 1_000_000_000;
            let done = move || reclaiming.reclaim_quiet(now_ns, || false);
            tokio::task::spawn_blocking(done).await.unwrap().unwrap();
        }
        let bytes = extent_bytes(&vfs);
        #[allow(clippy::cast_precision_loss)]
        waiting.lock().unwrap().push(bytes as f64 / 1_048_576.0);
    }
}

fn extent_bytes(vfs: &SpaceVfs) -> u64 {
    let root = vfs.lookup_rel_path("ws/agent-1").unwrap().unwrap();
    let (mut open, mut bytes) = (vec![root], 0);
    while let Some(directory) = open.pop() {
        for ino in vfs.store().get_dirents(directory).unwrap().into_values() {
            let inode = vfs.store().get_inode(ino).unwrap().unwrap();
            if inode.ftype == space_nfs::proto::FType3::Dir {
                open.push(ino);
            } else if inode.has_extents {
                bytes += inode.size;
            }
        }
    }
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measures for COST_MINUTES"]
async fn cost_of_flushes() {
    let bench = Bench::new().await;
    let files = sources(setting("FILES", 10_000));
    let host = bench.seeded(&files).await;
    let ran = Duration::from_secs(60 * setting("MINUTES", 60));
    bench.slow_down();
    let daemon = Arc::clone(host.daemon().daemon());
    let vfs = daemon.vfs().await.unwrap();
    let (oldest, stop) = (Arc::default(), CancellationToken::new());
    let watching = watch_edits(vfs, bench.lab.ws.clone(), Arc::clone(&oldest));
    let watching = tokio::spawn(watching);
    let flushing = tokio::spawn(daemon.flush_in_background(stop.clone()));
    let took = edit(&host, &files, Instant::now() + ran).await;
    describe("write, milliseconds", took);
    let log = bench.link.take_log();
    report_flushes(&log, &oldest.lock().unwrap(), ran);
    stop.cancel();
    flushing.await.unwrap();
    watching.abort();
    bench.ticking.abort();
    host.line.clear();
    host.stop().await;
}

/// The same with files that are given up after `COST_QUIET` seconds. Time is simulated here, so
/// that it is over soon, and what the processor does takes none.
#[tokio::test]
#[ignore = "measures"]
async fn cost_of_reclaiming() {
    let bench = Bench::new().await;
    let files = sources(setting("FILES", 2_000));
    let host = bench.seeded(&files).await;
    bench.slow_down();
    let vfs = host.daemon().daemon().vfs().await.unwrap();
    tokio::time::pause();
    let waiting = Arc::default();
    let quiet = setting("QUIET", RECLAIM_QUIET_SECONDS);
    let reclaiming = reclaim_after(Arc::clone(&vfs), quiet, Arc::clone(&waiting));
    let reclaiming = tokio::spawn(reclaiming);
    let oldest = Arc::default();
    let watching = watch_edits(vfs, bench.lab.ws.clone(), Arc::clone(&oldest));
    let watching = tokio::spawn(watching);
    let stop = CancellationToken::new();
    let daemon = Arc::clone(host.daemon().daemon());
    let flushing = tokio::spawn(daemon.flush_in_background(stop.clone()));
    let ran = Duration::from_secs(60 * setting("MINUTES", 480));
    let took = edit(&host, &files, Instant::now() + ran).await;
    println!("quiet for {quiet} s");
    describe("delay of a write, milliseconds", took);
    describe("local extents, MiB", waiting.lock().unwrap().clone());
    let log = bench.link.take_log();
    report_flushes(&log, &oldest.lock().unwrap(), ran);
    let fetched = log.iter().filter(|request| {
        request.op == Op::Range && request.key.starts_with("packlets/") && request.bytes > 60
    });
    println!("fetched {} bytes", fetched.map(|r| r.bytes).sum::<usize>());
    reclaiming.abort();
    watching.abort();
    stop.cancel();
    flushing.await.unwrap();
    bench.ticking.abort();
    tokio::time::resume();
    host.stop().await;
}

/// Read files of 513 to 4,096 bytes one after another, in the order of the tree or in none. Those
/// that a workspace ignores have not come along.
fn read_small(root: &Path, files: &[(String, usize)]) -> Vec<f64> {
    let mut times = Vec::new();
    let mut ignored = 0;
    for (path, _) in files.iter().filter(|(_, len)| (513..=4_096).contains(len)) {
        let began = std::time::Instant::now();
        match std::fs::read(root.join(path)) {
            Ok(_) => times.push(began.elapsed().as_secs_f64() * 1e3),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ignored += 1,
            Err(err) => panic!("{path}: {err}"),
        }
    }
    println!("{} files read, {ignored} ignored", times.len());
    times
}

/// Run `COST_COMMAND` in a workspace that the host has just attached, or read its small files.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measures with a mount of the system"]
async fn cost_of_a_cold_workspace() {
    let bench = Bench::new().await;
    let files = sources(setting("FILES", 10_000));
    let seeding = bench.seeded(&files).await;
    seeding.stop().await;
    let mut sizes: Vec<(String, usize)> = files
        .iter()
        .map(|(path, bytes)| (path.clone(), bytes.len()))
        .collect();
    drop(files);
    let command = std::env::var("COST_COMMAND").ok();
    for run in 0..setting("RUNS", 10) {
        bench.link.delays.store(true, Ordering::SeqCst);
        let directory = crate::short_tmp();
        let mountpoint = directory.path().join("mnt");
        let guard = MountGuard::new(&mountpoint);
        let host = bench.host(Some(&mountpoint)).await;
        let began = Instant::now();
        host.hold(false).await;
        println!(
            "run {run}: attached in {:.2} s",
            began.elapsed().as_secs_f64()
        );
        let root = mountpoint.join("ws/agent-1");
        let began = Instant::now();
        if let Some(command) = command.clone() {
            let ended = tokio::process::Command::new("sh")
                .args(["-c", &command])
                .current_dir(root)
                .status();
            assert!(ended.await.unwrap().success());
        } else {
            if std::env::var("COST_ORDER").is_ok_and(|order| order == "random") {
                sizes.sort_by_key(|(path, _)| Blake3Digest::hash(path.as_bytes()));
            }
            let sizes = sizes.clone();
            let times = tokio::task::spawn_blocking(move || read_small(&root, &sizes));
            describe("first read, milliseconds", times.await.unwrap());
        }
        println!("run {run}: {:.2} s", began.elapsed().as_secs_f64());
        bench.link.delays.store(false, Ordering::SeqCst);
        host.stop().await;
        blocking(move || drop(guard)).await;
    }
    bench.ticking.abort();
}

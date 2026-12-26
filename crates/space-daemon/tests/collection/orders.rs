//! Orders of flushes, takeovers, crashes, collections and repairs: random ones with real daemons,
//! in which a collection and a flush can stop between any two requests, and all short ones that
//! end with a repair.

use super::*;
use space_core::{
    crypto::sign_workspace_lease, limits::FLUSH_COMMIT_SECONDS_MAX, model::worker::PlanSource,
    ports::LeaseMarkStore as _,
};
use space_daemon::{
    lease_marks::LeaseMarksFile,
    limits::{ACCESS_READ_TIMEOUT, LEASE_UPDATE_TIMEOUT},
    service::error_code,
};
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinHandle, time::Instant};

/// Time after which a request that was let through must have gone on, also on a busy machine.
const NEGLECT: Duration = Duration::from_secs(5);

/// `SplitMix64`, so that a failing seed can be run again.
pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % bound
    }

    pub(super) fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[usize::try_from(self.below(from.len() as u64)).unwrap()]
    }
}

/// Lets a line do only as many requests as it was given.
pub(super) struct Gate {
    permits: Semaphore,
    waiting: AtomicUsize,
    passed: AtomicUsize,
    delays: Mutex<Delays>,
    pub(super) cut: AtomicBool,
}

/// What the requests of a line went through at its gate, in real time.
struct Delays {
    /// When requests were let through last.
    opened: Instant,
    /// How long they were held back, all together.
    held: Duration,
    /// Whether someone has given up on one that was held back.
    abandoned: bool,
    /// Whether one was let through and nobody went on with it.
    neglected: bool,
}

/// A request that a gate holds back. It may also end because nobody waits for it any more.
struct Held<'a> {
    gate: &'a Gate,
    since: Instant,
    passed: bool,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut delays = self.gate.delays.lock().unwrap();
        delays.held += self.since.elapsed();
        if !self.passed {
            // Its permit, if it had one, has just gone back.
            let had_permit = self.gate.permits.available_permits() > 0;
            delays.neglected |= had_permit && delays.opened.elapsed() >= NEGLECT;
            delays.abandoned = true;
        }
        drop(delays);
        self.gate.waiting.fetch_sub(1, Ordering::SeqCst);
        if self.passed {
            self.gate.passed.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Gate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            permits: Semaphore::new(0),
            waiting: AtomicUsize::new(0),
            passed: AtomicUsize::new(0),
            delays: Mutex::new(Delays {
                opened: Instant::now(),
                held: Duration::ZERO,
                abandoned: false,
                neglected: false,
            }),
            cut: AtomicBool::new(false),
        })
    }

    pub(super) async fn pass(&self) -> Act {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let mut held = Held {
            gate: self,
            since: Instant::now(),
            passed: false,
        };
        self.permits.acquire().await.unwrap().forget();
        held.passed = true;
        drop(held);
        if self.cut.load(Ordering::SeqCst) {
            Act::Fail
        } else {
            Act::Go
        }
    }

    fn open(&self, count: usize) {
        self.delays.lock().unwrap().opened = Instant::now();
        self.permits.add_permits(count);
    }

    /// Whether `err` only says that a request was held back for longer than a daemon waits for the
    /// store. That limit is in real time, which passes quickly on a busy machine. It is shorter
    /// for the requests of a flush that the state of the daemon is held for.
    ///
    /// It is a defect if the gate did not hold requests back for that long, or if the request was
    /// let through and the daemon did not go on with it.
    pub(super) fn outlasted(&self, err: &SpaceError) -> bool {
        let (cause, limit) = match err {
            SpaceError::Storage { source, .. } => (source.downcast_ref(), ACCESS_READ_TIMEOUT),
            SpaceError::Io(cause) => (Some(cause), LEASE_UPDATE_TIMEOUT),
            _ => return false,
        };
        let timed_out =
            cause.is_some_and(|err: &std::io::Error| err.kind() == std::io::ErrorKind::TimedOut);
        let delays = self.delays.lock().unwrap();
        let held_long = delays.held >= limit / 2;
        timed_out && held_long && delays.abandoned && !delays.neglected
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_request_that_the_gate_held_back_for_long_may_time_out() {
    use std::io::ErrorKind::TimedOut;
    let late_read = || SpaceError::storage("test", std::io::Error::from(TimedOut));
    let late_update = || SpaceError::Io(TimedOut.into());
    let (read, update) = (ACCESS_READ_TIMEOUT, LEASE_UPDATE_TIMEOUT);
    let tick = Duration::from_millis(1);
    for (late, held, let_through, excused) in [
        (late_read as fn() -> SpaceError, read, false, true),
        (late_read, (read / 2).saturating_sub(tick), false, false),
        (late_update, update, false, true),
        (late_update, (update / 2).saturating_sub(tick), false, false),
        // What this test is for: a daemon that waits for something else meanwhile.
        (late_read, read, true, false),
        (late_update, update, true, false),
    ] {
        let gate = Gate::new();
        let mut request = Box::pin(gate.pass());
        assert!(poll_once(request.as_mut()).await.is_none());
        if let_through {
            gate.open(1);
        }
        tokio::time::advance(held).await;
        assert!(!gate.outlasted(&late()), "nobody has given up yet");
        drop(request);
        assert_eq!(gate.outlasted(&late()), excused, "{held:?} {let_through}");
        let cut = || std::io::Error::other("cut");
        assert!(!gate.outlasted(&SpaceError::storage("test", cut())));
        assert!(!gate.outlasted(&SpaceError::Io(cut())));
    }
}

/// Remove every file below `directory`. Others may do so at the same time.
pub(super) fn remove_files(directory: &Path) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            remove_files(&path);
        } else if let Err(err) = std::fs::remove_file(path) {
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
    }
}

async fn poll_once<T>(mut future: Pin<&mut impl Future<Output = T>>) -> Option<T> {
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(done) => Poll::Ready(Some(done)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

/// Something that goes on in the background, one request at a time.
pub(super) struct Paused<T> {
    pub(super) gate: Arc<Gate>,
    pub(super) task: JoinHandle<T>,
}

impl<T> Paused<T> {
    /// Allow `count` requests and wait until the next one is held back or the task has ended.
    pub(super) async fn advance(&self, count: usize) {
        let target = self.gate.passed.load(Ordering::SeqCst) + count;
        self.gate.open(count);
        let held = || {
            self.gate.passed.load(Ordering::SeqCst) >= target
                && self.gate.waiting.load(Ordering::SeqCst) > 0
        };
        while !self.task.is_finished() && !held() {
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
    }

    pub(super) async fn finish(self) -> T {
        self.gate.open(1 << 20);
        self.task.await.unwrap()
    }
}

/// How often the events happened that the rules are for. A test in which they do not happen
/// proves nothing.
#[derive(Debug, Default)]
struct Tally {
    deleted: u64,
    confirmed: u64,
    fenced: u64,
    /// Flushes whose host did not learn whether the lease update took effect.
    unclear: u64,
    /// Crashes after which a workspace with unflushed edits went on with them.
    resumed: u64,
    /// Crashes after which the edits were found in quarantine.
    quarantined: u64,
    /// Takeovers that a heartbeat found.
    noticed: u64,
    /// Edits made while a flush was under way.
    beside: u64,
    /// Files whose local extents were given up.
    reclaimed: u64,
    /// Parts of the contributions that flushes have confirmed.
    parts: u64,
}

struct World {
    seed: u64,
    lab: Arc<Lab>,
    random: Random,
    hosts: [Arc<Host>; 2],
    /// Whether the daemon believes that it holds the workspace.
    holds: [bool; 2],
    /// The files that each host has stored and confirmed, or loaded from the bucket, last.
    confirmed: [Files; 2],
    collection: Option<Paused<Result<Collected>>>,
    flush: Option<(usize, Paused<Result<Blake3Digest>>)>,
    /// Whether the connection of the running flush breaks at its lease update.
    breaks: bool,
    /// What the host of the running flush serves, and the files that were written meanwhile.
    beside: Option<(Arc<SpaceVfs>, Files)>,
    /// Whether the grants name the workspace, so that hosts contribute artifacts with it.
    contributes: bool,
    /// What the snapshot of the lease contributed when the running flush began, unless that
    /// lease is refused.
    contributed: Files,
    next_content: u64,
    tally: Tally,
    log: Vec<String>,
}

impl World {
    async fn new(seed: u64) -> Self {
        let lab = Lab::new(0xE0).await;
        let contributes = seed % 2 == 1;
        let hosts = if contributes {
            [lab.contributor().await, lab.contributor().await]
        } else {
            [lab.host().await, lab.host().await]
        };
        Self {
            seed,
            random: Random(seed),
            hosts: hosts.map(Arc::new),
            lab,
            contributes,
            contributed: Files::new(),
            holds: [false; 2],
            confirmed: Default::default(),
            collection: None,
            flush: None,
            breaks: false,
            beside: None,
            next_content: 10,
            tally: Tally::default(),
            log: Vec::new(),
        }
    }

    fn history(&self) -> String {
        format!("seed {}: {}", self.seed, self.log.join(", "))
    }

    /// The property that all the rules are for.
    async fn assert_committed_is_complete(&self) {
        let checked = self.lab.check_committed().await;
        assert_eq!(checked, Ok(()), "{}", self.history());
    }

    async fn files_on(&self, host: usize) -> Files {
        let mut files = Files::new();
        for name in ["a", "b", "c"] {
            if let Some(bytes) = self.hosts[host].read(&format!("agent-1/{name}")).await {
                files.insert(name.to_owned(), bytes);
            }
        }
        files
    }

    /// Content can only be gone from `host` if another host took the workspace.
    async fn assert_may_be_gone(&self, host: usize, name: &str) {
        let lease = self.lab.stored_lease().await.unwrap();
        let holds = lease.holder == Some(self.hosts[host].endpoint());
        assert!(!holds, "{host} cannot read {name}: {}", self.history());
    }

    async fn edit(&mut self, host: usize) {
        let name = self.random.pick(&["a", "b", "c"]);
        let (path, parked) = (format!("agent-1/{name}"), format!("agent-1/target/{name}"));
        let on = &self.hosts[host];
        if on.is_read_only().await {
            // Its quarantine was interrupted. Until that is repeated, nothing can be edited.
            let lease = self.lab.stored_lease().await.unwrap();
            assert_ne!(lease.holder, Some(on.endpoint()), "{}", self.history());
            return;
        }
        let (shown, hidden) = (on.find(&path).await, on.find(&parked).await);
        match (shown, hidden) {
            // Name content again that no snapshot has named for a while.
            (None, Some(_)) => {
                let readable = on.read(&parked).await.is_some();
                on.rename(&parked, &path).await;
                self.log.push(format!("{host} shows {name} again"));
                if !readable {
                    self.assert_may_be_gone(host, name).await;
                }
            }
            (Some(_), None) if self.random.below(3) > 0 => {
                let readable = on.read(&path).await.is_some();
                on.rename(&path, &parked).await;
                self.log.push(format!("{host} hides {name}"));
                if !readable {
                    self.assert_may_be_gone(host, name).await;
                }
            }
            _ => {
                self.next_content += 1;
                on.write(&path, &content(self.next_content)).await;
                self.log.push(format!("{host} writes {name}"));
            }
        }
    }

    /// Contribute some artifacts, often so many that they become a part.
    async fn contribute(&mut self, host: usize) {
        if !self.contributes {
            return;
        }
        let count = self.random.pick(&[0, 1, 12, 30, 40]);
        for _ in 0..count {
            self.next_content += 1;
            let (key, bytes) = (self.next_content, content(self.next_content));
            self.hosts[host]
                .put(&format!("artifacts/{key}"), &bytes[..1_000])
                .await;
        }
        self.log.push(format!("{host} contributes {count}"));
    }

    /// Start a flush that runs one request at a time. It may send its lease late, or lose its
    /// connection at that request, which then takes effect or does not.
    async fn start_flush(&mut self, host: usize) {
        self.contribute(host).await;
        self.contributed = Files::new();
        if self.contributes && self.lab.lease_is_in_time().await {
            self.contributed = self.lab.contributed().await.unwrap_or_default();
        }
        let breaks = self.random.below(4) == 0;
        let at_break = self.random.pick(&[Act::LoseAnswer, Act::Fail]);
        let broken = Arc::new(AtomicBool::new(false));
        let delays = [0, 0, 0, 200, 301, 7 * HOUR, 30 * HOUR];
        let delay = self.random.pick(&delays);
        let gate = Gate::new();
        let (holding, clock) = (Arc::clone(&gate), Arc::clone(&self.lab.clock));
        let delayed = Arc::new(AtomicBool::new(delay == 0));
        self.hosts[host].line.before_each(move |request| {
            let (gate, clock) = (Arc::clone(&holding), Arc::clone(&clock));
            let (delayed, broken) = (Arc::clone(&delayed), Arc::clone(&broken));
            async move {
                let act = gate.pass().await;
                let updates_lease = request.is(Op::Put, "leases/");
                if updates_lease && !delayed.swap(true, Ordering::SeqCst) {
                    clock.advance(delay);
                }
                if broken.load(Ordering::SeqCst) {
                    return Act::Fail;
                }
                if act == Act::Go && updates_lease && breaks {
                    broken.store(true, Ordering::SeqCst);
                    return at_break;
                }
                act
            }
        });
        let served = self.hosts[host].daemon().daemon().vfs().await.unwrap();
        self.beside = Some((served, Files::new()));
        let flushing = Arc::clone(&self.hosts[host]);
        let task = tokio::spawn(async move { flushing.flush().await });
        self.flush = Some((host, Paused { gate, task }));
        self.breaks = breaks;
        let end = if breaks {
            format!("{at_break:?}")
        } else {
            "answered".into()
        };
        self.log
            .push(format!("flush {host} sent {delay} s late, {end}"));
    }

    /// Write a file while the flush of its workspace is stopped somewhere. That needs neither the
    /// bucket nor the state of the daemon, which the flush may have locked.
    async fn edit_beside_flush(&mut self) {
        let Some((vfs, written)) = &mut self.beside else {
            return;
        };
        let name = self.random.pick(&["a", "b", "c"]);
        let directory = vfs.lookup_rel_path("ws/agent-1").unwrap();
        let may_write = |dir: &u64| vfs.access(*dir, access3::MODIFY).unwrap().0 > 0;
        let Some(directory) = directory.filter(may_write) else {
            // Only a workspace that another host has taken is closed or gone.
            let lease = self.lab.stored_lease().await.unwrap();
            let host = self.flush.as_ref().map(|(host, _)| *host).unwrap();
            let is_here = lease.holder == Some(self.hosts[host].endpoint());
            assert!(!is_here, "{host} cannot write: {}", self.history());
            return;
        };
        self.next_content += 1;
        let bytes = content(self.next_content);
        let how = CreateHow3::Unchecked(SAttr3 {
            size: Some(0),
            ..SAttr3::default()
        });
        let file = vfs.create(directory, name, how).await.unwrap();
        vfs.write(file.ino, 0, &bytes).await.unwrap();
        written.insert(name.to_owned(), bytes);
        self.tally.beside += 1;
        self.log.push(format!("writes {name} beside the flush"));
    }

    /// Give up the local extents of all flushed files, as if they had been quiet for long, and
    /// lose the cache, so that every file has to be read from the bucket.
    async fn reclaim(&mut self, host: usize) {
        let is_flushing = self.flush.as_ref().is_some_and(|(busy, _)| *busy == host);
        let vfs = match &self.beside {
            Some((vfs, _)) if is_flushing => Arc::clone(vfs),
            _ => self.hosts[host].daemon().daemon().vfs().await.unwrap(),
        };
        let reclaimed = vfs.reclaim_quiet(u64::MAX, || false).unwrap();
        remove_files(vfs.store().cache_dir());
        self.tally.reclaimed += reclaimed.files as u64;
        self.log
            .push(format!("{host} reclaims {}", reclaimed.files));
    }

    /// Let the running flush end, or cut its connection and restart its host.
    async fn end_flush(&mut self, crash: bool) {
        let Some((host, flush)) = self.flush.take() else {
            return;
        };
        flush.gate.cut.store(crash, Ordering::SeqCst);
        while !flush.task.is_finished() {
            flush.advance(1).await;
            self.assert_committed_is_complete().await;
        }
        let gate = Arc::clone(&flush.gate);
        let result = flush.finish().await;
        self.hosts[host].line.clear();
        let written = self.beside.take().map(|(_, written)| written);
        let written = written.unwrap_or_default();
        self.log.push(format!("flush {host} ended {result:?}"));
        if crash {
            Box::pin(self.restart(host)).await;
            return;
        }
        match result {
            Ok(snapshot) => {
                self.tally.confirmed += 1;
                let shown = self.files_on(host).await;
                let files = self.lab.files_of(&snapshot).await;
                let lease = self.lab.stored_lease().await.unwrap();
                let state = self.hosts[host].state().await;
                let is_clean = state == Some(WorkspaceFlushState::Clean);
                assert!(
                    is_clean || !written.is_empty(),
                    "{state:?} {}",
                    self.history()
                );
                if lease.root_snapshot == snapshot && is_clean {
                    assert_eq!(files.as_ref(), Ok(&shown), "{}", self.history());
                    self.assert_contributions_are_kept().await;
                }
                self.confirmed[host] = files.unwrap_or(shown);
                // After hydrating again its files are unmodified ones, which it carries.
                if self.random.below(2) == 0 {
                    Box::pin(self.lose_store(host)).await;
                    Box::pin(self.attach(host)).await;
                } else {
                    self.reclaim(host).await;
                }
            }
            Err(SpaceError::LeaseFenced { .. }) => {
                self.tally.fenced += 1;
                self.holds[host] = false;
                let kept = self.hosts[host].quarantined_files().await;
                let has_all = |tree: &Files| written.iter().all(|(k, v)| tree.get(k) == Some(v));
                let is_kept = written.is_empty() || kept.iter().any(has_all);
                assert!(is_kept, "{written:?} is lost: {}", self.history());
            }
            // The next flush finds out what became of this one.
            Err(SpaceError::Storage { .. }) if self.breaks => self.tally.unclear += 1,
            // It was paused for too long, or another host's late lease is in the way.
            Err(
                SpaceError::FlushIncomplete { .. }
                | SpaceError::RecordTimeRejected { .. }
                | SpaceError::Conflict { .. },
            ) => {}
            Err(err) if gate.outlasted(&err) => {}
            Err(err) => panic!("{err} after {}", self.history()),
        }
    }

    /// Nobody deletes an artifact here, so each snapshot has all that the one before it had.
    async fn assert_contributions_are_kept(&mut self) {
        if !self.contributes {
            return;
        }
        let now = self.lab.contributed().await.unwrap();
        for (path, bytes) in &self.contributed {
            assert_eq!(now.get(path), Some(bytes), "{path}: {}", self.history());
        }
        let digest = self.lab.stored_lease().await.unwrap().root_snapshot;
        let top = listing_of(self.lab.disk.as_ref(), &self.lab.seen(), &digest).await;
        self.tally.parts += top.unwrap().header.parts.len() as u64;
    }

    /// Stop the running flush somewhere, let a little time pass, and run a collection.
    async fn collect_within_flush(&mut self) {
        let Some((_, flush)) = &self.flush else {
            return;
        };
        let count = usize::try_from(5 + self.random.below(8)).unwrap();
        flush.advance(count).await;
        // The flush has six hours, and a collection may run at any moment of them.
        let wait = self.random.pick(&[100, 100, 5 * HOUR]);
        self.lab.clock.advance(wait);
        self.log.push(format!("flush does {count}, wait {wait} s"));
        self.start_collection_if_none();
        self.end_collection().await;
        self.end_flush(false).await;
    }

    async fn restart(&mut self, host: usize) {
        let files = self.files_on(host).await;
        let on = &self.hosts[host];
        let had_edits = match on.state().await {
            None | Some(WorkspaceFlushState::Clean | WorkspaceFlushState::Fenced) => false,
            Some(_) => true,
        };
        let restarted = Arc::get_mut(&mut self.hosts[host]).unwrap();
        restarted.crash().await;
        restarted.start().await;
        let on = &self.hosts[host];
        self.holds[host] = on.holds().await;
        self.log.push(format!("restart {host}"));
        self.assert_nothing_is_lost(host, had_edits, &files).await;
    }

    /// Let the host look at its lease. It gives way to another holder, also if it was idle.
    async fn heartbeat(&mut self, host: usize) {
        let files = self.files_on(host).await;
        let on = &self.hosts[host];
        let had_edits = match on.state().await {
            None | Some(WorkspaceFlushState::Clean | WorkspaceFlushState::Fenced) => false,
            Some(_) => true,
        };
        let count = on.heartbeat().await;
        self.log.push(format!("{count} heartbeats of {host}"));
        let held_before = std::mem::replace(&mut self.holds[host], on.holds().await);
        self.tally.noticed += u64::from(held_before && !self.holds[host]);
        self.assert_nothing_is_lost(host, had_edits, &files).await;
    }

    /// The host comes back without its local store, so it has to load the workspace again.
    async fn lose_store(&mut self, host: usize) {
        let restarted = Arc::get_mut(&mut self.hosts[host]).unwrap();
        restarted.crash_and_lose_the_store().await;
        restarted.start().await;
        self.holds[host] = false;
        self.log.push(format!("{host} loses its store"));
    }

    /// After a crash the workspace has the same tree, or its edits are in quarantine. Only a
    /// workspace without edits may be given up.
    async fn assert_nothing_is_lost(&mut self, host: usize, had_edits: bool, files: &Files) {
        let on = &self.hosts[host];
        let story = format!("{:?} after {}", on.state().await, self.history());
        let lease = self.lab.stored_lease().await;
        // If another host has the workspace, the snapshot that has an unchanged file may have
        // been collected. A changed file is always here.
        let may_be_gone = lease.is_some_and(|lease| lease.holder != Some(on.endpoint()));
        let confirmed = &self.confirmed[host];
        let is_whole = |tree: &Files| {
            let keeps = |name: &String, bytes| match tree.get(name) {
                Some(kept) => kept == bytes,
                None => may_be_gone && confirmed.get(name) == Some(bytes),
            };
            files.iter().all(|(name, bytes)| keeps(name, bytes))
                && tree.keys().all(|name| files.contains_key(name))
        };
        if on.holds().await {
            let left = self.files_on(host).await;
            assert!(is_whole(&left), "{left:?} is not {files:?}: {story}");
            self.tally.resumed += u64::from(had_edits);
        } else if had_edits {
            assert_eq!(on.state().await, Some(WorkspaceFlushState::Fenced));
            let kept = on.quarantined_files().await;
            assert!(
                kept.iter().any(is_whole),
                "{kept:?} lacks {files:?}: {story}"
            );
            self.tally.quarantined += 1;
        }
    }

    async fn attach(&mut self, host: usize) {
        let in_time = self.lab.lease_is_in_time().await;
        let attached = self.hosts[host].attach_again(true).await;
        self.log.push(format!("attach {host}"));
        self.holds[host] = attached == SpaceIpcResponse::Ok;
        let shown = self.files_on(host).await;
        if self.holds[host] && self.lab.committed_files().await.as_ref() == Ok(&shown) {
            self.confirmed[host] = shown;
        }
        if !self.holds[host] {
            assert!(!in_time, "{attached:?} after {}", self.history());
            self.repair().await;
        }
    }

    async fn release(&mut self, host: usize) {
        let released = self.hosts[host]
            .ipc(SpaceIpcRequest::WsRelease {
                ipc_version: IPC_VERSION_V1,
                workspace: self.lab.ws.clone(),
            })
            .await;
        self.log.push(format!("release {host} {released:?}"));
        self.holds[host] = self.hosts[host].holds().await;
    }

    fn start_collection(&mut self) {
        let gate = Gate::new();
        let holding = Arc::clone(&gate);
        let (lab, line) = (Arc::clone(&self.lab), self.lab.line());
        line.before_each(move |_| {
            let gate = Arc::clone(&holding);
            async move { gate.pass().await }
        });
        let task = tokio::spawn(async move { lab.gc_over(&line, false).await });
        self.collection = Some(Paused { gate, task });
        self.log.push("gc starts".into());
    }

    fn start_collection_if_none(&mut self) {
        if self.collection.is_none() {
            self.start_collection();
        }
    }

    async fn end_collection(&mut self) {
        if let Some(collection) = self.collection.take() {
            let gate = Arc::clone(&collection.gate);
            match collection.finish().await {
                Ok(collected) => {
                    self.tally.deleted += collected.deleted;
                    self.log.push(format!("gc deleted {}", collected.deleted));
                }
                Err(err) => {
                    // It was paused for longer than its grant lasts, or lost its lock.
                    let stopped = matches!(
                        err,
                        SpaceError::GcStopped { .. }
                            | SpaceError::GrantExpired { .. }
                            | SpaceError::Conflict { .. }
                    );
                    let stopped = stopped || gate.outlasted(&err);
                    assert!(stopped, "{err} after {}", self.history());
                    self.log.push(format!("{err}"));
                }
            }
        }
    }

    fn mark_of(&self, host: usize) -> Option<LeaseMark> {
        let state = self.hosts[host].node.state_dir();
        let auth = &self.lab.auth;
        let (name, id) = (&auth.config.space_name, auth.config.space_id);
        let marks = LeaseMarksFile::open(&state, name, id, &auth.keys).unwrap();
        marks.mark(&self.lab.ws).unwrap()
    }

    /// Repair on the host that knows the newest confirmed commit.
    async fn repair(&mut self) {
        let host = match (self.mark_of(0), self.mark_of(1)) {
            (Some(first), Some(second)) => usize::from(second.is_newer_than(&first)),
            (first, _) => usize::from(first.is_none()),
        };
        // The repair excludes collections by the lock, which the paused one has not renewed.
        self.end_collection().await;
        self.lab.clock.advance(20);
        let state = self.hosts[host].node.state_dir();
        let options = Options::default();
        let mut apply = None;
        for _ in 0..2 {
            let line = self.lab.line();
            let answer = self.lab.ask_over(&line, &state, options, apply.take());
            match answer.await {
                Ok(WorkerResponse::RecoverPlan(plan)) => {
                    assert_ne!(plan.source, PlanSource::None, "{}", self.history());
                    apply = Some(plan.confirmed());
                }
                Ok(WorkerResponse::LeaseRecovered { .. } | WorkerResponse::Ok) => break,
                other => panic!("{other:?} after {}", self.history()),
            }
        }
        self.log.push(format!("repair on {host}"));
        self.lab.clock.advance(1);
        assert!(self.lab.lease_is_in_time().await, "{}", self.history());
        self.lab.committed_files().await.unwrap();
    }

    async fn step(&mut self) {
        let host = usize::try_from(self.random.below(2)).unwrap();
        let busy = self
            .flush
            .as_ref()
            .is_some_and(|(flushing, _)| *flushing == host);
        match self.random.below(17) {
            0 | 1 => {
                let wait = self
                    .random
                    .pick(&[1, 100, 100, 5 * HOUR, 25 * HOUR, 25 * HOUR]);
                self.lab.clock.advance(wait);
                self.log.push(format!("wait {wait} s"));
            }
            2 | 3 if self.collection.is_none() => self.start_collection_if_none(),
            2..=4 => {
                let count = usize::try_from(1 + self.random.below(12)).unwrap();
                if let Some(collection) = &self.collection {
                    collection.advance(count).await;
                    self.log.push(format!("gc does {count}"));
                }
            }
            5 | 12 => {
                self.start_collection_if_none();
                self.end_collection().await;
            }
            6 | 7 if self.flush.is_some() => {
                let count = usize::try_from(1 + self.random.below(8)).unwrap();
                if let Some((_, flush)) = &self.flush {
                    flush.advance(count).await;
                    self.log.push(format!("flush does {count}"));
                }
            }
            8 if self.flush.is_some() => {
                let crash = self.random.below(4) == 0;
                self.end_flush(crash).await;
            }
            13 => self.reclaim(host).await,
            14 | 15 => self.edit_beside_flush().await,
            _ if busy => {}
            16 => self.heartbeat(host).await,
            9 if !self.holds[host] || self.random.below(3) == 0 => self.attach(host).await,
            10 if self.holds[host] && self.random.below(3) == 0 => self.release(host).await,
            11 if self.random.below(4) == 0 => self.restart(host).await,
            _ if !self.holds[host] => self.attach(host).await,
            _ => {
                self.edit(host).await;
                if self.random.below(6) == 0 {
                    self.restart(host).await;
                } else if self.flush.is_none() {
                    self.start_flush(host).await;
                }
                match self.random.below(3) {
                    0 => self.end_flush(false).await,
                    1 => self.collect_within_flush().await,
                    _ => {}
                }
            }
        }
    }

    async fn stop(mut self) -> Tally {
        self.end_flush(false).await;
        self.end_collection().await;
        self.assert_committed_is_complete().await;
        for host in self.hosts {
            Arc::into_inner(host).unwrap().stop().await;
        }
        self.tally
    }
}

/// Histories and steps of each. `KLEYA_TEST_ORDERS=<first>..<end>` tries those seeds instead.
const WORLDS: u64 = 24;
const STEPS: usize = 72;

pub(super) fn seeds(default: std::ops::Range<u64>) -> std::ops::Range<u64> {
    let Ok(given) = std::env::var("KLEYA_TEST_ORDERS") else {
        return default;
    };
    let (first, end) = given.split_once("..").unwrap();
    first.parse().unwrap()..end.parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn no_order_of_flush_gc_takeover_and_crash_breaks_a_committed_snapshot() {
    let mut running = Vec::new();
    let at_once = Arc::new(Semaphore::new(24));
    for seed in seeds(0..WORLDS) {
        let turn = Arc::clone(&at_once).acquire_owned().await.unwrap();
        running.push(tokio::spawn(async move {
            let _turn = turn;
            let mut world = World::new(seed).await;
            for _ in 0..STEPS {
                world.step().await;
                world.assert_committed_is_complete().await;
            }
            world.stop().await
        }));
    }
    let mut total = Tally::default();
    let worlds = running.len() as u64;
    for world in running {
        let tally = world.await.unwrap();
        total.deleted += tally.deleted;
        total.confirmed += tally.confirmed;
        total.fenced += tally.fenced;
        total.unclear += tally.unclear;
        total.resumed += tally.resumed;
        total.quarantined += tally.quarantined;
        total.noticed += tally.noticed;
        total.beside += tally.beside;
        total.reclaimed += tally.reclaimed;
        total.parts += tally.parts;
    }
    println!("{total:?} in {worlds} histories");
    if worlds >= WORLDS {
        let least = [
            total.deleted,
            total.confirmed,
            total.fenced,
            total.unclear,
            total.resumed,
            total.beside,
            total.reclaimed,
            // Only every other history has contributions.
            2 * total.parts,
        ];
        assert!(least.iter().all(|count| *count >= WORLDS), "{total:?}");
        assert!(total.quarantined > 0 && total.noticed > 0, "{total:?}");
    }
}

/// One event of a short history of a workspace. A flush attaches first if it has to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Flush(usize),
    /// The current holder uploads a snapshot and stops before it updates the lease.
    StoppedFlush,
    LoseSnapshot,
    LosePacklet,
    LoseLease,
    /// The lease from the start of the history is put back, with its lower epoch or time.
    OldLease,
    Collection,
}

const EVENTS: [Event; 8] = [
    Event::Flush(0),
    Event::Flush(1),
    Event::StoppedFlush,
    Event::LoseSnapshot,
    Event::LosePacklet,
    Event::LoseLease,
    Event::OldLease,
    Event::Collection,
];
/// Events of the longest histories, with and without a first flush.
const HISTORY_LENS: [(bool, usize); 2] = [(true, 3), (false, 2)];

/// A bucket and the marks of two hosts, whose flushes are written by hand to make them fast.
struct Short {
    lab: Arc<Lab>,
    hosts: [TempDir; 2],
    marks: [Option<LeaseMark>; 2],
    holder: usize,
    first_lease: (ObjectMeta, Vec<u8>),
    flushes: u64,
    history: Vec<Event>,
}

/// Everything in [`Short`] that an event changes.
type Saved = (Vec<(ObjectMeta, Vec<u8>)>, [Option<LeaseMark>; 2], usize);

impl Short {
    /// A workspace that host 0 has attached and, if `flushed`, flushed once.
    async fn new(flushed: bool) -> Self {
        let lab = Lab::new(0xE1).await;
        let nothing = ObjectMeta {
            key: String::new(),
            etag: String::new(),
            size: 0,
            stored_at_unix: 0,
        };
        let mut short = Self {
            lab,
            hosts: [super::super::short_tmp(), super::super::short_tmp()],
            marks: [None; 2],
            holder: 0,
            first_lease: (nothing, Vec::new()),
            flushes: 0,
            history: Vec::new(),
        };
        short.put_lease(0, 1, empty_workspace_digest()).await;
        if flushed {
            short.flush(0).await;
        }
        let key = short.lab.lease_key(&short.lab.ws);
        let backup = short.lab.backup().await;
        let lease = backup.into_iter().find(|(meta, _)| meta.key == key);
        short.first_lease = lease.unwrap();
        short
    }

    async fn put_lease(&mut self, host: usize, epoch: u64, snapshot: Blake3Digest) {
        let (lab, member) = (
            &self.lab,
            IrohEndpointId::from_bytes([u8::try_from(host).unwrap() + 1; 32]),
        );
        lab.clock.advance(1);
        let lease = sign_workspace_lease(
            &lab.auth.root,
            lab.auth.config.space_id,
            lab.ws.clone(),
            Some(member),
            Some(lab.auth.root.public_key().clone()),
            epoch,
            LeaseMode::Strict,
            VcsMode::Git,
            snapshot,
            lab.clock.now_unix(),
            None,
        )
        .unwrap();
        let (key, any) = (lab.lease_key(&lab.ws), PutCondition::Unconditional);
        let (disk, keys) = (lab.disk.as_ref(), &lab.auth.keys);
        put_sealed(disk, keys, &key, LEASE_AAD, &lease, any)
            .await
            .unwrap();
        self.holder = host;
        self.marks[host] = Some(LeaseMark::of(&lease));
        self.save_marks(host);
    }

    fn save_marks(&self, host: usize) {
        let state = self.hosts[host].path();
        let _ = std::fs::create_dir(state.join("alpha"));
        let _ = std::fs::remove_file(state.join("alpha/lease-marks.json"));
        let auth = &self.lab.auth;
        let (name, id) = (&auth.config.space_name, auth.config.space_id);
        let marks = LeaseMarksFile::open(state, name, id, &auth.keys).unwrap();
        if let Some(mark) = self.marks[host] {
            marks.save(&self.lab.ws, mark).unwrap();
        }
    }

    async fn upload(&mut self, epoch: u64) -> Blake3Digest {
        self.flushes += 1;
        self.lab.clock.advance(1);
        let bytes = content(self.flushes);
        let files = [("file.bin", &*bytes)];
        self.lab.put_snapshot(&self.lab.draft(epoch, &files)).await
    }

    /// Lease that `host` would accept, as its daemon checks it before it attaches or flushes.
    async fn acceptable_on(&self, host: usize) -> Option<WorkspaceLease> {
        let lease = self.lab.stored_lease().await?;
        let passes = self.marks[host].is_none_or(|mark| LeaseMark::of(&lease).passes(&mark));
        passes.then_some(lease)
    }

    async fn flush(&mut self, host: usize) {
        let Some(lease) = self.acceptable_on(host).await else {
            return;
        };
        let mut epoch = lease.epoch;
        if self.holder != host || lease.holder.is_none() {
            // A host cannot attach what it cannot hydrate.
            if self.lab.committed_files().await.is_err() {
                return;
            }
            epoch += 1;
        }
        let snapshot = self.upload(epoch).await;
        self.put_lease(host, epoch, snapshot).await;
    }

    async fn apply(&mut self, event: Event) {
        self.history.push(event);
        let lease = self.lab.stored_lease().await;
        match event {
            Event::Flush(host) => self.flush(host).await,
            Event::StoppedFlush => {
                if let Some(lease) = self.acceptable_on(self.holder).await {
                    self.upload(lease.epoch).await;
                }
            }
            Event::LoseSnapshot => {
                if let Some(lease) = lease {
                    let key = s3_keys::snapshot(&lease.root_snapshot);
                    self.lab.delete(&key).await;
                }
            }
            Event::LosePacklet => {
                if let Ok(files) = self.lab.committed_files().await {
                    for bytes in files.values() {
                        let key = self.lab.packlet_with(bytes).await;
                        self.lab.delete(&key).await;
                    }
                }
            }
            Event::LoseLease => self.lab.delete(&self.lab.lease_key(&self.lab.ws)).await,
            Event::OldLease => {
                let (meta, bytes) = &self.first_lease;
                self.lab.put_back(meta, bytes).await;
            }
            Event::Collection => {
                self.lab.clock.advance(2 * DAY);
                match self.lab.gc().await {
                    Ok(_) | Err(SpaceError::GcStopped { .. }) => {}
                    Err(err) => panic!("{err} after {:?}", self.history),
                }
            }
        }
    }

    async fn save(&self) -> Saved {
        (self.lab.backup().await, self.marks, self.holder)
    }

    async fn go_back_to(&mut self, saved: &Saved) {
        self.lab.restore(&saved.0).await;
        (self.marks, self.holder) = (saved.1, saved.2);
        self.save_marks(0);
        self.save_marks(1);
    }

    /// The newest complete snapshot that a repair may use.
    async fn newest_complete(&self) -> Option<Blake3Digest> {
        let mut newest = None;
        let longest = FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS;
        for (meta, bytes) in self.lab.backup().await {
            if !meta.key.starts_with("snapshots/") {
                continue;
            }
            let digest = Blake3Digest::hash(&bytes);
            let header = decode_snapshot(&self.lab.auth.keys, &bytes).unwrap().header;
            assert!(meta.stored_at_unix <= header.created_at + longest);
            if header.is_part {
                continue;
            }
            if self.lab.files_of(&digest).await.is_ok() {
                newest = newest.max(Some((header.epoch, header.created_at, digest)));
            }
        }
        newest.map(|(_, _, digest)| digest)
    }

    async fn passes_everywhere(&self) -> bool {
        let Some(lease) = self.lab.stored_lease().await else {
            return false;
        };
        let mark = LeaseMark::of(&lease);
        let mut marks = self.marks.iter().flatten();
        marks.all(|known| mark.passes(known)) && self.lab.committed_files().await.is_ok()
    }

    /// Repair on the operator's machine, or on host 0, following every hint that is printed.
    async fn repair(&self, on_host: bool) {
        let state = if on_host {
            self.hosts[0].path()
        } else {
            self.lab.operator.path()
        };
        let case = format!("{:?}, on host: {on_host}", self.history);
        let passed = self.passes_everywhere().await;
        let before = self.lab.stored_lease().await;
        let newest = self.newest_complete().await;
        let latest = self.marks.iter().flatten().copied();
        let latest = latest.reduce(|a, b| if b.is_newer_than(&a) { b } else { a });
        let mut options = Options::default();
        for _ in 0..6 {
            let line = self.lab.line();
            match self.lab.ask_over(&line, state, options, None).await {
                Ok(WorkerResponse::Ok) => {}
                Ok(WorkerResponse::RecoverPlan(plan)) => {
                    assert!(!passed, "a good lease is replaced: {case}");
                    if plan.base_snapshot != newest {
                        let named = plan.newer.as_ref().map(|newer| newer.snapshot);
                        let has_base = plan.base_snapshot.is_some();
                        assert_eq!(named, newest.filter(|_| has_base), "{case}");
                    }
                    if plan.source == PlanSource::None {
                        assert_eq!(newest, None, "{case}");
                        return;
                    }
                    if let Some(newer) = plan.newer {
                        options.mark = Some(newer.mark);
                        continue;
                    }
                    let apply = Some(plan.confirmed());
                    let done = self.lab.ask_over(&line, state, options, apply).await;
                    self.lab.clock.advance(1);
                    into_recovered(done.unwrap());
                }
                // This machine knows nothing, so it needs the mark of a host that does.
                Err(err) if error_code(&err) == SpaceIpcErrorCode::Invalid => {
                    assert!(options.mark.is_none() && latest.is_some(), "{err}: {case}");
                    options.mark = latest;
                    continue;
                }
                other => panic!("{other:?}: {case}"),
            }
            if self.passes_everywhere().await {
                if passed {
                    assert_eq!(self.lab.stored_lease().await, before, "{case}");
                }
                return;
            }
            // The host that knows better refuses the lease and prints its mark.
            options.mark = latest;
        }
        panic!("the repair does not end: {case}");
    }
}

/// Repair after every history that starts with `first`.
async fn repair_after_all((flushed, longest): (bool, usize), first: Event) {
    let mut short = Short::new(flushed).await;
    short.apply(first).await;
    let mut open = vec![(short.history.clone(), short.save().await)];
    while let Some((history, saved)) = open.pop() {
        for on_host in [false, true] {
            short.go_back_to(&saved).await;
            short.history.clone_from(&history);
            short.repair(on_host).await;
        }
        if history.len() == longest {
            continue;
        }
        for event in EVENTS {
            short.go_back_to(&saved).await;
            short.history.clone_from(&history);
            short.apply(event).await;
            open.push((short.history.clone(), short.save().await));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_short_history_ends_with_a_lease_that_all_hosts_accept() {
    let mut running = Vec::new();
    for start in HISTORY_LENS {
        for first in EVENTS {
            running.push(tokio::spawn(repair_after_all(start, first)));
        }
    }
    for histories in running {
        histories.await.unwrap();
    }
}

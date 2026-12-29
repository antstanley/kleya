//! Flushes that nobody asks for. Time stands still unless every task waits, so the tests know
//! exactly when each flush is due.

use super::*;
use crate::nfs_client::{
    kernel::can_mount,
    volume::{fill, Volume},
};
use space_core::limits::{
    FLUSH_DELAY_MAX_SECONDS, FLUSH_INTERVAL_MIN_SECONDS, FLUSH_RETRY_MAX_SECONDS,
    INLINE_FILE_BYTES_MAX, RECLAIM_QUIET_SECONDS, SNAPSHOT_DEBOUNCE_MS,
};
use space_daemon::limits::{BACKGROUND_FLUSHES_MAX, FLUSH_STOP_TIMEOUT};
use space_nfs::limits::{STORE_RECORDS_BYTES, STORE_RESERVE_FILE_BYTES, STORE_SYNC_DELAY_MS};
use std::{
    io::Write,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::{
    sync::Semaphore,
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};
use tokio_util::sync::{CancellationToken, DropGuard};

const FILE: &str = "agent-1/file.bin";
const DEBOUNCE: Duration = Duration::from_millis(SNAPSHOT_DEBOUNCE_MS);
/// Not quite long enough for a flush.
const NEARLY_QUIET: Duration = Duration::from_millis(SNAPSHOT_DEBOUNCE_MS - 100);
const INTERVAL_MIN: Duration = Duration::from_secs(FLUSH_INTERVAL_MIN_SECONDS);
const DELAY_MAX: Duration = Duration::from_secs(FLUSH_DELAY_MAX_SECONDS);
const SECOND: Duration = Duration::from_secs(1);
/// What the work of a flush may take of the time of a test, in which nothing is ever slow.
const WORK: Duration = Duration::from_millis(500);

/// A host that holds the workspace of the lab and flushes in the background.
struct Flushing {
    lab: Arc<Lab>,
    host: Host,
    task: JoinHandle<()>,
    stop: DropGuard,
}

impl Flushing {
    async fn new(seed: u8) -> Self {
        let lab = Lab::new(seed).await;
        let host = lab.host().await;
        host.hold(false).await;
        // Everything that needs a socket is done.
        tokio::time::pause();
        Self::on(lab, host)
    }

    fn on(lab: Arc<Lab>, host: Host) -> Self {
        let stop = CancellationToken::new();
        let daemon = Arc::clone(host.daemon().daemon());
        let task = tokio::spawn(daemon.flush_in_background(stop.clone()));
        Self {
            lab,
            host,
            task,
            stop: stop.drop_guard(),
        }
    }

    /// Wait until the workspace of the lab has nothing to store. Returns when that was.
    async fn until_clean(&self) -> Instant {
        let clean = async {
            while self.host.state().await != Some(WorkspaceFlushState::Clean) {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(3_600), clean).await.unwrap();
        Instant::now()
    }

    /// This host looks for other hosts and for changes of the access record, whatever it holds.
    fn assert_only_polls(&self) {
        let is_poll =
            |request: &Request| request.op == Op::Access || request.is(Op::List, "peers/");
        let mut asked = self.host.line.requests();
        asked.retain(|request| !is_poll(request));
        assert_eq!(asked, []);
    }

    async fn committed(&self) -> Files {
        self.lab.committed_files().await.unwrap()
    }

    async fn end(self) {
        assert!(!self.task.is_finished());
        drop(self.stop);
        self.task.await.unwrap();
        tokio::time::resume();
        self.host.line.clear();
        self.host.stop().await;
    }
}

fn only(bytes: &[u8]) -> Files {
    files(&[("file.bin", bytes)])
}

async fn flush_asked(host: &Host) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::WsFlush {
        ipc_version: IPC_VERSION_V1,
        workspace: host.lab.ws.clone(),
    };
    host.ipc(request).await
}

/// Hold back every upload to `prefix` until permits are added. Counts those that have begun.
fn hold_uploads(line: &Line, prefix: &'static str) -> (Arc<Semaphore>, Arc<AtomicUsize>) {
    let (gate, begun) = (Arc::new(Semaphore::new(0)), Arc::new(AtomicUsize::new(0)));
    let (holding, counting) = (Arc::clone(&gate), Arc::clone(&begun));
    line.before_each(move |request| {
        let waits = request.is(Op::Put, prefix);
        counting.fetch_add(usize::from(waits), Ordering::SeqCst);
        let gate = Arc::clone(&holding);
        async move {
            if waits {
                gate.acquire().await.unwrap().forget();
            }
            Act::Go
        }
    });
    (gate, begun)
}

async fn until_begun(begun: &AtomicUsize, count: usize) {
    while begun.load(Ordering::SeqCst) < count {
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn edits_are_stored_once_they_are_quiet_and_then_nothing_is_asked_for() {
    let on = Flushing::new(0xF0).await;
    let began = Instant::now();
    on.host.write(FILE, &content(1)).await;
    sleep(NEARLY_QUIET).await;
    on.host.write(FILE, &content(2)).await;
    let last = Instant::now();
    sleep(NEARLY_QUIET).await;
    assert_eq!(on.lab.keys("snapshots/").await.len(), 0);
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Pending));
    let clean = on.until_clean().await;
    assert!(clean >= last + DEBOUNCE && clean < last + DEBOUNCE + WORK);
    assert_eq!(on.committed().await, only(&content(2)));

    // Later edits wait for the gap, too, which begins with the last flush.
    on.host.write(FILE, &content(3)).await;
    let clean = on.until_clean().await;
    let due = last + DEBOUNCE + INTERVAL_MIN;
    assert!(clean >= due && clean < due + WORK, "{:?}", clean - began);
    assert_eq!(on.committed().await, only(&content(3)));

    on.host.line.clear();
    sleep(Duration::from_secs(3_600)).await;
    on.assert_only_polls();
    on.end().await;
}

#[tokio::test]
async fn a_workspace_that_is_never_quiet_is_stored_all_the_same() {
    let on = Flushing::new(0xF1).await;
    let commits = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&commits);
    on.host.line.before_each(move |request| {
        if request.is(Op::Put, "leases/") {
            noted.lock().unwrap().push(Instant::now());
        }
        async { Act::Go }
    });
    let began = Instant::now();
    while began.elapsed() < 4 * DELAY_MAX {
        on.host.write(FILE, &content(1)).await;
        sleep(DEBOUNCE / 2).await;
    }
    let commits = commits.lock().unwrap().clone();
    assert!(commits.len() >= 3, "{}", commits.len());
    let mut before = began;
    for commit in commits {
        let gap = commit - before;
        assert!(
            gap + WORK >= DELAY_MAX && gap < DELAY_MAX + 2 * WORK,
            "{gap:?}"
        );
        before = commit;
    }
    on.end().await;
}

/// A tree that is the same as before needs no request that stores anything.
#[tokio::test]
async fn a_tree_that_is_as_it_was_is_not_stored_again() {
    let on = Flushing::new(0xF2).await;
    on.host.write(FILE, &content(1)).await;
    on.until_clean().await;
    let lease = on.lab.stored_lease().await.unwrap();
    let vfs = on.host.daemon().daemon().vfs().await.unwrap();
    let file = on.host.find(FILE).await.unwrap();
    on.host.line.clear();
    for mode in [0o600, 0o644] {
        let mode = Some(mode);
        let attributes = SAttr3 {
            mode,
            ..SAttr3::default()
        };
        vfs.setattr(file, attributes, None).await.unwrap();
    }
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Pending));
    on.until_clean().await;
    assert_eq!(on.host.line.count(Op::Put, ""), 0);

    // The same content again needs a snapshot for its time, and no packlet.
    on.host.write(FILE, &content(1)).await;
    on.until_clean().await;
    assert_eq!(on.host.line.count(Op::Put, "packlets/"), 0);
    assert_eq!(on.host.line.count(Op::Put, "snapshots/"), SNAPSHOT_OBJECTS);
    assert_ne!(on.lab.stored_lease().await.unwrap(), lease);
    on.end().await;
}

#[tokio::test]
async fn a_new_lease_mode_is_recorded_without_a_new_snapshot() {
    let on = Flushing::new(0xF3).await;
    on.host.write(FILE, &content(1)).await;
    on.until_clean().await;
    let before = on.lab.stored_lease().await.unwrap();
    on.host.line.clear();
    let attach = SpaceIpcRequest::WsAttach {
        ipc_version: IPC_VERSION_V1,
        workspace: on.lab.ws.clone(),
        mode: Some(LeaseMode::Strict),
        takeover: false,
    };
    assert_eq!(on.host.ipc(attach).await, SpaceIpcResponse::Ok);
    sleep(2 * INTERVAL_MIN).await;
    let after = on.lab.stored_lease().await.unwrap();
    assert_eq!(
        (before.mode, after.mode),
        (LeaseMode::Optimistic, LeaseMode::Strict)
    );
    assert_eq!(after.root_snapshot, before.root_snapshot);
    assert_eq!(on.host.line.count(Op::Put, "snapshots/"), 0);
    assert_eq!(on.host.line.count(Op::Put, "leases/"), 1);
    on.end().await;
}

/// Everything that is logged on the thread of a test.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    fn on_this_thread(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    fn count(&self, text: &str) -> usize {
        let bytes = self.0.lock().unwrap();
        String::from_utf8_lossy(&bytes).matches(text).count()
    }
}

#[tokio::test]
async fn a_dead_network_is_tried_less_and_less_often_and_uploads_are_used_again() {
    let logged = Logged::default();
    let _logging = logged.on_this_thread();
    let on = Flushing::new(0xF4).await;
    let dead = Arc::new(AtomicBool::new(true));
    let is_dead = Arc::clone(&dead);
    on.host.line.before_each(move |request| {
        let fails = is_dead.load(Ordering::SeqCst) && request.is(Op::Put, "snapshots/");
        async move {
            if fails {
                Act::Fail
            } else {
                Act::Go
            }
        }
    });
    on.host.write(FILE, &content(1)).await;
    sleep(DEBOUNCE + WORK).await;
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Failing));
    sleep(Duration::from_secs(600)).await;
    let tried = on.host.line.count(Op::Put, "snapshots/");
    // After 1, 2, 4, 8, 16 and 32 seconds, and then each minute.
    let expected = 7 + (600 - 63) / usize::try_from(FLUSH_RETRY_MAX_SECONDS).unwrap();
    assert!(tried.abs_diff(expected) <= 1, "{tried} attempts");
    assert_eq!(on.host.line.count(Op::Put, "packlets/"), 1);
    assert_eq!(logged.count("workspace not flushed"), 1);
    // Edits go on meanwhile, and do not make it try more often.
    on.host.write("agent-1/more.bin", &content(2)).await;
    sleep(Duration::from_secs(FLUSH_RETRY_MAX_SECONDS)).await;
    assert!(on.host.line.count(Op::Put, "snapshots/") <= tried + 1);

    // Somebody who asks does not wait, and learns why.
    let reason = io_error(flush_asked(&on.host).await);
    assert!(reason.contains("connection cut"), "{reason}");
    dead.store(false, Ordering::SeqCst);
    assert_eq!(flush_asked(&on.host).await, SpaceIpcResponse::Ok);
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Clean));
    let expected = files(&[("file.bin", &content(1)), ("more.bin", &content(2))]);
    assert_eq!(on.committed().await, expected);
    assert_eq!(on.host.line.count(Op::Put, "packlets/"), 2);
    assert_eq!(logged.count("the workspace is flushed again"), 1);
    on.end().await;
}

#[tokio::test]
async fn work_goes_on_during_a_flush_and_whoever_asks_waits_for_his_edits() {
    let on = Flushing::new(0xF5).await;
    on.host.write(FILE, &content(1)).await;
    let (gate, begun) = hold_uploads(&on.host.line, "packlets/");
    until_begun(&begun, 1).await;
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Flushing));
    // The snapshot has the old content of both files.
    on.host.write(FILE, &content(2)).await;
    on.host.write("agent-1/new.bin", &content(3)).await;
    assert_eq!(on.host.read(FILE).await, Some(content(2)));
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Flushing));

    let mut asked = Box::pin(flush_asked(&on.host));
    assert!(timeout(60 * SECOND, asked.as_mut()).await.is_err());
    gate.add_permits(1);
    assert!(timeout(60 * SECOND, asked.as_mut()).await.is_err());
    assert_eq!(on.committed().await, only(&content(1)));
    gate.add_permits(10);
    assert_eq!(asked.await, SpaceIpcResponse::Ok);
    let both = files(&[("file.bin", &content(2)), ("new.bin", &content(3))]);
    assert_eq!(on.committed().await, both);
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Clean));
    on.end().await;
}

#[tokio::test]
async fn a_request_that_ends_early_does_not_end_the_flush() {
    let on = Flushing::new(0xF6).await;
    on.host.write(FILE, &content(1)).await;
    let (gate, begun) = hold_uploads(&on.host.line, "packlets/");
    until_begun(&begun, 1).await;
    let early = timeout(SECOND, flush_asked(&on.host)).await;
    assert!(early.is_err());
    gate.add_permits(1);
    on.until_clean().await;
    assert_eq!(on.committed().await, only(&content(1)));
    on.end().await;
}

#[tokio::test]
async fn workspaces_are_flushed_side_by_side_and_a_slow_one_holds_up_no_other() {
    let on = Flushing::new(0xF7).await;
    let count = 2 * BACKGROUND_FLUSHES_MAX;
    let names: Vec<WorkspaceName> = (0..count)
        .map(|n| WorkspaceName::new(format!("side-{n}")).unwrap())
        .collect();
    for name in &names {
        assert_eq!(on.host.attach(name, false).await, SpaceIpcResponse::Ok);
    }
    // Attaching writes a lease of its own, so begin only now.
    sleep(INTERVAL_MIN).await;
    let (gate, begun) = hold_uploads(&on.host.line, "packlets/");
    for (seed, name) in (0..).zip(&names) {
        on.host.write(&format!("{name}/file"), &content(seed)).await;
    }
    until_begun(&begun, BACKGROUND_FLUSHES_MAX).await;
    sleep(60 * SECOND).await;
    assert_eq!(begun.load(Ordering::SeqCst), BACKGROUND_FLUSHES_MAX);
    // Each permit ends one flush and lets the next begin, while the others hang.
    for done in 1..=BACKGROUND_FLUSHES_MAX {
        gate.add_permits(1);
        until_begun(&begun, BACKGROUND_FLUSHES_MAX + done).await;
    }
    gate.add_permits(count);
    sleep(60 * SECOND).await;
    let ipc_version = IPC_VERSION_V1;
    let answer = on.host.ipc(SpaceIpcRequest::Status { ipc_version }).await;
    let SpaceIpcResponse::Status { durability, .. } = answer else {
        panic!("expected a status, got {answer:?}");
    };
    for status in durability.unwrap().workspaces {
        assert_eq!(status.state, WorkspaceFlushState::Clean, "{status:?}");
    }
    assert_eq!(begun.load(Ordering::SeqCst), count);
    on.end().await;
}

#[tokio::test]
async fn a_release_and_an_unmount_wait_for_a_running_flush_and_for_no_gap() {
    for (seed, unmounts) in [(0xF8, false), (0xF9, true)] {
        let on = Flushing::new(seed).await;
        let slow = AtomicBool::new(true);
        on.host.line.before_each(move |request| {
            let is_slow = request.is(Op::Put, "snapshots/") && slow.swap(false, Ordering::SeqCst);
            async move {
                if is_slow {
                    Act::AnswerAfter(100)
                } else {
                    Act::Go
                }
            }
        });
        on.host.write(FILE, &content(1)).await;
        on.until_clean().await;
        // The next background flush is due 300 seconds after the last one began.
        on.host.write(FILE, &content(2)).await;
        sleep(150 * SECOND).await;
        assert_eq!(on.committed().await, only(&content(1)));
        let asked = Instant::now();
        let leave = async || {
            if unmounts {
                let ended = on.host.unmount().await;
                assert_eq!(ended, crate::unmounted_clean());
            } else {
                let release = SpaceIpcRequest::WsRelease {
                    ipc_version: IPC_VERSION_V1,
                    workspace: on.lab.ws.clone(),
                };
                assert_eq!(on.host.ipc(release).await, SpaceIpcResponse::Ok);
            }
        };
        leave().await;
        assert!(asked.elapsed() < 10 * SECOND, "{:?}", asked.elapsed());
        assert_eq!(on.committed().await, only(&content(2)));
        assert_eq!(on.lab.stored_lease().await.unwrap().holder, None);
        on.end().await;
    }
}

/// The release would miss an edit that is made while its snapshot is uploaded, and the next attach
/// replaces the tree.
#[tokio::test]
async fn nothing_lets_programs_edit_a_workspace_that_is_being_released() {
    let on = Flushing::new(0xEC).await;
    on.host.write(FILE, &content(1)).await;
    on.until_clean().await;
    on.host.write(FILE, &content(2)).await;
    let (gate, begun) = hold_uploads(&on.host.line, "snapshots/");
    let mut release = Box::pin(on.host.ipc(SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: on.lab.ws.clone(),
    }));
    tokio::select! {
        ended = release.as_mut() => panic!("{ended:?}"),
        () = until_begun(&begun, 1) => {}
    }
    assert!(on.host.is_read_only().await);
    assert_eq!(on.host.deliver_grant().await, SpaceIpcResponse::Ok);
    assert!(on.host.is_read_only().await);
    let mut attach = Box::pin(on.host.attach(&on.lab.ws, false));
    assert!(timeout(60 * SECOND, attach.as_mut()).await.is_err());
    assert!(on.host.is_read_only().await);

    gate.add_permits(10);
    assert_eq!(release.await, SpaceIpcResponse::Ok);
    assert_eq!(on.committed().await, only(&content(2)));
    // It has waited for the release, and attaches the workspace again.
    assert_eq!(attach.await, SpaceIpcResponse::Ok);
    assert!(!on.host.is_read_only().await);
    on.host.write(FILE, &content(3)).await;
    on.until_clean().await;
    assert_eq!(on.committed().await, only(&content(3)));
    on.end().await;
}

/// The old one may have been why the flushes failed.
#[tokio::test]
async fn a_new_grant_ends_the_wait_after_failures() {
    let on = Flushing::new(0xED).await;
    let dead = Arc::new(AtomicBool::new(true));
    let is_dead = Arc::clone(&dead);
    on.host.line.before_each(move |request| {
        let fails = is_dead.load(Ordering::SeqCst) && request.is(Op::Put, "snapshots/");
        async move {
            if fails {
                Act::Fail
            } else {
                Act::Go
            }
        }
    });
    on.host.write(FILE, &content(1)).await;
    let tried = async || on.host.line.count(Op::Put, "snapshots/");
    // Until it waits for a minute, which has just begun.
    while tried().await < 8 {
        sleep(Duration::from_millis(100)).await;
    }
    dead.store(false, Ordering::SeqCst);
    sleep(10 * SECOND).await;
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Failing));
    let began = Instant::now();
    assert_eq!(on.host.deliver_grant().await, SpaceIpcResponse::Ok);
    assert!(on.until_clean().await < began + SECOND);
    assert_eq!(on.committed().await, only(&content(1)));
    on.end().await;
}

#[tokio::test]
async fn an_unmount_during_a_flush_stores_what_was_written_since() {
    let on = Flushing::new(0xFA).await;
    on.host.write(FILE, &content(1)).await;
    let (gate, begun) = hold_uploads(&on.host.line, "packlets/");
    until_begun(&begun, 1).await;
    on.host.write(FILE, &content(2)).await;
    let mut unmount = Box::pin(on.host.unmount());
    assert!(timeout(60 * SECOND, unmount.as_mut()).await.is_err());
    gate.add_permits(10);
    assert_eq!(unmount.await, crate::unmounted_clean());
    assert_eq!(on.committed().await, only(&content(2)));
    on.end().await;
}

/// The teardown waits until everything that has keys has ended.
#[tokio::test]
async fn an_offline_unmount_and_the_end_of_a_grant_stop_a_flush_at_once() {
    for (seed, expires) in [(0xFB, false), (0xFC, true)] {
        let on = Flushing::new(seed).await;
        on.host.write(FILE, &content(1)).await;
        let (_gate, begun) = hold_uploads(&on.host.line, "packlets/");
        until_begun(&begun, 1).await;
        let daemon = on.host.daemon().daemon();
        let store = daemon.local_store().await.unwrap();
        let asked = Instant::now();
        if expires {
            on.lab.clock.advance(401 * DAY);
            daemon.evict_ended_grant_if_needed().await;
            assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Suspended));
        } else {
            let answer = on.host.ipc(SpaceIpcRequest::Unmount {
                ipc_version: IPC_VERSION_V1,
                force: false,
                offline: true,
                discard: false,
            });
            let answer = answer.await;
            let SpaceIpcResponse::Unmounted { store_retained, .. } = answer else {
                panic!("not unmounted: {answer:?}");
            };
            assert!(store_retained);
        }
        assert!(
            asked.elapsed() < FLUSH_STOP_TIMEOUT / 2,
            "{:?}",
            asked.elapsed()
        );
        assert!(store.is_locked() && !daemon.has_live_subkeys().await);
        on.host.line.clear();
        sleep(60 * SECOND).await;
        assert_eq!(on.host.line.count(Op::Put, ""), 0, "nothing goes on");
        assert_eq!(on.lab.keys("packlets/").await.len(), 0);

        if expires {
            assert_eq!(on.host.deliver_grant().await, SpaceIpcResponse::Ok);
            on.until_clean().await;
            assert_eq!(on.committed().await, only(&content(1)));
        }
        on.end().await;
    }
}

#[tokio::test]
async fn a_restarted_daemon_stores_the_edits_of_the_last_one() {
    let mut on = Flushing::new(0xFD).await;
    tokio::time::resume();
    on.host.write(FILE, &content(1)).await;
    let stop = std::mem::replace(&mut on.stop, CancellationToken::new().drop_guard());
    drop(stop);
    on.host.crash().await;
    assert_eq!(on.lab.keys("snapshots/").await.len(), 0);
    on.host.start().await;
    tokio::time::pause();
    let on = Flushing::on(on.lab, on.host);
    on.until_clean().await;
    assert_eq!(on.committed().await, only(&content(1)));
    on.end().await;
}

/// Another host finds nothing to do, and one that has lost the workspace keeps its edits and
/// makes no more requests for it.
#[tokio::test]
async fn a_workspace_that_was_taken_is_fenced_by_the_next_flush_and_then_left_alone() {
    let lab = Lab::new(0xFE).await;
    let (first, second) = (lab.host().await, lab.host().await);
    first.hold(false).await;
    first.write(FILE, &content(1)).await;
    first.flush().await.unwrap();
    second.hold(true).await;
    second.write(FILE, &content(2)).await;
    second.flush().await.unwrap();
    first.write(FILE, &content(3)).await;
    tokio::time::pause();
    let on = Flushing::on(lab, first);
    sleep(60 * SECOND).await;
    assert_eq!(on.host.state().await, Some(WorkspaceFlushState::Fenced));
    assert_eq!(on.host.quarantined_files().await, [only(&content(3))]);
    assert_eq!(on.committed().await, only(&content(2)));
    on.host.line.clear();
    sleep(Duration::from_secs(3_600)).await;
    on.assert_only_polls();
    on.end().await;
    second.stop().await;
}

/// Files that a flush has stored become remote ones after a while. They are the same for every
/// program and for the next flush.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaimed_files_read_the_same_and_stay_in_the_next_snapshots() {
    let lab = Lab::new(0xE8).await;
    let mut host = lab.host().await;
    host.hold(false).await;
    let small = vec![7; INLINE_FILE_BYTES_MAX];
    let entries = [
        ("file.bin", content(1)),
        ("small", small),
        ("edited", content(3)),
    ];
    for (name, bytes) in &entries {
        host.write(&format!("agent-1/{name}"), bytes).await;
    }
    let mut expected: Files = entries.map(|(name, bytes)| (name.to_owned(), bytes)).into();
    host.flush().await.unwrap();
    host.write("agent-1/edited", &content(4)).await;
    expected.insert("edited".into(), content(4));
    let reclaim = async |host: &Host| {
        let vfs = host.daemon().daemon().vfs().await.unwrap();
        let later = (RECLAIM_QUIET_SECONDS + 60) * 1_000_000_000;
        let now_ns = vfs.store().next_monotonic_ns();
        assert_eq!(vfs.reclaim_quiet(now_ns, || false).unwrap().files, 0);
        vfs.reclaim_quiet(now_ns + later, || false).unwrap().files
    };
    assert_eq!(reclaim(&host).await, 2);
    for (name, bytes) in &expected {
        let read = host.read(&format!("agent-1/{name}")).await;
        assert_eq!(read.as_ref(), Some(bytes), "{name}");
    }
    host.line.clear();
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await.unwrap(), expected);
    assert_eq!(host.line.count(Op::Put, "packlets/"), 1);

    assert_eq!(reclaim(&host).await, 1);
    host.crash().await;
    host.start().await;
    host.hold(false).await;
    for (name, bytes) in &expected {
        let read = host.read(&format!("agent-1/{name}")).await;
        assert_eq!(read.as_ref(), Some(bytes), "{name}");
    }
    host.stop().await;
}

/// A snapshot has small files in its listing, and refers to all others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_files_up_to_the_limit_are_in_the_listing() {
    let lab = Lab::new(0xE9).await;
    let host = lab.host().await;
    host.hold(false).await;
    let limit = INLINE_FILE_BYTES_MAX;
    let mut expected = Files::new();
    for len in [0, limit - 1, limit, limit + 1] {
        let (name, bytes) = (format!("file-{len:04}"), vec![9; len]);
        host.write(&format!("agent-1/{name}"), &bytes).await;
        expected.insert(name, bytes);
    }
    let digest = host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await.unwrap(), expected);
    let (disk, keys) = (lab.disk.as_ref(), lab.seen());
    let top = listing_of(disk, &keys, &digest).await.unwrap();
    let files = listing_of(disk, &keys, &top.header.files_part.unwrap()).await;
    let files = files.unwrap();
    let entries = &files.directories[&top.header.root_tree];
    let inline: Vec<bool> = entries
        .iter()
        .map(|entry| matches!(entry.payload, InodePayload::Inline { .. }))
        .collect();
    assert_eq!(inline, [true, true, true, false]);
    assert!(matches!(
        entries[3].payload,
        InodePayload::SingleChunk { .. }
    ));
    host.stop().await;
}

/// The size of a file, or 0 if there is none.
fn size_of(path: &Path) -> u64 {
    path.metadata().map_or(0, |found| found.len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_stores_its_edits_although_the_volume_is_full() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let lab = Lab::new(0xEA).await;
    let mut host = lab.idle_host().await;
    std::os::unix::fs::symlink(volume.path(), host.node.state_dir()).unwrap();
    host.start().await;
    host.hold(false).await;
    let mut expected = Files::new();
    for seed in 0..200 {
        let name = format!("file-{seed:03}");
        host.write(&format!("agent-1/{name}"), &content(seed)).await;
        expected.insert(name, content(seed));
    }
    // The store has set some space aside, and another program takes all the rest.
    let reserve = host.node.store_dir().join("reserve");
    let waited = async {
        while size_of(&reserve) < STORE_RESERVE_FILE_BYTES {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(60), waited).await.unwrap();
    // It takes its time, and what the store does by itself meanwhile must not use up its space.
    let other = std::fs::File::create(volume.path().join("other")).unwrap();
    let is_nearly_full = || {
        let space = nix::sys::statvfs::statvfs(&volume.path()).unwrap();
        // The types of the counts differ between systems.
        #[allow(clippy::useless_conversion)]
        let free = u64::from(space.blocks_available()) * space.fragment_size();
        free < STORE_RECORDS_BYTES / 2
    };
    while !is_nearly_full() {
        (&other).write_all(&vec![1; 1 << 16]).unwrap();
    }
    sleep(2 * Duration::from_millis(STORE_SYNC_DELAY_MS)).await;
    assert_eq!(size_of(&reserve), STORE_RESERVE_FILE_BYTES);
    fill(&volume.path().join("more"));
    host.flush().await.unwrap();
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
    assert_eq!(lab.committed_files().await.unwrap(), expected);
    host.stop().await;
}

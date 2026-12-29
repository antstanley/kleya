//! Heartbeats of held leases: takeovers that an idle host notices, the limit of `strict` mode,
//! and what they tell about the store. Every host here has the clock of its [`Lab`].

use super::{access::Machine, *};
use space_core::{
    limits::{
        COLD_READ_JUKEBOX_SECONDS, LEASE_HEARTBEAT_SECONDS as BEAT,
        LEASE_STRICT_GRACE_SECONDS as GRACE,
    },
    model::{WorkspaceDurability, WorkspaceLeaseState},
};
use space_nfs::{proto::NfsStat3, NameAt, NameCall};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{
    sync::{oneshot, Notify},
    time::timeout,
};

/// Far longer than anything here takes, so that only a hang reaches it.
const PATIENCE: Duration = Duration::from_secs(30);
const FILE: &str = "agent-1/file.bin";

/// Attach `ws` as `kleya space ws attach` does with this `--lease-mode`.
async fn attach_as(
    host: &Host,
    ws: &WorkspaceName,
    mode: Option<LeaseMode>,
    takeover: bool,
) -> SpaceIpcResponse {
    host.ipc(SpaceIpcRequest::WsAttach {
        ipc_version: IPC_VERSION_V1,
        workspace: ws.clone(),
        mode,
        takeover,
    })
    .await
}

/// A host that holds the workspace in `mode` and has flushed `content(1)` as its only file.
async fn holder(seed: u8, mode: LeaseMode) -> (Arc<Lab>, Host) {
    let lab = Lab::new(seed).await;
    let host = lab.host().await;
    let attached = attach_as(&host, &lab.ws, Some(mode), false).await;
    assert_eq!(attached, SpaceIpcResponse::Ok);
    host.write(FILE, &content(1)).await;
    host.flush().await.unwrap();
    (lab, host)
}

/// Another host that takes the workspace and stores `content(9)` in its file.
async fn take_over(lab: &Arc<Lab>) -> Host {
    let other = lab.host().await;
    other.hold(true).await;
    other.write(FILE, &content(9)).await;
    other.flush().await.unwrap();
    other
}

async fn lease_state(host: &Host) -> WorkspaceLeaseState {
    let request = SpaceIpcRequest::WsLease {
        ipc_version: IPC_VERSION_V1,
        workspace: host.lab.ws.clone(),
    };
    match host.ipc(request).await {
        SpaceIpcResponse::WsLease { state } => state,
        other => panic!("expected the state of a lease, got {other:?}"),
    }
}

async fn durability(host: &Host) -> WorkspaceDurability {
    let ipc_version = IPC_VERSION_V1;
    let answer = host.ipc(SpaceIpcRequest::Status { ipc_version }).await;
    let SpaceIpcResponse::Status { durability, .. } = answer else {
        panic!("expected a status, got {answer:?}");
    };
    let mut all = durability.unwrap().workspaces.into_iter();
    all.find(|status| status.workspace == host.lab.ws).unwrap()
}

/// Try to create a file in `directory`, as a program does.
async fn create(host: &Host, directory: &str, name: &str) -> std::result::Result<(), NfsStat3> {
    let vfs = host.daemon().daemon().vfs().await.unwrap();
    let directory = vfs.lookup_rel_path(directory).unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let created = vfs.create(directory, name, how).await;
    created.map(drop).map_err(|(status, _)| status)
}

async fn is_online(host: &Host) -> bool {
    host.daemon().daemon().vfs().await.unwrap().is_online()
}

/// Cut the connection of `host`. Each request then takes `seconds` before it fails.
fn cut(host: &Host, seconds: u64) {
    let clock = Arc::clone(&host.lab.clock);
    host.line.before_each(move |_| {
        clock.advance(seconds);
        async { Act::Fail }
    });
}

/// Let the limit of `strict` pass while the store cannot be reached.
async fn pause(host: &Host) {
    cut(host, COLD_READ_JUKEBOX_SECONDS);
    host.lab.clock.advance(GRACE);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(host).await, WorkspaceLeaseState::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_host_gives_way_after_a_takeover() {
    let (lab, host) = holder(0x90, LeaseMode::Optimistic).await;
    let other = take_over(&lab).await;
    lab.clock.advance(BEAT - 1);
    assert_eq!(host.heartbeat().await, 0);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    lab.clock.advance(1);
    assert_eq!(host.heartbeat().await, 1);

    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Fenced));
    assert!(!host.holds().await && host.is_read_only().await);
    assert_eq!(
        create(&host, "ws/agent-1", "new").await,
        Err(NfsStat3::RoFs)
    );
    assert_eq!(host.read(FILE).await, Some(content(9)));
    // There was nothing to put there.
    assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
    assert_eq!(host.quarantined_files().await, Vec::<Files>::new());

    // It is not looked at again, and can be taken back.
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 0);
    assert_eq!(host.attach(&lab.ws, true).await, SpaceIpcResponse::Ok);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    assert_eq!(host.read(FILE).await, Some(content(9)));
    host.write(FILE, &content(2)).await;
    host.flush().await.unwrap();
    host.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_are_in_quarantine_after_a_heartbeat_finds_a_takeover() {
    for (seed, mode) in [(0x91, LeaseMode::Optimistic), (0x92, LeaseMode::Strict)] {
        let (lab, host) = holder(seed, mode).await;
        host.write("agent-1/edit.bin", &content(2)).await;
        let other = take_over(&lab).await;
        lab.clock.advance(BEAT);
        assert_eq!(host.heartbeat().await, 1);
        assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
        let status = durability(&host).await;
        assert_eq!(status.state, WorkspaceFlushState::Fenced);
        assert_eq!((status.unflushed_files, status.last_error), (0, None));
        let kept = files(&[("edit.bin", &content(2)), ("file.bin", &content(1))]);
        assert_eq!(host.quarantined_files().await, [kept]);
        assert_eq!(lab.keys("quarantine/").await.len(), 1);
        assert_eq!(host.read(FILE).await, Some(content(9)));
        assert_eq!(host.find("agent-1/edit.bin").await, None);
        host.stop().await;
        other.stop().await;
    }
}

/// The workspace is read-only from the moment the takeover is known, and stays in the lease list
/// until its edits are safe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_way_is_repeated_until_the_edits_are_safe() {
    let (lab, host) = holder(0x93, LeaseMode::Strict).await;
    host.write("agent-1/edit.bin", &content(2)).await;
    let other = take_over(&lab).await;
    host.line.before_each(|request| async move {
        match request.op {
            Op::Put => Act::Fail,
            _ => Act::Go,
        }
    });
    for _ in 0..2 {
        // The limit of `strict` means nothing for a workspace that is lost.
        lab.clock.advance(GRACE);
        assert_eq!(host.heartbeat().await, 1);
        assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
        assert!(host.holds().await && host.is_read_only().await);
        let status = durability(&host).await;
        assert_eq!(status.state, WorkspaceFlushState::Failing);
        assert!(status.last_error.is_some());
        assert_eq!(host.read("agent-1/edit.bin").await, Some(content(2)));
    }
    host.line.clear();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert!(!host.holds().await);
    let kept = host.quarantined_files().await;
    assert_eq!(kept[0].get("edit.bin"), Some(&content(2)));
    host.stop().await;
    other.stop().await;
}

/// Which requests of a flush a test stops it at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The lease is still the one that the host stored before.
    BeforeTheCommit,
    /// The stored lease is a new one, of which the host does not know that yet.
    InTheCommit,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heartbeat_during_a_long_flush_does_not_repeat_it() {
    for (seed, stop) in [(0x94, Stop::BeforeTheCommit), (0x95, Stop::InTheCommit)] {
        let (lab, host) = holder(seed, LeaseMode::Strict).await;
        let host = Arc::new(host);
        let before = lab.stored_lease().await.unwrap();
        host.write(FILE, &content(2)).await;
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let hook = (Arc::clone(&reached), Arc::clone(&go_on));
        let disk = Arc::clone(&lab.disk);
        host.line.before_each(move |request| {
            let (reached, go_on) = hook.clone();
            let is_commit = request.is(Op::Put, "leases/");
            async move {
                if is_commit && stop == Stop::BeforeTheCommit {
                    reached.notify_one();
                    go_on.notified().await;
                }
                match stop {
                    // The answer is on its way for a second.
                    Stop::InTheCommit if is_commit => Act::AnswerAfter(1),
                    _ => Act::Go,
                }
            }
        });
        let flushing = Arc::clone(&host);
        let flush = tokio::spawn(async move { flushing.flush().await });
        if stop == Stop::BeforeTheCommit {
            timeout(PATIENCE, reached.notified()).await.unwrap();
            for _ in 0..2 * GRACE / BEAT {
                lab.clock.advance(BEAT);
                assert_eq!(host.heartbeat().await, 1);
                assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
            }
            go_on.notify_one();
        } else {
            let key = lab.lease_key(&lab.ws);
            let etag = disk.get(&key).await.unwrap().unwrap().etag;
            let landed = async {
                while disk.get(&key).await.unwrap().unwrap().etag == etag {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            // The first look may come after the lease has landed already.
            let _ = timeout(Duration::from_millis(500), landed).await;
            lab.clock.advance(BEAT);
            assert_eq!(host.heartbeat().await, 1);
        }
        let snapshot = timeout(PATIENCE, flush).await.unwrap().unwrap().unwrap();
        assert_eq!(host.line.count(Op::Put, "leases/"), 1, "{stop:?}");
        let stored = host.line.count(Op::Put, "snapshots/");
        assert_eq!(stored, SNAPSHOT_OBJECTS, "{stop:?}");
        let after = lab.stored_lease().await.unwrap();
        assert_eq!((after.epoch, after.root_snapshot), (before.epoch, snapshot));
        assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
        assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
        host.line.clear();
        Arc::into_inner(host).unwrap().stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_counts_as_the_check() {
    let (lab, host) = holder(0x96, LeaseMode::Strict).await;
    lab.clock.advance(BEAT - 1);
    host.write(FILE, &content(2)).await;
    host.flush().await.unwrap();
    host.line.clear();
    lab.clock.advance(BEAT - 1);
    assert_eq!(host.heartbeat().await, 0);
    assert_eq!(host.line.requests(), Vec::new());
    lab.clock.advance(1);
    assert_eq!(host.heartbeat().await, 1);
    // An unchanged lease is one small request.
    let asked = host.line.requests();
    assert!(asked.len() == 1 && asked[0].is(Op::Access, "leases/"));

    // Without heartbeats, flushes alone keep a workspace from its limit.
    lab.clock.advance(GRACE - 1);
    host.flush().await.unwrap();
    lab.clock.advance(GRACE - 1);
    assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
    host.stop().await;
}

/// A flush can take hours, and learns of a takeover only at its end. Programs are stopped at the
/// next heartbeat all the same, and the edits are put in quarantine once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_is_noticed_while_a_flush_uploads() {
    for (seed, goes_through) in [(0xA5, true), (0xA6, false)] {
        let (lab, host) = holder(seed, LeaseMode::Strict).await;
        let host = Arc::new(host);
        host.write("agent-1/edit.bin", &content(2)).await;
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let hook = (Arc::clone(&reached), Arc::clone(&go_on));
        host.line.before_each(move |request| {
            let (reached, go_on) = hook.clone();
            let is_upload = request.is(Op::Put, "packlets/");
            async move {
                if !is_upload {
                    return Act::Go;
                }
                reached.notify_one();
                go_on.notified().await;
                if goes_through {
                    Act::Go
                } else {
                    Act::Fail
                }
            }
        });
        let flushing = Arc::clone(&host);
        let flush = tokio::spawn(async move { flushing.flush().await });
        timeout(PATIENCE, reached.notified()).await.unwrap();
        // The flush has found its lease unchanged, so only the heartbeat can notice this.
        let other = take_over(&lab).await;
        assert!(!host.is_read_only().await);

        lab.clock.advance(BEAT);
        let beating = Arc::clone(&host);
        let beat = tokio::spawn(async move { beating.heartbeat().await });
        let fenced = async {
            while !host.is_read_only().await {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(PATIENCE, fenced).await.unwrap();
        assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
        assert_eq!(
            create(&host, "ws/agent-1", "new").await,
            Err(NfsStat3::RoFs)
        );
        assert!(!flush.is_finished() && !beat.is_finished());
        assert_eq!(host.read("agent-1/edit.bin").await, Some(content(2)));

        host.line.clear();
        go_on.notify_one();
        let flushed = timeout(PATIENCE, flush).await.unwrap().unwrap();
        assert!(flushed.is_err());
        assert_eq!(timeout(PATIENCE, beat).await.unwrap().unwrap(), 1);
        assert_eq!(host.state().await, Some(WorkspaceFlushState::Fenced));
        let kept = files(&[("edit.bin", &content(2)), ("file.bin", &content(1))]);
        assert_eq!(host.quarantined_files().await, [kept]);
        assert_eq!(lab.keys("quarantine/").await.len(), 1);
        assert_eq!(host.read(FILE).await, Some(content(9)));
        Arc::into_inner(host).unwrap().stop().await;
        other.stop().await;
    }
}

/// With a new grant come the ignore patterns of that time, by which more files may belong to the
/// workspace. The quarantine has these too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_that_are_no_longer_ignored_get_into_the_quarantine() {
    for (seed, stop_at) in [(0xAA, "snapshots/"), (0xAB, "quarantine/")] {
        let lab = Lab::new(seed).await;
        lab.put_manifest(vec!["ignored.bin".into()]).await;
        let host = Arc::new(lab.host().await);
        host.hold(false).await;
        host.write("agent-1/ignored.bin", &content(1)).await;
        host.write("agent-1/edit.bin", &content(2)).await;
        let other = take_over(&lab).await;

        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let hook = (Arc::clone(&reached), Arc::clone(&go_on));
        let is_first = Arc::new(AtomicBool::new(true));
        host.line.before_each(move |request| {
            let (reached, go_on) = hook.clone();
            let stops = request.is(Op::Put, stop_at) && is_first.swap(false, Ordering::SeqCst);
            async move {
                if stops {
                    reached.notify_one();
                    go_on.notified().await;
                }
                Act::Go
            }
        });
        let flushing = Arc::clone(&host);
        let flush = tokio::spawn(async move { flushing.flush().await });
        timeout(PATIENCE, reached.notified()).await.unwrap();
        lab.put_manifest(vec!["other.bin".into()]).await;
        assert_eq!(host.deliver_grant().await, SpaceIpcResponse::Ok);
        assert!(host.is_read_only().await);
        go_on.notify_one();
        let flushed = timeout(PATIENCE, flush).await.unwrap().unwrap();
        assert!(
            matches!(flushed, Err(SpaceError::LeaseFenced { .. })),
            "{flushed:?}"
        );

        let all = files(&[("edit.bin", &content(2)), ("ignored.bin", &content(1))]);
        assert_eq!(host.quarantined_files().await, std::slice::from_ref(&all));
        let mut stored = Vec::new();
        for key in lab.keys("snapshots/").await {
            let digest = key
                .trim_start_matches("snapshots/")
                .trim_end_matches(".snap");
            let digest = Blake3Digest::from_hex(digest).unwrap();
            let listing = listing_of(lab.disk.as_ref(), &lab.seen(), &digest).await;
            if !listing.unwrap().header.is_part {
                stored.push(lab.files_of(&digest).await.unwrap());
            }
        }
        assert!(stored.contains(&all), "{stored:?}");
        Arc::into_inner(host).unwrap().stop().await;
        other.stop().await;
    }
}

/// Nothing is stored then, but the lease is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_without_edits_ends_a_pause_too() {
    let (_lab, host) = holder(0xA7, LeaseMode::Strict).await;
    pause(&host).await;
    host.line.clear();
    host.flush().await.unwrap();
    assert_eq!(host.line.count(Op::Put, ""), 0);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
    host.stop().await;
}

/// `ws-lease` answers `kleya space exec`, which must hear of a takeover during any flush.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_state_of_a_lease_is_told_while_a_flush_runs() {
    let (_lab, host) = holder(0x97, LeaseMode::Strict).await;
    let host = Arc::new(host);
    host.write(FILE, &content(2)).await;
    let (go_on, wait) = oneshot::channel::<()>();
    let reached = Arc::new(Notify::new());
    let at_flush = Arc::clone(&reached);
    host.line.before(0, move || async move {
        at_flush.notify_one();
        let _ = wait.await;
    });
    let flushing = Arc::clone(&host);
    let flush = tokio::spawn(async move { flushing.flush().await });
    timeout(PATIENCE, reached.notified()).await.unwrap();
    let state = timeout(PATIENCE, lease_state(&host)).await.unwrap();
    assert_eq!(state, WorkspaceLeaseState::Held);
    assert!(!flush.is_finished());
    go_on.send(()).unwrap();
    flush.await.unwrap().unwrap();
    Arc::into_inner(host).unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_pauses_at_its_limit_and_resumes_with_its_edits() {
    let (lab, host) = holder(0x98, LeaseMode::Strict).await;
    let epoch = lab.stored_lease().await.unwrap().epoch;
    host.write("agent-1/edit.bin", &content(2)).await;
    cut(&host, 0);
    lab.clock.advance(GRACE - 1);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    host.write("agent-1/last.bin", &content(3)).await;

    // The last check fails, and is repeated for as long as writes may be held up.
    cut(&host, 1);
    lab.clock.advance(1);
    assert_eq!(
        create(&host, "ws/agent-1", "held").await,
        Err(NfsStat3::Jukebox)
    );
    assert_eq!(host.heartbeat().await, 1);
    let tries = u64::try_from(host.line.requests().len()).unwrap();
    assert!((2..=COLD_READ_JUKEBOX_SECONDS).contains(&tries), "{tries}");
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Paused);
    assert!(host.holds().await);
    assert_eq!(
        create(&host, "ws/agent-1", "late").await,
        Err(NfsStat3::RoFs)
    );
    let status = durability(&host).await;
    assert_eq!(status.state, WorkspaceFlushState::Paused);
    assert_eq!(status.unflushed_files, 2);
    assert_eq!(host.read("agent-1/edit.bin").await, Some(content(2)));

    // It stays so until a check succeeds.
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Paused);
    host.line.clear();
    assert_eq!(host.heartbeat().await, 0);
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Pending));
    host.write("agent-1/after.bin", &content(4)).await;
    host.flush().await.unwrap();
    let stored = files(&[
        ("after.bin", &content(4)),
        ("edit.bin", &content(2)),
        ("file.bin", &content(1)),
        ("last.bin", &content(3)),
    ]);
    assert_eq!(lab.committed_files().await, Ok(stored));
    assert_eq!(lab.stored_lease().await.unwrap().epoch, epoch);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_ends_a_pause_too() {
    let (_lab, host) = holder(0x99, LeaseMode::Strict).await;
    host.write(FILE, &content(2)).await;
    pause(&host).await;
    host.line.clear();
    host.flush().await.unwrap();
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
    assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
    host.stop().await;
}

/// A pause is not a fence, but a workspace that is paused can be lost as any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_workspace_that_was_taken_is_fenced_and_not_resumed() {
    let (lab, host) = holder(0x9A, LeaseMode::Strict).await;
    host.write("agent-1/edit.bin", &content(2)).await;
    pause(&host).await;
    let other = take_over(&lab).await;
    host.line.clear();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
    assert!(host.is_read_only().await);
    let kept = host.quarantined_files().await;
    assert_eq!(kept[0].get("edit.bin"), Some(&content(2)));
    host.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optimistic_stays_writable_for_as_long_as_it_is_offline() {
    let (lab, host) = holder(0x9B, LeaseMode::Optimistic).await;
    cut(&host, 0);
    for seconds in [GRACE, HOUR, 30 * DAY] {
        lab.clock.advance(seconds);
        assert_eq!(host.heartbeat().await, 1);
        assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
        host.write("agent-1/edit.bin", &content(seconds)).await;
        assert_eq!(host.state().await, Some(WorkspaceFlushState::Pending));
        assert!(!is_online(&host).await);
    }
    host.line.clear();
    host.flush().await.unwrap();
    host.stop().await;
}

/// The timers of a program stand still while its host sleeps, so only the clocks tell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_write_after_waking_comes_before_a_check() {
    let (lab, host) = holder(0x9C, LeaseMode::Strict).await;
    lab.clock.sleep(GRACE - 1);
    assert_eq!(create(&host, "ws/agent-1", "nap").await, Ok(()));
    lab.clock.sleep(1);
    assert_eq!(
        create(&host, "ws/agent-1", "night").await,
        Err(NfsStat3::Jukebox)
    );
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(create(&host, "ws/agent-1", "night").await, Ok(()));

    let other = take_over(&lab).await;
    lab.clock.sleep(8 * HOUR);
    assert_eq!(
        create(&host, "ws/agent-1", "late").await,
        Err(NfsStat3::Jukebox)
    );
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(
        create(&host, "ws/agent-1", "late").await,
        Err(NfsStat3::RoFs)
    );
    let kept = host.quarantined_files().await;
    let names: Vec<&String> = kept[0].keys().collect();
    assert_eq!(names, ["file.bin", "nap", "night"]);
    host.stop().await;
    other.stop().await;
}

/// It is reported, changes nothing, and is not a successful check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_that_is_missing_is_reported_and_no_check() {
    for (seed, mode) in [(0x9D, LeaseMode::Optimistic), (0x9E, LeaseMode::Strict)] {
        let (lab, host) = holder(seed, mode).await;
        host.write("agent-1/edit.bin", &content(2)).await;
        let key = lab.lease_key(&lab.ws);
        let lease = lab.disk.get(&key).await.unwrap().unwrap().bytes;
        lab.delete(&key).await;
        lab.clock.advance(BEAT);
        assert_eq!(host.heartbeat().await, 1);
        let status = durability(&host).await;
        assert_eq!(status.state, WorkspaceFlushState::Failing);
        assert!(status.last_error.is_some());
        assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
        assert!(lab.disk.get(&key).await.unwrap().is_none());
        // The store has answered.
        assert!(is_online(&host).await);

        lab.clock.advance(GRACE - BEAT);
        host.line.clear();
        assert_eq!(host.heartbeat().await, 1);
        let expected = match mode {
            LeaseMode::Strict => WorkspaceLeaseState::Paused,
            LeaseMode::Optimistic => WorkspaceLeaseState::Held,
        };
        assert_eq!(lease_state(&host).await, expected);
        // To ask again would change nothing, so programs do not wait for that.
        assert_eq!(host.line.count(Op::Access, "leases/"), 1);
        assert!(host.holds().await);

        // Put back, for example from a version of the bucket, it is this host's again.
        let any = PutCondition::Unconditional;
        lab.disk.put(&key, lease, any).await.unwrap();
        lab.clock.advance(BEAT);
        assert_eq!(host.heartbeat().await, 1);
        assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
        assert_eq!(durability(&host).await.last_error, None);
        assert_eq!(create(&host, "ws/agent-1", "again").await, Ok(()));
        host.stop().await;
    }
}

/// A connection that is dead without saying so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_without_an_answer_ends_after_one_interval() {
    let (lab, host) = holder(0xA7, LeaseMode::Optimistic).await;
    let asked = Arc::new(Notify::new());
    let is_asked = Arc::clone(&asked);
    host.line.before_each(move |_| {
        is_asked.notify_one();
        std::future::pending()
    });
    lab.clock.advance(BEAT);
    let mut beat = Box::pin(host.heartbeat());
    tokio::select! {
        _ = &mut beat => panic!("nothing has answered"),
        () = asked.notified() => {}
    }
    lab.clock.advance(BEAT - 1);
    // Longer than the daemon takes to look at the clock again.
    let early = timeout(Duration::from_millis(1_500), &mut beat).await;
    assert!(early.is_err(), "it may still be answered");
    assert!(is_online(&host).await);
    lab.clock.advance(1);
    assert_eq!(timeout(PATIENCE, beat).await.unwrap(), 1);
    assert!(!is_online(&host).await);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);

    host.line.clear();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert!(is_online(&host).await);
    host.stop().await;
}

/// The store says that the lease has changed, and is gone before the lease is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_lease_that_cannot_be_read_is_no_refusal() {
    let (lab, host) = holder(0xA8, LeaseMode::Optimistic).await;
    let other = take_over(&lab).await;
    host.line.before_each(|request| async move {
        match request.number {
            0 => Act::Go,
            _ => Act::Fail,
        }
    });
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert!(host.line.requests().len() > 1);
    assert!(!is_online(&host).await);
    assert_eq!(durability(&host).await.last_error, None);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);

    host.line.clear();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
    host.stop().await;
    other.stop().await;
}

/// The host learns of the new keys from the lease, before it has read the access record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_with_newer_keys_is_noticed() {
    let (lab, host) = holder(0xA9, LeaseMode::Strict).await;
    host.write("agent-1/edit.bin", &content(2)).await;
    let other = lab.host().await;
    let record = Machine::new(&lab).rotate().await;
    assert_eq!(other.refresh(record.key_id()).await, SpaceIpcResponse::Ok);
    other.hold(true).await;
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Fenced);
    let kept = host.quarantined_files().await;
    assert_eq!(kept[0].get("edit.bin"), Some(&content(2)));
    host.stop().await;
    other.stop().await;
}

/// Nothing tells how long the host was away, so a restart does not begin the limit anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_strict_workspace_is_checked_after_a_restart_before_it_is_written_to() {
    let (lab, mut host) = holder(0xAA, LeaseMode::Strict).await;
    host.write("agent-1/edit.bin", &content(2)).await;
    host.crash().await;
    let key = lab.lease_key(&lab.ws);
    let lease = lab.disk.get(&key).await.unwrap().unwrap().bytes;
    lab.delete(&key).await;
    host.start().await;
    assert_eq!(
        create(&host, "ws/agent-1", "new").await,
        Err(NfsStat3::Jukebox)
    );
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Paused);
    assert_eq!(host.read("agent-1/edit.bin").await, Some(content(2)));

    let any = PutCondition::Unconditional;
    lab.disk.put(&key, lease, any).await.unwrap();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert_eq!(create(&host, "ws/agent-1", "new").await, Ok(()));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_fail_while_the_store_cannot_be_reached() {
    let (lab, host) = holder(0x9F, LeaseMode::Optimistic).await;
    assert!(is_online(&host).await);
    cut(&host, 0);
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert!(!is_online(&host).await);
    let vfs = host.daemon().daemon().vfs().await.unwrap();
    let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
    let claim = || async {
        let at = NameAt {
            dir: shared,
            name: "claim".into(),
        };
        let how = CreateHow3::Exclusive([1; 8]);
        let reply = vfs.change_names(NameCall::Create { at, how }).await;
        reply.refusal()
    };
    assert_eq!(claim().await, Some(NfsStat3::Io));
    host.line.clear();
    lab.clock.advance(BEAT);
    assert_eq!(host.heartbeat().await, 1);
    assert!(is_online(&host).await);
    assert_eq!(claim().await, None);
    drop(vfs);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_without_leases_learns_from_the_access_record_whether_it_is_online() {
    let lab = Lab::new(0xA0).await;
    let host = lab.host().await;
    assert_eq!(host.heartbeat().await, 0);
    let daemon = Arc::clone(host.daemon().daemon());
    for _ in 0..2 {
        cut(&host, 0);
        assert!(!daemon.poll_access(true).await);
        assert!(!is_online(&host).await);
        host.line.clear();
        assert!(daemon.poll_access(true).await);
        assert!(is_online(&host).await);
    }
    // With a lease, its heartbeats tell, which ask more often.
    host.hold(false).await;
    cut(&host, 0);
    assert!(!daemon.poll_access(true).await);
    assert!(is_online(&host).await);
    host.line.clear();
    drop(daemon);
    host.stop().await;
}

/// Attach the Space as `kleya space mount` does with this `--lease-mode`.
async fn deliver_mode(host: &Host, mode: Option<LeaseMode>) {
    let now = host.lab.clock.now_unix();
    let enroll = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let enroll = host.ipc(enroll).await;
    let (auth, role) = (&host.lab.auth, GrantRole::Writer);
    let mut request = build_custom_attach_request(auth, &enroll, role, vec![], now, now + DAY);
    if let SpaceIpcRequest::AttachGrant { lease_mode, .. } = &mut request {
        *lease_mode = mode;
    }
    assert_eq!(host.ipc(request).await, SpaceIpcResponse::Ok);
}

async fn mode_of(host: &Host, ws: &WorkspaceName) -> LeaseMode {
    let key = host.lab.lease_key(ws);
    let stored = host.lab.disk.get(&key).await.unwrap().unwrap();
    let lease = open_record(&host.lab.seen(), &key, LEASE_AAD, &stored.bytes);
    let lease: WorkspaceLease = lease.unwrap();
    lease.mode
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_attached_in_the_mode_of_its_space() {
    let lab = Lab::new(0xA1).await;
    let mut host = lab.host().await;
    let name = |n: u32| WorkspaceName::new(format!("ws-{n}")).unwrap();
    let (strict, optimistic) = (LeaseMode::Strict, LeaseMode::Optimistic);
    // Nothing has said a mode.
    attach_as(&host, &name(0), None, false).await;
    assert_eq!(mode_of(&host, &name(0)).await, strict);

    deliver_mode(&host, Some(optimistic)).await;
    attach_as(&host, &name(1), None, false).await;
    assert_eq!(mode_of(&host, &name(1)).await, optimistic);
    attach_as(&host, &name(2), Some(strict), false).await;
    assert_eq!(mode_of(&host, &name(2)).await, strict);
    // A grant without a mode, as from `kleya node harness`, leaves it.
    deliver_mode(&host, None).await;
    attach_as(&host, &name(3), None, false).await;
    assert_eq!(mode_of(&host, &name(3)).await, optimistic);

    // The mode is kept with the store.
    host.crash().await;
    host.start().await;
    attach_as(&host, &name(4), None, false).await;
    assert_eq!(mode_of(&host, &name(4)).await, optimistic);
    host.stop().await;
}

/// The mode applies from the moment it is asked for, not from the next flush.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_mode_applies_at_once_and_after_a_restart() {
    let (lab, mut host) = holder(0xA2, LeaseMode::Optimistic).await;
    let attached = attach_as(&host, &lab.ws, Some(LeaseMode::Strict), false).await;
    assert_eq!(attached, SpaceIpcResponse::Ok);
    lab.clock.advance(GRACE - 1);
    assert_eq!(create(&host, "ws/agent-1", "a").await, Ok(()));
    lab.clock.advance(1);
    assert_eq!(
        create(&host, "ws/agent-1", "b").await,
        Err(NfsStat3::Jukebox)
    );
    host.crash().await;
    host.start().await;
    assert_eq!(create(&host, "ws/agent-1", "b").await, Ok(()));
    pause(&host).await;
    // A person may decide to go on without a check, but not without the store.
    host.line.clear();
    let attached = attach_as(&host, &lab.ws, Some(LeaseMode::Optimistic), false).await;
    assert_eq!(attached, SpaceIpcResponse::Ok);
    assert_eq!(lease_state(&host).await, WorkspaceLeaseState::Held);
    cut(&host, 0);
    lab.clock.advance(GRACE);
    assert_eq!(create(&host, "ws/agent-1", "c").await, Ok(()));
    host.line.clear();
    host.stop().await;
}

/// The tasks of the daemon do by themselves what the other tests ask for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_checks_by_itself() {
    let lab = Lab::new(0xA3).await;
    let mut host = lab.idle_host().await;
    host.beats_by_itself = true;
    host.start().await;
    let attached = attach_as(&host, &lab.ws, Some(LeaseMode::Strict), false).await;
    assert_eq!(attached, SpaceIpcResponse::Ok);
    let until = |host: &'_ Host, state| {
        let daemon = Arc::clone(host.daemon().daemon());
        let ws = lab.ws.clone();
        async move {
            let reached = async {
                loop {
                    let request = SpaceIpcRequest::WsLease {
                        ipc_version: IPC_VERSION_V1,
                        workspace: ws.clone(),
                    };
                    let answer = Box::pin(daemon.handle_ipc(request)).await.0;
                    if answer == (SpaceIpcResponse::WsLease { state }) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            timeout(PATIENCE, reached).await.unwrap();
        }
    };
    cut(&host, 1);
    lab.clock.advance(GRACE);
    until(&host, WorkspaceLeaseState::Paused).await;
    host.line.clear();
    lab.clock.advance(BEAT);
    until(&host, WorkspaceLeaseState::Held).await;

    // A write that is held up does not wait for the next look at the clock.
    lab.clock.sleep(GRACE);
    let repeated = async {
        while create(&host, "ws/agent-1", "new").await == Err(NfsStat3::Jukebox) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(PATIENCE, repeated).await.unwrap();
    assert!(host.find("agent-1/new").await.is_some());

    let other = lab.host().await;
    other.hold(true).await;
    lab.clock.advance(BEAT);
    until(&host, WorkspaceLeaseState::Fenced).await;
    host.stop().await;
    other.stop().await;
}

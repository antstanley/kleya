//! Commits that arrive late, whose answer is lost, or whose objects do not last.

use super::*;
use crate::unmounted_clean;
use space_core::limits::{FLUSH_COMMIT_ATTEMPTS_MAX, FLUSH_COMMIT_SECONDS_MAX};
use std::sync::atomic::{AtomicU32, Ordering};

const FILE: &str = "agent-1/file.bin";

/// A host that holds the workspace and has flushed `content(1)` as its only file.
async fn flushed_host(seed: u8) -> (Arc<Lab>, Host) {
    let lab = Lab::new(seed).await;
    let host = lab.host().await;
    host.hold(false).await;
    host.write(FILE, &content(1)).await;
    host.flush().await.unwrap();
    (lab, host)
}

fn only(bytes: &[u8]) -> Files {
    files(&[("file.bin", bytes)])
}

/// Do `action` before each of the first `times` requests of the kind `op` and `prefix`.
fn before_first<F>(
    line: &Line,
    times: u32,
    (op, prefix): (Op, &'static str),
    action: impl Fn(String) -> F + Send + Sync + 'static,
) where
    F: Future<Output = Act> + Send + 'static,
{
    let seen = AtomicU32::new(0);
    line.before_each(move |request| {
        let due = request.is(op, prefix) && seen.fetch_add(1, Ordering::SeqCst) < times;
        let action = due.then(|| action(request.key));
        async move {
            match action {
                Some(action) => action.await,
                None => Act::Go,
            }
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flush_uploads_chunks_outside_the_carry_set() {
    let (lab, mut host) = flushed_host(0xC1).await;
    // Only new files are uploaded after this, so each of the two has its own packlet.
    host.rehydrate().await;
    host.write("agent-1/other.bin", &content(2)).await;
    host.flush().await.unwrap();
    host.rehydrate().await;

    // Files inside the carry set are not uploaded again.
    host.line.clear();
    host.flush().await.unwrap();
    assert_eq!(host.line.count(Op::Put, "packlets/"), 0);

    // One file leaves the snapshots for a while, another moves to a second workspace.
    let second = WorkspaceName::new("agent-2").unwrap();
    assert_eq!(host.attach(&second, false).await, SpaceIpcResponse::Ok);
    assert_eq!(host.read(FILE).await, Some(content(1)));
    assert_eq!(host.read("agent-1/other.bin").await, Some(content(2)));
    host.rename(FILE, "agent-1/target/file.bin").await;
    host.rename("agent-1/other.bin", "agent-2/other.bin").await;
    let daemon = host.daemon().daemon();
    let moved = daemon.flush_workspace(&second).await.unwrap();
    host.flush().await.unwrap();
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert!(!lab
        .chunks()
        .await
        .contains_key(&Blake3Digest::hash(&content(1))));
    host.rename("agent-1/target/file.bin", FILE).await;
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(1))));
    let expected = files(&[("other.bin", &content(2))]);
    assert_eq!(lab.files_of(&moved).await, Ok(expected));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chunk_that_is_gone_everywhere_is_named_and_nothing_is_committed() {
    let (lab, mut host) = flushed_host(0xC2).await;
    host.rehydrate().await;
    // The content was never read here, so this host has no copy.
    let packlet = lab.packlet_with(&content(1)).await;
    lab.disk.delete(&packlet).await.unwrap();
    // A file that no snapshot is to have holds nothing up.
    host.rename(FILE, "agent-1/target/file.bin").await;
    host.flush().await.unwrap();
    host.rename("agent-1/target/file.bin", "agent-1/sub/file.bin")
        .await;
    host.write("agent-1/edit.bin", &content(3)).await;
    let before = lab.stored_lease().await;
    let err = host.flush().await.unwrap_err();
    assert!(matches!(err, SpaceError::FlushIncomplete { .. }), "{err}");
    assert!(err.to_string().contains("sub/file.bin"), "{err}");
    assert_eq!(lab.stored_lease().await, before);

    host.remove("agent-1/sub/file.bin").await;
    host.flush().await.unwrap();
    let expected = files(&[("edit.bin", &content(3))]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    host.stop().await;
}

/// The collector may have deleted what an old quarantine record names. Until one is confirmed, the
/// only copy of the edits is the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_that_is_stored_too_late_moves_nothing() {
    let (lab, host) = flushed_host(0xCB).await;
    host.write(FILE, &content(2)).await;
    let other = lab.host().await;
    other.hold(true).await;
    let clock = Arc::clone(&lab.clock);
    before_first(&host.line, 1, (Op::Put, "quarantine/"), move |_| {
        clock.advance(FLUSH_COMMIT_SECONDS_MAX + 1);
        async { Act::Fail }
    });
    let failed = host.flush().await.unwrap_err();
    assert!(
        !matches!(failed, SpaceError::LeaseFenced { .. }),
        "{failed}"
    );
    assert_eq!(host.read(FILE).await, Some(content(2)));
    // It is not reported as fenced, which would say that the edits are safe.
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Failing));
    assert!(host.is_read_only().await && host.holds().await);
    assert_eq!(host.quarantined_files().await, Vec::<Files>::new());

    // A record that arrives too late does not count, and is stored again.
    let (clock, records) = (Arc::clone(&lab.clock), Arc::new(AtomicU32::new(0)));
    let seen = Arc::clone(&records);
    host.line.before_each(move |request| {
        if request.op == Op::Put && request.key.starts_with("quarantine/") {
            let is_first = seen.fetch_add(1, Ordering::SeqCst) == 0;
            clock.advance(u64::from(is_first) * (FLUSH_COMMIT_SECONDS_MAX + 1));
        }
        std::future::ready(Act::Go)
    });
    let fenced = host.flush().await.unwrap_err();
    assert!(matches!(fenced, SpaceError::LeaseFenced { .. }), "{fenced}");
    assert_eq!(records.load(Ordering::SeqCst), 2);
    assert_eq!(host.quarantined_files().await, [only(&content(2))]);
    assert_eq!(host.read(FILE).await, Some(content(1)));
    host.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_commits_within_six_hours_or_not_at_all() {
    let (lab, host) = flushed_host(0xC3).await;
    for (round, seconds, commits) in [
        (2, FLUSH_COMMIT_SECONDS_MAX - 1, true),
        (3, FLUSH_COMMIT_SECONDS_MAX, true),
        (4, FLUSH_COMMIT_SECONDS_MAX + 1, false),
    ] {
        host.write(FILE, &content(round)).await;
        let (before, started) = (lab.stored_lease().await, lab.clock.now_unix());
        let clock = Arc::clone(&lab.clock);
        before_first(&host.line, 1, (Op::Put, "packlets/"), move |_| {
            clock.advance(seconds);
            async { Act::Go }
        });
        let result = host.flush().await;
        host.line.clear();
        if commits {
            result.unwrap();
            let lease = lab.stored_lease().await.unwrap();
            assert_eq!(lease.updated_at, started + seconds);
            assert_eq!(lab.committed_files().await, Ok(only(&content(round))));
        } else {
            let err = result.unwrap_err();
            assert!(matches!(err, SpaceError::FlushIncomplete { .. }), "{err}");
            assert_eq!(lab.stored_lease().await, before);
        }
    }
    // The edits are still there, and the next flush has a new time limit.
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(4))));

    // The limit also holds for the arrival of a lease that was dated in time.
    for (round, seconds, uploads) in [(5, 0, 1), (6, 1, 2)] {
        host.line.clear();
        host.write(FILE, &content(round)).await;
        let (clock, first) = (Arc::clone(&lab.clock), AtomicU32::new(0));
        host.line.before_each(move |request| {
            let wait = match (request.op, first.load(Ordering::SeqCst)) {
                (Op::Put, 0) if request.key.starts_with("packlets/") => FLUSH_COMMIT_SECONDS_MAX,
                (Op::Put, 1) if request.key.starts_with("leases/") => seconds,
                _ => return std::future::ready(Act::Go),
            };
            first.fetch_add(1, Ordering::SeqCst);
            clock.advance(wait);
            std::future::ready(Act::Go)
        });
        host.flush().await.unwrap();
        assert_eq!(uploaded_snapshots(&host.line), uploads, "{seconds} s");
        assert_eq!(lab.committed_files().await, Ok(only(&content(round))));
    }
    host.stop().await;
}

/// Delete the first `count` objects below `prefix` when they are read back.
fn delete_first(line: &Line, count: usize, prefix: &'static str) {
    let (disk, victims) = (Arc::clone(&line.disk), Mutex::new(BTreeSet::new()));
    line.before_each(move |request| {
        let mut victims = victims.lock().unwrap();
        if request.is(Op::Range, prefix) && victims.len() < count {
            victims.insert(request.key.clone());
        }
        let victim = victims.contains(&request.key) && request.op == Op::Range;
        let disk = Arc::clone(&disk);
        async move {
            if victim {
                disk.delete(&request.key).await.unwrap();
            }
            Act::Go
        }
    });
}

/// Put requests for snapshots, whose keys must all differ.
fn uploaded_snapshots(line: &Line) -> usize {
    let requests = line.requests();
    let puts = requests.iter().filter(|r| r.is(Op::Put, "snapshots/"));
    let keys: BTreeSet<&String> = puts.clone().map(|r| &r.key).collect();
    assert_eq!(keys.len(), puts.count(), "a key was used twice");
    assert_eq!(keys.len() % SNAPSHOT_OBJECTS, 0);
    keys.len() / SNAPSHOT_OBJECTS
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_or_unacknowledged_commit_is_repeated() {
    let (lab, host) = flushed_host(0xC4).await;
    // The lease reaches the store just in time, or too late for readers or for the uploads.
    for (round, seconds, uploads) in [
        (2, RECORD_TIME_SKEW_SECONDS, 1),
        (3, RECORD_TIME_SKEW_SECONDS + 1, 2),
        (4, FLUSH_COMMIT_SECONDS_MAX + 1, 2),
    ] {
        host.write(FILE, &content(round)).await;
        let clock = Arc::clone(&lab.clock);
        before_first(&host.line, 1, (Op::Put, "leases/"), move |_| {
            clock.advance(seconds);
            async { Act::Go }
        });
        host.flush().await.unwrap();
        assert_eq!(uploaded_snapshots(&host.line), uploads, "{seconds} s");
        host.line.clear();
        assert_eq!(lab.committed_files().await, Ok(only(&content(round))));
        assert_eq!(lab.recover_check().await, []);
    }

    // Uploaded objects disappear before they are confirmed.
    for (round, prefix) in [(5, "packlets/"), (6, "snapshots/")] {
        for failures in 1..FLUSH_COMMIT_ATTEMPTS_MAX {
            host.write(FILE, &content(round + 10 * u64::from(failures)))
                .await;
            delete_first(&host.line, usize::try_from(failures).unwrap(), prefix);
            host.flush().await.unwrap();
            let uploads = uploaded_snapshots(&host.line);
            assert_eq!(uploads, 1 + usize::try_from(failures).unwrap());
            host.line.clear();
            let expected = content(round + 10 * u64::from(failures));
            assert_eq!(lab.committed_files().await, Ok(only(&expected)));
        }
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_flush_keeps_the_space_attached_with_its_edits() {
    let (lab, host) = flushed_host(0xC5).await;
    host.write(FILE, &content(2)).await;
    let marked = std::fs::read(host.node.marks_path()).unwrap();
    let disk = Arc::clone(&lab.disk);
    before_first(
        &host.line,
        u32::MAX,
        (Op::Range, "snapshots/"),
        move |key| {
            let disk = Arc::clone(&disk);
            async move {
                disk.delete(&key).await.unwrap();
                Act::Go
            }
        },
    );
    let reason = io_error(host.unmount().await);
    assert!(
        reason.contains("workspace 'agent-1' is incomplete"),
        "{reason}"
    );
    let attempts = usize::try_from(FLUSH_COMMIT_ATTEMPTS_MAX).unwrap();
    assert_eq!(uploaded_snapshots(&host.line), attempts);
    host.line.clear();
    assert_eq!(host.leased().await, std::slice::from_ref(&lab.ws));
    assert_eq!(host.read(FILE).await, Some(content(2)));
    // The mark still names the last snapshot that is sure to last.
    assert_eq!(std::fs::read(host.node.marks_path()).unwrap(), marked);

    assert_eq!(host.unmount().await, unmounted_clean());
    assert_eq!(lab.committed_files().await, Ok(only(&content(2))));
    assert_eq!(lab.stored_lease().await.unwrap().holder, None);
    host.stop().await;
}

/// Let the `nth` write of a lease take effect, and cut the connection before its answer.
fn cut_after_lease(line: &Line, nth: u32) {
    let leases = AtomicU32::new(0);
    line.before_each(move |request| {
        let is_lease = request.is(Op::Put, "leases/");
        let earlier = leases.fetch_add(u32::from(is_lease), Ordering::SeqCst);
        async move {
            match earlier + u32::from(is_lease) {
                seen if seen < nth => Act::Go,
                _ if is_lease && earlier + 1 == nth => Act::LoseAnswer,
                _ => Act::Fail,
            }
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_whose_answer_was_lost_is_adopted() {
    let (lab, host) = flushed_host(0xC6).await;
    let epoch = lab.stored_lease().await.unwrap().epoch;
    host.write(FILE, &content(2)).await;
    cut_after_lease(&host.line, 1);
    host.flush().await.unwrap_err();
    host.line.clear();
    assert_eq!(lab.committed_files().await, Ok(only(&content(2))));

    // Also if nobody else would accept it, because it arrived too late.
    let key = lab.lease_key(&lab.ws);
    let late = lab.clock.now_unix() + RECORD_TIME_SKEW_SECONDS + 1;
    lab.clock.set(late);
    lab.disk.set_stored_at(&key, late).unwrap();
    host.write(FILE, &content(3)).await;
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(3))));
    assert_eq!(lab.stored_lease().await.unwrap().epoch, epoch);
    assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chunk_that_an_unanswered_flush_dropped_is_uploaded_again() {
    let (lab, mut host) = flushed_host(0xCA).await;
    host.rehydrate().await;
    assert_eq!(host.read(FILE).await, Some(content(1)));
    // The bucket now has a snapshot without the file, and the host does not know.
    host.rename(FILE, "agent-1/target/file.bin").await;
    cut_after_lease(&host.line, 1);
    host.flush().await.unwrap_err();
    host.line.clear();
    assert_eq!(lab.committed_files().await, Ok(Files::new()));
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    let chunk = Blake3Digest::hash(&content(1));
    assert!(!lab.chunks().await.contains_key(&chunk));

    host.rename("agent-1/target/file.bin", FILE).await;
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(1))));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_whose_answer_was_lost_is_not_a_fence() {
    for (seed, edits_again) in [(0xC7, false), (0xC8, true)] {
        let (lab, host) = flushed_host(seed).await;
        host.write(FILE, &content(2)).await;
        cut_after_lease(&host.line, 2);
        assert!(matches!(
            host.unmount().await,
            SpaceIpcResponse::Error { .. }
        ));
        host.line.clear();
        assert_eq!(lab.stored_lease().await.unwrap().holder, None);
        assert_eq!(host.leased().await, std::slice::from_ref(&lab.ws));

        let mut last = content(2);
        if edits_again {
            last = content(3);
            host.write(FILE, &last).await;
            host.flush().await.unwrap();
            assert_eq!(lab.committed_files().await, Ok(only(&last)));
            assert!(lab.stored_lease().await.unwrap().holder.is_some());
        }
        assert_eq!(host.unmount().await, unmounted_clean());
        assert_eq!(lab.committed_files().await, Ok(only(&last)));
        assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
        host.stop().await;
    }
}

/// The daemon takes a workspace back that it had released, and does not hear that this worked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_was_taken_back_without_an_answer_is_not_a_fence() {
    let (lab, host) = flushed_host(0xCA).await;
    host.write(FILE, &content(2)).await;
    cut_after_lease(&host.line, 2);
    let failed = host.unmount().await;
    assert!(matches!(failed, SpaceIpcResponse::Error { .. }));
    let released = lab.stored_lease().await.unwrap();
    assert_eq!(released.holder, None);

    // The flush finds the release. The lease that takes the workspace back arrives, but the store
    // refuses its repetition and cannot be asked why.
    let leases = AtomicU32::new(0);
    host.line.before_each(move |request| {
        let is_lease = request.is(Op::Put, "leases/");
        let earlier = leases.fetch_add(u32::from(is_lease), Ordering::SeqCst);
        async move {
            match (earlier, is_lease) {
                (0, false) => Act::Go,
                (0, true) => Act::RefuseRepetition,
                _ => Act::Fail,
            }
        }
    });
    host.write(FILE, &content(3)).await;
    host.flush().await.unwrap_err();
    host.line.clear();
    let own = lab.stored_lease().await.unwrap();
    assert_eq!(own.holder, Some(host.endpoint()));
    assert_eq!(own.epoch, released.epoch + 1);
    assert_eq!(host.leased().await, std::slice::from_ref(&lab.ws));

    // The new epoch gets its own certificate for commits.
    let certificates = lab.keys("commits/certs/").await.len();
    host.write(FILE, &content(4)).await;
    host.flush().await.unwrap();
    assert_eq!(lab.keys("commits/certs/").await.len(), certificates + 1);
    assert_eq!(lab.committed_files().await, Ok(only(&content(4))));
    assert_eq!(lab.stored_lease().await.unwrap().epoch, own.epoch);
    assert_eq!(host.unmount().await, unmounted_clean());
    assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
    host.stop().await;
}

/// Flush once. The host sleeps for 30 hours between dating the lease and sending it. In the
/// meantime a collection removes what it uploaded. After that its connection is lost.
async fn commit_too_late(lab: &Arc<Lab>, host: &Host) {
    let collecting = Arc::clone(lab);
    let sent = AtomicU32::new(0);
    host.line.before_each(move |request| {
        let is_lease = request.is(Op::Put, "leases/");
        let earlier = sent.fetch_add(u32::from(is_lease), Ordering::SeqCst);
        let lab = Arc::clone(&collecting);
        async move {
            if earlier > 0 {
                return Act::Fail;
            }
            if is_lease {
                lab.clock.advance(30 * HOUR);
                // A packlet and the snapshot.
                let uploaded = 1 + SNAPSHOT_OBJECTS as u64;
                assert_eq!(lab.gc().await.unwrap().deleted, uploaded);
            }
            Act::Go
        }
    });
    host.flush().await.unwrap_err();
}

/// The new lease of the next run must not make other hosts accept what is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_commit_before_a_crash_is_replaced_by_a_new_snapshot() {
    let (lab, mut host) = flushed_host(0xCA).await;
    let first = lab.stored_lease().await.unwrap();
    host.write(FILE, &content(2)).await;
    commit_too_late(&lab, &host).await;
    host.crash().await;
    let late = lab.stored_lease().await.unwrap();
    assert_ne!(late.root_snapshot, first.root_snapshot);
    assert!(lab.committed_files().await.unwrap_err().contains("is gone"));

    // Also a run that ends before its flush is confirmed leaves nothing that others take.
    host.line.before_each(|request| async move {
        if request.is(Op::Put, "leases/") {
            return Act::Fail;
        }
        Act::Go
    });
    host.start().await;
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Failing));
    host.crash().await;
    assert_eq!(lab.stored_lease().await.unwrap(), late);

    host.start().await;
    host.hold(false).await;
    assert!(lab.lease_is_in_time().await);
    assert_eq!(lab.committed_files().await, Ok(only(&content(2))));
    assert_eq!(host.read(FILE).await, Some(content(2)));
    assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
    lab.clock.advance(1);
    lab.gc().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(2))));
    host.write(FILE, &content(3)).await;
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(only(&content(3))));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_commit_before_a_crash_is_refused_and_can_be_repaired() {
    let (lab, mut host) = flushed_host(0xC9).await;
    host.write(FILE, &content(2)).await;
    commit_too_late(&lab, &host).await;
    host.crash_and_lose_the_store().await;
    let gone = lab.committed_files().await.unwrap_err();
    assert!(gone.contains("is gone"), "{gone}");

    host.start().await;
    let refused = host.attach(&lab.ws, true).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    let err = lab.gc().await.unwrap_err();
    assert!(matches!(err, SpaceError::GcStopped { .. }), "{err}");

    // On that host the mark names the last snapshot that was confirmed.
    let state = host.node.state_dir();
    let (line, options) = (lab.line(), Options::default());
    let plan = into_plan(lab.ask_over(&line, &state, options, None).await.unwrap());
    let apply = Some(plan.confirmed());
    let done = lab.ask_over(&line, &state, options, apply).await.unwrap();
    assert_eq!(into_recovered(done).2, RecoveredSource::Mark);
    host.hold(true).await;
    assert_eq!(host.read(FILE).await, Some(content(1)));
    assert_eq!(lab.committed_files().await, Ok(only(&content(1))));
    lab.clock.advance(1);
    lab.gc().await.unwrap();
    host.stop().await;
}

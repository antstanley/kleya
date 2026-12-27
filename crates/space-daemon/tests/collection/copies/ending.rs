//! How a copy ends, and what is left of it.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

impl Copied {
    /// Have the grant end, which leaves the files where they are.
    async fn outlive_the_grant(&self) {
        self.host.lab.clock.advance(500 * DAY);
        let daemon = self.host.daemon().daemon();
        daemon.evict_ended_grant_if_needed().await;
        assert!(!daemon.has_live_subkeys().await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmount_stores_everything_and_deletes_the_copy() {
    let lab = Lab::new(0x91).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    fs::create_dir(copied.file("agent-1/node_modules")).unwrap();
    copied.write("agent-1/node_modules/built", b"from a build");
    assert!(!is_retained(&copied.end(false, false, false).await));
    assert!(!copied.path().exists());
    assert_eq!(committed(&lab).await, files(&EDITS));
    // Another host can take the workspace at once.
    let other = lab.host().await;
    other.hold(false).await;
    assert_eq!(other.read("agent-1/a.txt").await, Some(b"one".to_vec()));
    other.stop().await;
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmount_changes_nothing_if_it_would_lose_a_file() {
    let lab = Lab::new(0x92).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    let said = io_error(copied.end(false, false, false).await);
    assert!(said.contains("ws/agent-1/b.txt"), "{said}");
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(copied.host.leased().await, [name("agent-1")]);

    // A program goes on, and so does the daemon.
    set_mode(&copied.file("agent-1/b.txt"), 0o600);
    copied.write("agent-1/a.txt", b"late");
    assert!(!is_retained(&copied.end(false, false, false).await));
    let wanted = files(&[("a.txt", b"late"), ("b.txt", b"two")]);
    assert_eq!(committed(&lab).await, wanted);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_unmount_keeps_files_that_are_not_stored() {
    let lab = Lab::new(0x93).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    for _ in 0..2 {
        let said = io_error(copied.end(true, false, false).await);
        assert!(said.contains(".kleya/ended/ws/agent-1/b.txt"), "{said}");
        let status = copied.copy().await;
        assert_eq!(status.state, LocalCopyState::Kept);
        assert_eq!(status.problems[0].reason, CopyProblemReason::Kept);
    }
    assert_eq!(committed(&lab).await, files(&EDITS[..1]));
    let kept = copied.path().join(".kleya/ended/ws/agent-1/b.txt");
    set_mode(&kept, 0o600);
    assert_eq!(fs::read(&kept).unwrap(), b"two");
    fs::rename(&kept, copied.dir.path().join("saved")).unwrap();
    is_retained(&copied.end(true, false, false).await);
    assert!(!copied.path().exists());
    assert_eq!(copied.copy_if_any_left().await, None);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offline_unmount_keeps_edits_in_the_local_store() {
    let lab = Lab::new(0x94).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.host.line.before_each(|_| async { Act::Fail });
    assert!(is_retained(&copied.end(false, true, false).await));
    assert!(!copied.path().exists());
    copied.host.line.clear();
    assert_eq!(committed(&lab).await, Files::new());

    copied.begin_anew().await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"one");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_discarded_copy_is_deleted_with_everything_in_it() {
    let lab = Lab::new(0x95).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    assert!(!is_retained(&copied.end(true, true, true).await));
    assert!(!copied.path().exists());
    assert_eq!(copied.copy_if_any_left().await, None);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_files_outlive_the_grant_and_the_daemon_until_they_are_discarded() {
    let lab = Lab::new(0x96).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.outlive_the_grant().await;
    copied.write("agent-1/a.txt", b"unread");
    for _ in 0..2 {
        assert_eq!(copied.copy().await.state, LocalCopyState::Left);
        let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
        assert!(said.contains("--discard"), "{said}");
        let said = error_of(
            copied.host.deliver_grant().await,
            SpaceIpcErrorCode::Invalid,
        );
        assert!(said.contains("--discard"), "{said}");
        assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"unread");
        copied.restart().await;
    }
    // It needs no grant, and no key.
    assert!(!is_retained(&copied.end(true, true, true).await));
    assert!(!copied.path().exists());
    copied.begin_anew().await;
    assert_eq!(copied.copy_if_any_left().await, None);
    assert_eq!(copied.host.deliver_grant().await, SpaceIpcResponse::Ok);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_discard_deletes_no_other_directory_at_the_same_place() {
    let lab = Lab::new(0x97).await;
    let copied = Copied::ready(&lab).await;
    copied.outlive_the_grant().await;
    let (moved, mine) = (copied.dir.path().join("moved"), copied.path().join("mine"));
    set_mode(&copied.path(), 0o700);
    fs::rename(copied.path(), &moved).unwrap();
    fs::create_dir(copied.path()).unwrap();
    fs::write(&mine, b"mine").unwrap();
    let refused = copied.end(true, true, true).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    assert_eq!(copied.copy().await.state, LocalCopyState::Left);
    fs::remove_dir_all(copied.path()).unwrap();
    fs::rename(&moved, copied.path()).unwrap();
    is_retained(&copied.end(true, true, true).await);
    assert!(!copied.path().exists());
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_ends_without_a_bucket_keeps_the_edits_in_its_store() {
    let lab = Lab::new(0x98).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.restart().await;
    // Every file is in the store, so none is left on the disk.
    assert_eq!(copied.copy_if_any_left().await, None);
    assert!(!copied.path().exists());
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/b.txt")).unwrap(), b"two");
    copied.stop().await;
}

/// What the daemon does with a workspace that another host has taken is the same as on a mount.
/// Edits that no pass has seen are on the disk only, and stay there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_deletes_no_edit_that_no_pass_has_seen() {
    let lab = Lab::new(0x99).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.tend().await;
    copied.write("agent-1/a.txt", b"unseen");

    let other = lab.host().await;
    other.hold(true).await;
    lab.clock.advance(60);
    copied.host.heartbeat().await;
    let _ = copied.tend().await;
    assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"unseen");
    error_of(copied.flush("agent-1").await, SpaceIpcErrorCode::Fenced);
    assert_eq!(committed(&lab).await, Files::new());

    let said = io_error(copied.end(true, false, false).await);
    assert!(said.contains(".kleya/ended/ws/agent-1/a.txt"), "{said}");
    let kept = copied.path().join(".kleya/ended/ws/agent-1/a.txt");
    assert_eq!(fs::read(&kept).unwrap(), b"unseen");
    assert_eq!(copied.copy().await.state, LocalCopyState::Kept);
    is_retained(&copied.end(true, false, true).await);
    assert!(!copied.path().exists());
    copied.stop().await;
    other.stop().await;
}

/// The store then shows the files of the other host, and the disk still has the old ones. A pass
/// would take those for edits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_was_taken_is_not_attached_over_its_old_files() {
    let lab = Lab::new(0x9a).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);

    let other = lab.host().await;
    other.hold(true).await;
    other.write("agent-1/a.txt", b"newer").await;
    other.flush().await.unwrap();
    lab.clock.advance(60);
    copied.host.heartbeat().await;
    for takeover in [true, false] {
        let again = copied.host.attach(&lab.ws, takeover).await;
        let said = error_of(again, SpaceIpcErrorCode::Invalid);
        assert!(said.contains("unmount"), "{said}");
    }
    error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    copied.tend().await;
    copied.flush("agent-1").await;
    // The other host has the workspace and its files as before.
    let wanted = files(&[("a.txt", b"newer"), EDITS[1]]);
    assert_eq!(committed(&lab).await, wanted);
    other.write("agent-1/b.txt", b"later").await;
    other.flush().await.unwrap();
    assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"one");

    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

/// What is copied in was planned from the files that this host had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_was_taken_while_it_waits_is_not_attached_again() {
    let lab = Lab::new(0x9b).await;
    let copied = Copied::idle(&lab, &["agent-1"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let other = lab.host().await;
    other.hold(true).await;
    other.write("agent-1/a.txt", b"newer").await;
    other.flush().await.unwrap();
    lab.clock.advance(60);
    copied.host.heartbeat().await;
    let again = copied.host.attach(&lab.ws, true).await;
    let said = error_of(again, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("unmount"), "{said}");
    assert_eq!(committed(&lab).await, files(&[("a.txt", b"newer")]));
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

/// A program goes on writing, and somebody flushes, while an unmount releases the workspaces. What
/// is written then is in no snapshot, so it has to stay on the disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_during_the_release_of_an_unmount_is_not_deleted() {
    let lab = Lab::new(0x9c).await;
    let copied = Copied::ready(&lab).await;
    let second = name("agent-2");
    assert_eq!(
        copied.host.attach(&second, false).await,
        SpaceIpcResponse::Ok
    );
    copied.copy_in().await;
    for workspace in ["agent-1", "agent-2"] {
        assert_eq!(copied.flush(workspace).await, SpaceIpcResponse::Ok);
    }
    let last = lab.lease_key(&second);
    let late = copied.file("agent-1/late");
    let daemon = Arc::clone(copied.host.daemon().daemon());
    let looks = AtomicUsize::new(0);
    copied.host.line.before_each(move |request| {
        // Both workspaces are looked at once before the last pass, and once after it. The first
        // one is done by then, and not released yet.
        let is_look = request.is(Op::Get, &last);
        let is_due = is_look && looks.fetch_add(1, Ordering::SeqCst) == 1;
        let (late, daemon) = (late.clone(), Arc::clone(&daemon));
        async move {
            if is_due {
                fs::write(&late, b"late").unwrap();
                let flush = SpaceIpcRequest::WsFlush {
                    ipc_version: IPC_VERSION_V1,
                    workspace: name("agent-1"),
                };
                tokio::spawn(async move { daemon.handle_ipc(flush).await });
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
            Act::Go
        }
    });
    let ended = copied.end(false, false, false).await;
    let is_stored = committed(&lab).await.get("late") == Some(&b"late".to_vec());
    let kept = copied.path().join(".kleya/ended/ws/agent-1/late");
    let is_kept = fs::read(&kept).is_ok_and(|bytes| bytes == b"late");
    assert!(is_stored || is_kept, "it is lost: {ended:?}");
    let said = io_error(ended);
    assert!(said.contains(".kleya/ended/ws/agent-1/late"), "{said}");
    copied.host.line.clear();
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_of_one_workspace_does_not_stop_the_others() {
    let lab = Lab::new(0x9d).await;
    let copied = Copied::ready(&lab).await;
    let second = name("agent-2");
    assert_eq!(
        copied.host.attach(&second, false).await,
        SpaceIpcResponse::Ok
    );
    copied.copy_in().await;
    copied.write_edits();
    copied.tend().await;
    let other = lab.host().await;
    other.hold(true).await;
    lab.clock.advance(60);
    copied.host.heartbeat().await;
    copied.write("agent-1/a.txt", b"unseen");
    copied.write("agent-2/mine", b"mine");
    copied.tend().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(copied.flush("agent-2").await, SpaceIpcResponse::Ok);
    error_of(copied.flush("agent-1").await, SpaceIpcErrorCode::Fenced);
    assert_eq!(copied.release("agent-2").await, SpaceIpcResponse::Ok);

    // Only what is on the disk alone keeps the copy.
    let said = io_error(copied.end(false, false, false).await);
    assert!(said.contains(".kleya/ended/ws/agent-1/a.txt"), "{said}");
    let kept = copied.path().join(".kleya/ended/ws/agent-1/a.txt");
    assert_eq!(fs::read(kept).unwrap(), b"unseen");
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_does_not_succeed_for_files_that_no_pass_reads_any_more() {
    let lab = Lab::new(0x9e).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    copied.host.line.before_each(|_| async { Act::Fail });
    io_error(copied.end(true, false, false).await);
    copied.host.line.clear();
    assert_eq!(copied.copy().await.state, LocalCopyState::Kept);
    let said = io_error(copied.flush("agent-1").await);
    assert!(said.contains("not read"), "{said}");
    // What the store has is in the bucket now.
    assert_eq!(committed(&lab).await, files(&EDITS[..1]));
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_leaves_a_file_says_what_to_do() {
    let lab = Lab::new(0x9f).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    let late = copied.file("agent-1/late");
    let lease = lab.lease_key(&lab.ws);
    let puts = AtomicUsize::new(0);
    copied.host.line.before_each(move |request| {
        // The flush comes first, and the release once no pass reads the files any more.
        if request.is(Op::Put, &lease) && puts.fetch_add(1, Ordering::SeqCst) == 1 {
            fs::write(&late, b"late").unwrap();
        }
        async { Act::Go }
    });
    let said = io_error(copied.release("agent-1").await);
    copied.host.line.clear();
    assert!(said.contains("was released"), "{said}");
    assert!(said.contains(".kleya/ended/ws/agent-1/late"), "{said}");
    // `ws release` has no such option.
    assert!(!said.contains("--discard"), "{said}");
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
}

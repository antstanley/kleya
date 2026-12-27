//! How a copy ends, and what is left of it.

use super::*;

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

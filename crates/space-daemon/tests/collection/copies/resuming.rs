//! Going on with a copy after its daemon was killed, its grant has ended, or the host was
//! restarted.

use super::*;
use space_core::model::LocalCopyRecord;

impl Copied {
    /// The record of the copy.
    fn record_path(&self) -> PathBuf {
        let space = &self.host.lab.auth.config.space_name;
        let state = self.host.node.state_dir();
        LocalCopyRecord::space_dir(&state, space).join(LocalCopyRecord::FILE)
    }

    /// Make the copy look as if it was made in another boot.
    fn change_boot(&self) {
        let path = self.record_path();
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["boot_id"] = "0f3c2a10-1b2c-4d5e-8f90-0a1b2c3d4e5f".into();
        fs::write(&path, record.to_string()).unwrap();
    }

    fn kept(&self, path: &str) -> Vec<u8> {
        fs::read(self.path().join(".kleya/ended").join(path)).unwrap()
    }
}

/// The paths that the status names, without the way to them.
fn named(status: &LocalCopyStatus) -> Vec<&str> {
    let problems = status.problems.iter();
    let kept = problems.filter(|it| it.reason == CopyProblemReason::Kept);
    kept.map(|it| it.path.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_were_made_without_a_daemon_reach_the_bucket() {
    let lab = Lab::new(0xb1).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write("agent-1/early", b"early");
    copied.write("agent-1/gone", b"gone");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    copied.kill().await;
    copied.write_edits();
    fs::remove_file(copied.file("agent-1/gone")).unwrap();
    copied.host.spawn();
    assert_eq!(copied.copy().await.state, LocalCopyState::Left);
    // Neither another place nor a mount can take its place.
    let mut elsewhere = copied.request("agent-1").await;
    if let SpaceIpcRequest::AttachGrant { mountpoint, .. } = &mut elsewhere {
        *mountpoint = Some(copied.dir.path().join("other").display().to_string());
    }
    let said = error_of(copied.host.ipc(elsewhere).await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("attach the Space as a local copy"), "{said}");
    let said = error_of(
        copied.host.deliver_grant().await,
        SpaceIpcErrorCode::Invalid,
    );
    assert!(said.contains("--discard"), "{said}");

    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Ready);
    assert!(status.copying.is_empty() && status.last_pass_at.is_some());
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    // A daemon that flushes has read them, also without being asked for a pass.
    copied.host.flush().await.unwrap();
    let wanted = files(&[EDITS[0], EDITS[1], ("early", b"early")]);
    assert_eq!(committed(&lab).await, wanted);
    copied.write("agent-1/later", b"later");
    assert!(!is_retained(&copied.end(false, false, false).await));
    assert!(committed(&lab).await.contains_key("later"));
    assert!(!copied.path().exists());
    copied.stop().await;
}

/// The attach names one workspace, and the others that the host holds come as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_was_being_made_is_completed() {
    let lab = Lab::new(0xb2).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    let second = copied.host.attach(&name("agent-2"), false).await;
    assert_eq!(second, SpaceIpcResponse::Ok);
    copied.kill().await;
    copied.host.spawn();
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let status = copied.copy().await;
    assert_eq!(status.copying, BTreeSet::from([name("agent-2")]));
    copied.copy_in().await;
    assert!(copied.file("agent-2").is_dir());
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

/// The disk can have an older version then, so no pass may read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_restart_of_the_host_the_store_is_copied_in_anew() {
    let lab = Lab::new(0xb3).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write("agent-1/a.txt", b"stored");
    copied.write("agent-1/b.txt", b"stored too");
    copied.tend().await;
    for round in 1..=2 {
        copied.kill().await;
        copied.write("agent-1/a.txt", b"old");
        fs::remove_file(copied.file("agent-1/b.txt")).unwrap();
        copied.change_boot();
        copied.host.spawn();
        assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
        copied.copy_in().await;
        assert_eq!(copied.read("agent-1/a.txt"), b"stored");
        assert_eq!(copied.read("agent-1/b.txt"), b"stored too");
        assert_eq!(copied.kept(&format!("kept-{round}/a.txt")), b"old");
        let status = copied.copy().await;
        assert_eq!(status.problem_count, round, "{:?}", status.problems);
        let kept = format!(".kleya/ended/kept-{round}/a.txt");
        assert!(named(&status).contains(&kept.as_str()), "{status:?}");
    }
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let wanted = files(&[("a.txt", b"stored"), ("b.txt", b"stored too")]);
    assert_eq!(committed(&lab).await, wanted);

    let said = io_error(copied.end(false, false, false).await);
    assert!(said.contains("kept-1/a.txt"), "{said}");
    is_retained(&copied.end(true, false, true).await);
    assert!(!copied.path().exists());
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_grant_takes_the_last_edits_and_deletes_the_files() {
    let lab = Lab::new(0xb4).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.outlive_the_grant().await;
    assert!(!copied.path().exists());
    assert_eq!(copied.copy_if_any().await, None);
    assert_eq!(committed(&lab).await, Files::new());
    copied.restart().await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(copied.read("agent-1/b.txt"), b"two");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_the_end_of_a_grant_could_not_store_stays_and_is_named() {
    let lab = Lab::new(0xb5).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    copied.outlive_the_grant().await;
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Kept);
    assert_eq!(named(&status), [".kleya/ended/ws/agent-1/b.txt"]);
    set_mode(&copied.path().join(".kleya/ended/ws/agent-1/b.txt"), 0o600);

    // The next grant goes on beside it.
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    assert!(!copied.file("agent-1/b.txt").exists());
    assert_eq!(named(&copied.copy().await), [".kleya/ended/kept-1/b.txt"]);
    assert_eq!(copied.kept("kept-1/b.txt"), b"two");
    // Its user puts it back.
    let kept = copied.path().join(".kleya/ended/kept-1/b.txt");
    fs::rename(kept, copied.file("agent-1/b.txt")).unwrap();
    assert!(!is_retained(&copied.end(false, false, false).await));
    assert!(!copied.path().exists());
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_copy_can_be_given_up_without_a_grant_and_a_key() {
    let lab = Lab::new(0xb6).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.kill().await;
    copied.host.spawn();
    let refused = copied.end(false, false, false).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    assert!(!is_retained(&copied.end(true, true, true).await));
    assert!(!copied.path().exists());
    copied.begin_anew().await;
    assert_eq!(copied.copy_if_any_left().await, None);
    assert_eq!(copied.host.deliver_grant().await, SpaceIpcResponse::Ok);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_without_its_store_is_not_read() {
    let lab = Lab::new(0xb7).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.kill().await;
    let space = &lab.auth.config.space_name;
    let store = LocalStoreRecord::store_dir(&copied.host.node.state_dir(), space);
    fs::remove_dir_all(store).unwrap();
    copied.host.spawn();
    let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("local store is gone"), "{said}");
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    is_retained(&copied.end(true, true, true).await);
    assert!(!copied.path().exists());
    copied.stop().await;
}

/// The files are gone, and that is no deletion by a program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_whose_directory_is_gone_empties_no_workspace() {
    let lab = Lab::new(0xb8).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.tend().await;
    copied.kill().await;
    let away = copied.dir.path().join("deleted");
    set_mode(&copied.path(), 0o700);
    fs::rename(copied.path(), &away).unwrap();
    copied.host.spawn();
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

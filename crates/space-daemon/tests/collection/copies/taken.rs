//! A workspace of a copy that another host takes.

use super::*;

impl Copied {
    /// Have the daemon find out that another host has the workspace.
    async fn find_out(&self) {
        self.host.lab.clock.advance(60);
        self.host.heartbeat().await;
    }

    /// Where the files of the first workspace are that this copy has lost.
    fn lost(&self) -> PathBuf {
        let dir = self.path().join("ws/.quarantine");
        let mut names: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(names.len(), 1, "{names:?}");
        names.remove(0).unwrap().path()
    }

    fn has_lost(&self) -> bool {
        let dir = self.path().join("ws/.quarantine");
        fs::read_dir(dir).is_ok_and(|mut names| names.next().is_some())
    }
}

/// The last edits were seen by no pass, and one of them does not even show in the times.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_brings_the_last_edits_into_quarantine() {
    let lab = Lab::new(0xc1).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.tend().await;
    copied.write("agent-1/a.txt", b"unseen");
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    assert!(!copied.file("agent-1").exists());
    let lost = copied.lost();
    assert_eq!(fs::read(lost.join("a.txt")).unwrap(), b"unseen");
    let wanted = files(&[("a.txt", b"unseen"), EDITS[1]]);
    assert_eq!(copied.host.quarantined_files().await, [wanted]);
    error_of(copied.flush("agent-1").await, SpaceIpcErrorCode::Fenced);
    assert_eq!(committed(&lab).await, Files::new());

    // Everything is in the bucket, so nothing has to stay.
    copied.end(false, false, false).await;
    assert!(!copied.path().exists());
    copied.stop().await;
    other.stop().await;
}

/// It goes on in the directory that it is in, and its files are named and kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_program_writes_after_a_takeover_stays_on_the_disk() {
    let lab = Lab::new(0xc2).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    let dir = fs::File::open(copied.file("agent-1")).unwrap();
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    let link = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&dir));
    fs::write(Path::new(&link).join("a.txt"), b"after").unwrap();
    copied.tend().await;
    assert_eq!(copied.host.quarantined_files().await, [files(&EDITS)]);
    assert_eq!(fs::read(copied.lost().join("a.txt")).unwrap(), b"after");

    let said = io_error(copied.end(false, false, false).await);
    assert!(said.contains(".kleya/ended/ws/agent-1/a.txt"), "{said}");
    let kept = copied.path().join(".kleya/ended/ws/agent-1/a.txt");
    assert_eq!(fs::read(kept).unwrap(), b"after");
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_was_taken_is_attached_again_with_the_newer_files() {
    let lab = Lab::new(0xc3).await;
    for has_edits in [true, false] {
        let copied = Copied::ready(&lab).await;
        copied.write("agent-1/a.txt", b"one");
        assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
        if has_edits {
            copied.write("agent-1/a.txt", b"mine");
        }
        let other = lab.host().await;
        other.hold(true).await;
        other.write("agent-1/a.txt", b"newer").await;
        other.flush().await.unwrap();
        copied.find_out().await;
        assert!(!copied.file("agent-1").exists());
        assert_eq!(copied.has_lost(), has_edits);
        assert_eq!(copied.copy().await.problem_count, 0);

        // The other host has it, so it has to be taken over.
        let again = copied.host.attach(&lab.ws, false).await;
        assert!(matches!(again, SpaceIpcResponse::Error { .. }), "{again:?}");
        assert_eq!(
            copied.host.attach(&lab.ws, true).await,
            SpaceIpcResponse::Ok
        );
        copied.copy_in().await;
        assert_eq!(copied.read("agent-1/a.txt"), b"newer");
        assert!(!copied.has_lost());
        copied.write("agent-1/a.txt", b"mine again");
        assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
        assert_eq!(committed(&lab).await["a.txt"], b"mine again");
        copied.end(false, false, false).await;
        assert!(!copied.path().exists());
        copied.stop().await;
        other.stop().await;
    }
}

/// What is copied in was planned from the files that this host had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_was_taken_while_it_waits_is_copied_in_as_it_is_now() {
    let lab = Lab::new(0xc4).await;
    let copied = Copied::idle(&lab, &["agent-1"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let other = lab.host().await;
    other.hold(true).await;
    other.write("agent-1/a.txt", b"newer").await;
    other.flush().await.unwrap();
    copied.find_out().await;
    assert_eq!(copied.copy().await.copying, BTreeSet::new());
    let again = copied.host.attach(&lab.ws, true).await;
    assert_eq!(again, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(copied.read("agent-1/a.txt"), b"newer");
    assert_eq!(committed(&lab).await, files(&[("a.txt", b"newer")]));
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_of_one_workspace_does_not_stop_the_others() {
    let lab = Lab::new(0xc5).await;
    let copied = Copied::ready(&lab).await;
    let second = copied.host.attach(&name("agent-2"), false).await;
    assert_eq!(second, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.write_edits();
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    copied.write("agent-2/mine", b"mine");
    copied.tend().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(copied.flush("agent-2").await, SpaceIpcResponse::Ok);
    error_of(copied.flush("agent-1").await, SpaceIpcErrorCode::Fenced);
    assert_eq!(copied.release("agent-2").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.host.quarantined_files().await, [files(&EDITS)]);
    copied.end(false, false, false).await;
    assert!(!copied.path().exists());
    copied.stop().await;
    other.stop().await;
}

/// The daemon learns of it only when it is there again, and finds edits that no pass had seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_made_without_a_daemon_end_in_quarantine_if_another_host_has_the_workspace() {
    let lab = Lab::new(0xc6).await;
    for has_edits in [true, false] {
        let mut copied = Copied::ready(&lab).await;
        copied.write_edits();
        assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
        copied.kill().await;
        if has_edits {
            copied.write("agent-1/late", b"late");
        }
        let other = lab.host().await;
        other.hold(true).await;
        other.write("agent-1/a.txt", b"newer").await;
        other.flush().await.unwrap();
        lab.clock.advance(60);
        copied.host.spawn();
        let refused = copied.mount("agent-1").await;
        let is_refused = matches!(refused, SpaceIpcResponse::Error { .. });
        assert!(is_refused, "{refused:?}");
        assert!(!copied.file("agent-1").exists());
        // They would be in the way of the files that this has asked for.
        assert!(!copied.has_lost());
        if has_edits {
            let late = files(&[EDITS[0], EDITS[1], ("late", b"late")]);
            assert_eq!(copied.host.quarantined_files().await, [late]);
        }
        assert_eq!(committed(&lab).await["a.txt"], b"newer");
        copied.end(false, false, false).await;
        assert!(!copied.path().exists());
        copied.stop().await;
        other.stop().await;
    }
}

/// A lease that cannot be checked says nothing against taking edits into the store of this host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passes_go_on_while_the_lease_cannot_be_checked() {
    let lab = Lab::new(0xc7).await;
    let copied = Copied::ready(&lab).await;
    copied.host.line.before_each(|_| async { Act::Fail });
    copied.write_edits();
    copied.host.lab.clock.advance(3_600);
    copied.tend().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    copied.host.line.clear();
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    assert_eq!(copied.host.quarantined_files().await, [files(&EDITS)]);
    copied.stop().await;
    other.stop().await;
}

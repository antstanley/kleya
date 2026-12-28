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

/// Nothing says that others wait when the takeover ends the copying in of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_workspace_is_copied_in_soon_after_one_was_taken_meanwhile() {
    let lab = Lab::new(0xcc).await;
    let first = lab.host().await;
    first.hold(false).await;
    first.write("agent-1/a", &content(7)).await;
    is_retained(&first.unmount().await);

    let copied = Copied::idle(&lab, &["agent-1", "agent-2"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.host.line.before_each(|request| async move {
        if request.key.contains("packlets/") {
            return Act::Fail;
        }
        Act::Go
    });
    copied.copy_repository().await;
    let daemon = Arc::clone(copied.host.daemon().daemon());
    let copying = tokio::spawn(async move { daemon.tend_local_copy().await });
    while copied.copy().await.last_error.is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(copied.mount("agent-2").await, SpaceIpcResponse::Ok);
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;

    let gap = copying.await.unwrap();
    assert_eq!(gap, Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS));
    let waiting = BTreeSet::from([name("agent-2")]);
    assert_eq!(copied.copy().await.copying, waiting);
    copied.tend().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert!(copied.file("agent-2").exists());
    assert!(!copied.file("agent-1").exists());
    copied.stop().await;
    first.stop().await;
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

/// The files cannot be read at first. Until they are, the workspace is not given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_could_not_be_read_yet_are_not_given_up_with_the_workspace() {
    let lab = Lab::new(0xca).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    copied.kill().await;
    copied.write("agent-1/late", b"late");
    let second = copied.file(".quarantine/agent-1@epoch-1");
    set_mode(&copied.path().join("ws"), 0o755);
    fs::create_dir_all(&second).unwrap();
    let other = lab.host().await;
    other.hold(true).await;
    copied.host.spawn();
    let refused = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(refused.contains("in two places"), "{refused}");
    copied.find_out().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Left);
    assert_eq!(copied.read("agent-1/late"), b"late");
    // Nothing is copied in beside it, and no lease is taken for that.
    let refused = io_error(copied.host.attach(&name("agent-2"), false).await);
    assert!(refused.contains("was not read yet"), "{refused}");
    assert_eq!(copied.host.leased().await.len(), 1);

    fs::remove_dir(&second).unwrap();
    let refused = copied.mount("agent-1").await;
    let is_refused = matches!(refused, SpaceIpcResponse::Error { .. });
    assert!(is_refused, "{refused:?}");
    let late = files(&[EDITS[0], EDITS[1], ("late", b"late")]);
    assert_eq!(copied.host.quarantined_files().await, [late]);
    copied.end(false, false, false).await;
    assert!(!copied.path().exists());
    copied.stop().await;
    other.stop().await;
}

/// A lease that cannot be checked says nothing against taking edits into the store of this host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passes_go_on_while_the_lease_cannot_be_checked() {
    let lab = Lab::new(0xc7).await;
    let copied = Copied::ready(&lab).await;
    copied.host.line.before_each(|_| async { Act::Fail });
    copied.write_edits();
    // The workspace is paused after that, which holds back the writes of a mount.
    copied.find_out().await;
    copied.host.lab.clock.advance(3_600);
    copied.host.heartbeat().await;
    copied.write("agent-1/late", b"late");
    copied.tend().await;
    let status = copied.copy().await;
    assert_eq!(
        (status.state, status.problem_count),
        (LocalCopyState::Ready, 0)
    );
    copied.host.line.clear();
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    let wanted = files(&[EDITS[0], EDITS[1], ("late", b"late")]);
    assert_eq!(copied.host.quarantined_files().await, [wanted]);
    copied.stop().await;
    other.stop().await;
}

/// A program that has a file mapped does not notice that it has moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_through_a_mapping_after_a_takeover_stays_on_the_disk() {
    let lab = Lab::new(0xc8).await;
    let copied = Copied::ready(&lab).await;
    copied.write("agent-1/a.txt", b"0bc");
    let mut program = Mapped::new(&copied.file("agent-1/a.txt"));
    program.write('1');
    copied.tend().await;
    program.write('2');
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    let stored = copied.host.quarantined_files().await;
    assert_eq!(stored, [files(&[("a.txt", b"2bc")])]);
    program.write('3');
    let said = io_error(copied.end(false, false, false).await);
    assert!(said.contains(".kleya/ended/ws/agent-1/a.txt"), "{said}");
    assert_eq!(copied.kept("ws/agent-1/a.txt"), b"3bc");
    drop(program);
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

/// Its worktree goes, and what was committed and staged is in quarantine with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_and_the_index_of_a_lost_workspace_are_in_quarantine() {
    let lab = Lab::new(0xc9).await;
    let copied = Copied::ready(&lab).await;
    copied.add_worktree();
    copied.write_edits();
    copied.git("ws/agent-1", &["add", "a.txt"]);
    copied.git("ws/agent-1", &["commit", "-qm", "one"]);
    let head = copied.git("ws/agent-1", &["rev-parse", "HEAD"]);
    copied.git("ws/agent-1", &["add", "b.txt"]);
    let staged = copied.git("ws/agent-1", &["rev-parse", ":b.txt"]);
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    assert!(!copied.path().join("repo/.git/worktrees/agent-1").exists());
    assert_eq!(copied.git("repo", &["rev-parse", "agent-1"]), head);
    copied.git("repo", &["fsck", "--strict"]);
    let vfs = copied.host.daemon().daemon().vfs().await.unwrap();
    for object in [&head, &staged] {
        let (dir, name) = object.split_at(2);
        let path = format!("repo/.git/objects/{dir}/{name}");
        assert!(vfs.lookup_rel_path(&path).unwrap().is_some(), "no {path}");
    }
    // Git says that the branch still has the commit, so the quarantine can go.
    let listed = copied.host.listed().await;
    assert_eq!(
        copied.host.delete_listed(&listed).await,
        SpaceIpcResponse::Ok
    );
    assert_eq!(copied.git("repo", &["rev-parse", "agent-1"]), head);
    copied.end(false, false, false).await;
    assert!(!copied.path().exists());
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_is_deleted_with_its_files_on_the_disk() {
    let lab = Lab::new(0xca).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    let other = lab.host().await;
    other.hold(true).await;
    copied.find_out().await;
    fs::write(copied.lost().join("b.txt"), b"after").unwrap();
    let listed = copied.host.listed().await;
    assert_eq!(
        copied.host.delete_listed(&listed).await,
        SpaceIpcResponse::Ok
    );
    assert!(!copied.has_lost());
    assert_eq!(copied.kept("kept-1/b.txt"), b"after");
    assert!(!copied.path().join(".kleya/ended/kept-1/a.txt").exists());
    assert_eq!(named(&copied.copy().await), [".kleya/ended/kept-1/b.txt"]);
    is_retained(&copied.end(true, false, true).await);
    copied.stop().await;
    other.stop().await;
}

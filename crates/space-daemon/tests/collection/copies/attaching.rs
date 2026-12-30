//! Workspaces that are copied in, and what a copy is refused for.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_brings_what_programs_did_in_a_copy_to_the_bucket() {
    let lab = Lab::new(0x71).await;
    let copied = Copied::ready(&lab).await;
    let status = copied.copy().await;
    assert_eq!(status.path, copied.path().display().to_string());
    assert_eq!(
        (status.files, status.bytes),
        (status.files_total, status.bytes_total)
    );
    assert_eq!((status.problem_count, &status.last_error), (0, &None));

    copied.write_edits();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));

    // The size stays, and a program has set the time back.
    let file = copied.file("agent-1/a.txt");
    let before = fs::metadata(&file).unwrap().modified().unwrap();
    copied.write("agent-1/a.txt", b"eno");
    let open = fs::File::options().write(true).open(&file).unwrap();
    open.set_modified(before).unwrap();
    fs::rename(copied.file("agent-1/b.txt"), copied.file("agent-1/c.txt")).unwrap();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let wanted = files(&[("a.txt", b"eno"), ("c.txt", b"two")]);
    assert_eq!(committed(&lab).await, wanted);
    assert!(copied.copy().await.last_pass_at.is_some());
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_there_only_once_all_of_it_is() {
    let lab = Lab::new(0x72).await;
    let other = lab.host().await;
    other.hold(false).await;
    let big = content(1).repeat(400);
    other.write("agent-1/big", &big).await;
    other.write("agent-1/sub/small", b"theirs").await;
    assert!(matches!(
        other.unmount().await,
        SpaceIpcResponse::Unmounted { .. }
    ));

    let copied = Copied::idle(&lab, &["agent-1"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Copying);
    assert_eq!(status.copying, BTreeSet::from([name("agent-1")]));
    assert!(!copied.file("agent-1").exists());
    let said = io_error(copied.flush("agent-1").await);
    assert!(said.contains("still being copied in"), "{said}");
    let said = io_error(copied.release("agent-1").await);
    assert!(said.contains("still being copied in"), "{said}");
    let said = io_error(copied.exec_env().await);
    assert!(said.contains("still being copied in"), "{said}");

    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/big")).unwrap(), big);
    assert_eq!(
        fs::read(copied.file("agent-1/sub/small")).unwrap(),
        b"theirs"
    );
    match copied.exec_env().await {
        SpaceIpcResponse::ExecEnv { mountpoint, .. } => {
            assert_eq!(mountpoint, Some(copied.path().display().to_string()));
        }
        other => panic!("expected an environment, got {other:?}"),
    }
    // Nothing has changed, so nothing is stored anew.
    let before = lab.stored_lease().await.unwrap().root_snapshot;
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(lab.stored_lease().await.unwrap().root_snapshot, before);
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_join_a_copy_and_leave_it() {
    let lab = Lab::new(0x73).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    let second = name("agent-2");
    assert_eq!(
        copied.host.attach(&second, false).await,
        SpaceIpcResponse::Ok
    );
    // Programs go on in the first one, and it can be flushed.
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.write("agent-2/theirs", b"three");
    copied.write("agent-1/late", b"four");

    assert_eq!(copied.release("agent-2").await, SpaceIpcResponse::Ok);
    assert!(!copied.file("agent-2").exists());
    assert!(!copied.path().join("repo/.git/worktrees/agent-2").exists());
    assert_eq!(copied.host.leased().await, [name("agent-1")]);
    assert_eq!(fs::read(copied.file("agent-1/late")).unwrap(), b"four");
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);

    // It comes back with what it had.
    assert_eq!(
        copied.host.attach(&second, false).await,
        SpaceIpcResponse::Ok
    );
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-2/theirs")).unwrap(), b"three");
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_and_staged_files_of_a_copy_reach_the_bucket() {
    let lab = Lab::new(0x74).await;
    let mut copied = Copied::ready(&lab).await;
    copied.add_worktree();
    copied.write_edits();
    let git = |args: &[&str]| copied.git("ws/agent-1", args);
    git(&["add", "a.txt"]);
    git(&["-c", "commit.gpgsign=false", "commit", "-m", "one"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["add", "b.txt"]);
    let staged = git(&["rev-parse", ":b.txt"]);
    let branch = git(&["branch", "--show-current"]);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let lease = lab.stored_lease().await.unwrap();
    let (bucket, keys) = (lab.disk.as_ref(), lab.seen());
    let linked = linked_files_of(bucket, &keys, &lease.root_snapshot).await;
    let linked = linked.unwrap();
    for object in [&head, &staged] {
        let (dir, name) = object.trim().split_at(2);
        let path = format!("repo/.git/objects/{dir}/{name}");
        assert!(linked.contains_key(&path), "no {path}: {:?}", linked.keys());
    }
    assert!(!is_retained(&copied.end(false, false, false).await));
    assert!(!copied.path().exists());

    // It comes back with the next copy, although the repository is not here any more.
    copied.begin_anew().await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    let git = |args: &[&str]| copied.git("ws/agent-1", args);
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    assert_eq!(git(&["rev-parse", ":b.txt"]), staged);
    assert_eq!(git(&["branch", "--show-current"]), branch);
    git(&["fsck", "--connectivity-only"]);
    copied.stop().await;
}

/// Its branches and commits have to be here first, and nobody else waits for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_whose_commits_are_out_of_reach_holds_up_no_other() {
    let lab = Lab::new(0x77).await;
    let first = Copied::ready(&lab).await;
    first.add_worktree();
    first.write_edits();
    // An object that is too large for the snapshot itself.
    first.write("agent-1/large", &content(7));
    first.git("ws/agent-1", &["add", "."]);
    first.git("ws/agent-1", &["commit", "-qm", "one"]);
    let head = first.git("ws/agent-1", &["rev-parse", "HEAD"]);
    assert_eq!(first.flush("agent-1").await, SpaceIpcResponse::Ok);
    first.end(false, false, false).await;

    // Another host has none of it in its cache.
    let copied = Copied::idle(&lab, &["agent-1", "agent-2"]).await;
    copied.host.line.before_each(|request| async move {
        if request.key.contains("packlets/") {
            return Act::Fail;
        }
        Act::Go
    });
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.mount("agent-2").await, SpaceIpcResponse::Ok);
    while copied.copy().await.copying.contains(&name("agent-2")) {
        copied.tend().await;
    }
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Ready, "{status:?}");
    assert_eq!(
        status.copying,
        BTreeSet::from([name("agent-1")]),
        "{status:?}"
    );
    assert!(status.last_error.is_some(), "{status:?}");
    assert!(!copied.file("agent-1").exists());
    copied.write("agent-2/mine", b"mine");
    assert_eq!(copied.flush("agent-2").await, SpaceIpcResponse::Ok);
    // It waits before it is tried again, and passes run meanwhile. On a slow machine the wait can
    // be over by now. Then one more attempt fails, and the next wait has just begun.
    let mut has_waited = false;
    for _ in 0..3 {
        has_waited |= copied.tend().await > Duration::ZERO;
    }
    assert!(has_waited);

    copied.host.line.clear();
    Box::pin(copied.host.daemon().daemon().apply_contributions()).await;
    copied.copy_in().await;
    assert_eq!(copied.copy().await.last_error, None);
    assert_eq!(copied.git("ws/agent-1", &["rev-parse", "HEAD"]), head);
    assert_eq!(copied.git("ws/agent-1", &["status", "--porcelain"]), "");
    assert_eq!(fs::read(copied.file("agent-2/mine")).unwrap(), b"mine");
    copied.stop().await;
    first.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_needs_a_grant_that_is_limited_to_what_the_host_holds() {
    let lab = Lab::new(0x75).await;
    let mut copied = Copied::idle(&lab, &[]).await;
    let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("limited to workspaces"), "{said}");
    assert!(!copied.path().exists());
    assert_eq!(lab.stored_lease().await, None);

    copied.host.limited_to = vec![name("agent-1")];
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.write_edits();
    copied.host.limited_to = vec![name("agent-2")];
    let said = error_of(copied.mount("agent-2").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("holds workspace 'agent-1'"), "{said}");
    // The last grant goes on.
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_stays_what_it_is_and_where_it_is() {
    let lab = Lab::new(0x76).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    let mut elsewhere = copied.request("agent-1").await;
    if let SpaceIpcRequest::AttachGrant { mountpoint, .. } = &mut elsewhere {
        *mountpoint = Some(copied.dir.path().join("other").display().to_string());
    }
    let said = error_of(copied.host.ipc(elsewhere).await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("is already a local copy at"), "{said}");
    // Without a mount, and with one.
    let said = error_of(
        copied.host.deliver_grant().await,
        SpaceIpcErrorCode::Invalid,
    );
    assert!(said.contains("is already a local copy at"), "{said}");
    copied.host.mountpoint = Some(copied.path().display().to_string());
    let said = error_of(
        copied.host.deliver_grant().await,
        SpaceIpcErrorCode::Invalid,
    );
    assert!(said.contains("is already a local copy at"), "{said}");

    // The same once more renews the grant, and leaves the files alone.
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"one");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_with_files_is_not_taken_for_a_copy() {
    let lab = Lab::new(0x77).await;
    let copied = Copied::idle(&lab, &["agent-1"]).await;
    fs::create_dir(copied.path()).unwrap();
    fs::write(copied.path().join("mine"), b"mine").unwrap();
    let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("empty"), "{said}");
    assert_eq!(fs::read(copied.path().join("mine")).unwrap(), b"mine");
    assert_eq!(lab.stored_lease().await, None);
    fs::remove_file(copied.path().join("mine")).unwrap();
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mounted_space_does_not_become_a_copy() {
    let lab = Lab::new(0x78).await;
    let mut copied = Copied::idle(&lab, &["agent-1"]).await;
    copied.host.mountpoint = Some(copied.dir.path().join("mount").display().to_string());
    assert_eq!(copied.host.deliver_grant().await, SpaceIpcResponse::Ok);
    let refused = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(refused.contains("mounted"), "{refused}");
    assert!(!copied.path().exists());
    assert_eq!(copied.copy_if_any().await, None);
    copied.stop().await;
}

/// Its passes would take the files for edits, and store them for whoever reads that Space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_is_not_made_inside_another_one() {
    let lab = Lab::new(0x79).await;
    let copied = Copied::ready(&lab).await;
    let inside = copied.file("agent-1/deep");
    fs::create_dir(&inside).unwrap();
    let link = copied.dir.path().join("link");
    std::os::unix::fs::symlink(&inside, &link).unwrap();
    let second = Lab::new(0x7a).await;
    let mut nested = Copied::idle(&second, &["agent-1"]).await;
    for place in [inside.join("work"), inside, link.join("work")] {
        nested.at = Some(place.clone());
        let said = error_of(nested.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
        assert!(said.contains("inside the local copy"), "{said}");
        assert_eq!(second.stored_lease().await, None);
    }
    nested.stop().await;
    copied.stop().await;
}

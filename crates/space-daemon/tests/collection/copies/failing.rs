//! Files that cannot be stored, a bucket that does not answer, and a copy that is gone.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_names_what_it_cannot_store_and_stores_the_rest() {
    let lab = Lab::new(0x81).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    let said = io_error(copied.flush("agent-1").await);
    assert!(said.contains("ws/agent-1/b.txt"), "{said}");
    assert_eq!(committed(&lab).await, files(&EDITS[..1]));
    let status = copied.copy().await;
    assert_eq!(status.problem_count, 1);
    assert_eq!(status.problems[0].path, "ws/agent-1/b.txt");
    assert_eq!(status.problems[0].reason, CopyProblemReason::Unreadable);

    set_mode(&copied.file("agent-1/b.txt"), 0o600);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    assert_eq!(copied.copy().await.problem_count, 0);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_problem_in_one_workspace_does_not_fail_another() {
    let lab = Lab::new(0x82).await;
    let copied = Copied::ready(&lab).await;
    assert_eq!(
        copied.host.attach(&name("agent-2"), false).await,
        SpaceIpcResponse::Ok
    );
    copied.copy_in().await;
    copied.write_edits();
    copied.write("agent-2/locked", b"secret");
    set_mode(&copied.file("agent-2/locked"), 0);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let said = io_error(copied.release("agent-2").await);
    assert!(said.contains("ws/agent-2/locked"), "{said}");
    // Nothing of it has ended.
    assert!(copied.file("agent-2/locked").exists());
    assert_eq!(copied.host.leased().await.len(), 2);
    set_mode(&copied.file("agent-2/locked"), 0o600);
    assert_eq!(copied.release("agent-2").await, SpaceIpcResponse::Ok);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copying_in_waits_for_a_bucket_that_does_not_answer() {
    let lab = Lab::new(0x83).await;
    let other = lab.host().await;
    other.hold(false).await;
    other.write("agent-1/a", &content(7)).await;
    assert!(matches!(
        other.unmount().await,
        SpaceIpcResponse::Unmounted { .. }
    ));

    let copied = Copied::idle(&lab, &["agent-1", "agent-2"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.host.line.before_each(|_| async { Act::Fail });
    copied.copy_repository().await;
    let daemon = Arc::clone(copied.host.daemon().daemon());
    let copying = tokio::spawn(async move { daemon.tend_local_copy().await });
    while copied.copy().await.last_error.is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(copied.copy().await.state, LocalCopyState::Copying);
    assert!(!copied.file("agent-1").exists());

    // Only the content is still missing. The same command again goes on waiting for it, and so
    // does one for a further workspace.
    copied.host.line.before_each(|request| async move {
        if request.key.contains("packlets/") {
            return Act::Fail;
        }
        Act::Go
    });
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.mount("agent-2").await, SpaceIpcResponse::Ok);
    let both = BTreeSet::from([name("agent-1"), name("agent-2")]);
    assert_eq!(copied.copy().await.copying, both);
    copied.host.line.clear();
    copying.await.unwrap();
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/a")).unwrap(), content(7));
    assert_eq!(copied.copy().await.last_error, None);
    copied.stop().await;
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_fails_leaves_no_file_and_no_lease() {
    let lab = Lab::new(0x84).await;
    let copied = Copied::idle(&lab, &["agent-1"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    // A program has put something where the workspace has to go.
    set_mode(&copied.path().join("ws"), 0o700);
    fs::create_dir(copied.file("agent-1")).unwrap();
    copied.write("agent-1/mine", b"mine");
    copied.copy_repository().await;
    copied.tend().await;
    let status = copied.copy().await;
    assert!(status.last_error.is_some());
    assert_eq!(status.failed, BTreeSet::from([name("agent-1")]));
    assert!(status.copying.is_empty());
    assert_eq!(copied.host.leased().await, []);
    assert_eq!(
        lab.stored_lease().await.map(|lease| lease.holder),
        Some(None)
    );
    assert_eq!(fs::read(copied.file("agent-1/mine")).unwrap(), b"mine");
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_is_gone_deletes_nothing() {
    let lab = Lab::new(0x85).await;
    let copied = Copied::ready(&lab).await;
    copied.write_edits();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    // It is in the store, and not in the bucket.
    copied.write("agent-1/c.txt", b"three");
    copied.tend().await;
    let moved = copied.dir.path().join("moved");
    set_mode(&copied.path(), 0o700);
    fs::rename(copied.path(), &moved).unwrap();
    copied.tend().await;
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Failing);
    assert!(status.last_error.is_some());
    let refused = copied.flush("agent-1").await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    // The pass was cut short, so no flush may read what it has left in the store.
    copied.host.flush().await.unwrap_err();
    assert_eq!(
        copied.host.read("agent-1/a.txt").await,
        Some(b"one".to_vec())
    );
    assert_eq!(committed(&lab).await, files(&EDITS));

    fs::rename(&moved, copied.path()).unwrap();
    copied.tend().await;
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let wanted = files(&[EDITS[0], EDITS[1], ("c.txt", b"three")]);
    assert_eq!(committed(&lab).await, wanted);
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_has_failed_begins_again_with_the_next_attach() {
    let lab = Lab::new(0x86).await;
    let other = lab.host().await;
    other.hold(false).await;
    other.write("agent-1/a", &content(7)).await;
    assert!(matches!(
        other.unmount().await,
        SpaceIpcResponse::Unmounted { .. }
    ));
    let backup = lab.backup().await;
    let copied = Copied::idle(&lab, &["agent-1"]).await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    let packlet = lab.packlet_with(&content(7)).await;
    lab.delete(&packlet).await;
    copied.copy_repository().await;
    copied.tend().await;
    let status = copied.copy().await;
    assert_eq!(status.state, LocalCopyState::Failed, "{status:?}");
    assert!(!copied.path().exists());
    assert_eq!(copied.host.leased().await, []);

    let (meta, bytes) = backup.iter().find(|(meta, _)| meta.key == packlet).unwrap();
    lab.put_back(meta, bytes).await;
    assert_eq!(
        copied.host.attach(&lab.ws, false).await,
        SpaceIpcResponse::Ok
    );
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/a")).unwrap(), content(7));
    copied.stop().await;
    other.stop().await;
}

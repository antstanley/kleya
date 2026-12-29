//! What becomes of commits when a Space is unmounted, or has no workspace.

use super::*;

impl Host {
    pub(super) async fn unmount(&self, force: bool) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force,
            offline: false,
            discard: false,
        })
        .await
    }
}

const COMMIT_THAT_CANNOT_BE_READ: &str = "
    git -C ws/agent-1 commit -q --allow-empty -m two
    cp repo/.git/config artifacts/config
    echo '[broken' >> repo/.git/config";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmount_that_cannot_store_commits_changes_nothing() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE6);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    a.sh(COMMIT_THAT_CANNOT_BE_READ).await;
    let refused = a.unmount(false).await;
    let SpaceIpcResponse::Error { reason, .. } = refused else {
        panic!("unmounted without the commit: {refused:?}");
    };
    assert!(reason.contains("commits"), "{reason}");
    // The repository can be repaired, because it is still there.
    a.sh("mv artifacts/config repo/.git/config; echo more > ws/agent-1/more.txt")
        .await;
    let unmounted = a.unmount(false).await;
    assert!(
        matches!(unmounted, SpaceIpcResponse::Unmounted { .. }),
        "{unmounted:?}"
    );
    b.attach("agent-1", false).await;
    b.prints("git -C ws/agent-1 log -1 --format=%s main", "two")
        .await;
    b.stop().await;
    a.node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_unmount_keeps_commits_that_cannot_be_stored() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE8);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    a.sh(COMMIT_THAT_CANNOT_BE_READ).await;
    let unmounted = a.unmount(true).await;
    let SpaceIpcResponse::Unmounted {
        store_retained,
        durability,
        ..
    } = unmounted
    else {
        panic!("a forced unmount failed: {unmounted:?}");
    };
    let durability = durability.unwrap();
    assert!(store_retained && durability.shared.is_pending());
    assert!(durability
        .unpublished_areas
        .contains(&UnpublishedArea::Repo));
    a.node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_from_a_time_without_a_workspace_go_with_the_next() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE9);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh("echo one > ws/agent-1/one.txt").await;
    a.flush("agent-1").await;
    a.release("agent-1").await;
    let commit = "git -C repo/.git commit-tree -m alone $(git -C repo/.git mktree < /dev/null)";
    a.sh(&format!(
        "git init -q --bare repo/.git; git -C repo/.git update-ref refs/heads/alone $({commit})"
    ))
    .await;
    // Its snapshot is from before there was a repository.
    a.attach("agent-1", false).await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s space/agent-1/alone",
        "alone",
    )
    .await;
    a.stop().await;
    b.stop().await;
}

/// Git reads the repository in the mount for a pass, and the Space shows nothing any more once its
/// grant has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_that_ends_during_a_pass_leaves_no_mount_and_loses_no_commit() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xC7);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.exchange().await;
    for (round, delay_ms) in [0, 5, 20, 60, 150].into_iter().enumerate() {
        a.sh(&format!(
            "cd ws/agent-1; echo {round} | tee new.txt > ../../shared/file
             git add new.txt; git commit -qm round-{round}"
        ))
        .await;
        let daemon = a.daemon.daemon();
        let ends = async {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            lab.clock.advance(11 * 86_400);
            let begun = Instant::now();
            daemon.evict_ended_grant_if_needed().await;
            assert!(begun.elapsed() < STEP_LIMIT / 2, "{:?}", begun.elapsed());
        };
        // It may be done before the end, or be stopped by it.
        let (_, ()) = tokio::join!(Box::pin(daemon.publish_shared()), Box::pin(ends));
        let status = SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        };
        let SpaceIpcResponse::Status {
            mounted,
            stuck_mount,
            lost_writes,
            ..
        } = a.ipc(status).await
        else {
            panic!("expected a status");
        };
        assert!(!mounted && stuck_mount.is_none(), "{delay_ms}");
        assert_eq!(lost_writes, None, "{delay_ms}");

        a.grant(&lab, &[]).await;
        a.attach("agent-1", false).await;
        a.exchange().await;
        b.grant(&lab, &[]).await;
        b.exchange().await;
        b.prints(
            "git -C repo/.git log -1 --format=%s main",
            &format!("round-{round}"),
        )
        .await;
        b.prints(
            "cat shared/file; ls shared",
            &format!("{round}\nclaims\nfile"),
        )
        .await;
    }
    a.stop().await;
    b.stop().await;
}

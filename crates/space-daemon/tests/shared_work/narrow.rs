//! What becomes of commits when a new grant leaves out the workspace that they are stored with.

use super::*;

/// A commit and a staged file that are not stored yet.
const WORK: &str = "
    cd ws/agent-1
    git commit -q --allow-empty -m two
    echo staged > staged.txt
    git add staged.txt";

const BREAK_REPOSITORY: &str =
    "cp repo/.git/config artifacts/config; echo '[broken' >> repo/.git/config";
const REPAIR_REPOSITORY: &str = "mv artifacts/config repo/.git/config";

/// A host whose grant leaves out `agent-1`, with work there that could not be stored.
async fn left_out_with_work(lab: &Lab) -> Host {
    let host = lab.host().await;
    host.attach("agent-1", false).await;
    host.sh(GIT_REPOSITORY).await;
    host.publish("agent-1").await;
    host.sh(WORK).await;
    host.sh(BREAK_REPOSITORY).await;
    host.grant(lab, &["main"]).await;
    assert!(host.shared().await.is_pending());
    host.sh(REPAIR_REPOSITORY).await;
    host
}

async fn assert_unmounts(host: &Host) {
    let unmounted = host.unmount(false).await;
    let SpaceIpcResponse::Unmounted { store_retained, .. } = unmounted else {
        panic!("everything is stored: {unmounted:?}");
    };
    assert!(!store_retained);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_are_stored_before_a_grant_leaves_out_their_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEA);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    a.sh(WORK).await;
    a.grant(&lab, &["main"]).await;
    let shared = a.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");

    b.follow().await;
    let subject = "git -C repo/.git log -1 --format=%s space/agent-1/main";
    b.prints(subject, "two").await;
    assert_unmounts(&a).await;
    b.attach("agent-1", true).await;
    b.prints("git -C ws/agent-1 status --porcelain", "A  staged.txt")
        .await;
    b.stop().await;
    a.node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_that_cannot_be_stored_stay_with_the_workspace_that_is_left_out() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEB);
    let a = left_out_with_work(&lab).await;
    // The next workspace takes the branches along, but not the index of the first.
    a.attach("main", false).await;
    a.flush("main").await;
    assert!(a.shared().await.is_pending());
    let refused = a.unmount(false).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "unmounted without the index: {refused:?}"
    );
    let unmounted = a.unmount(true).await;
    let SpaceIpcResponse::Unmounted {
        store_retained,
        durability,
        ..
    } = unmounted
    else {
        panic!("a forced unmount failed: {unmounted:?}");
    };
    assert!(store_retained, "the index is lost: {durability:?}");
    assert!(durability.unwrap().shared.is_pending());
    a.node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wider_grant_stores_the_commits_that_a_narrower_one_left() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEC);
    let (a, b) = (left_out_with_work(&lab).await, lab.host().await);
    a.grant(&lab, &["agent-1"]).await;
    a.publish("agent-1").await;
    assert_unmounts(&a).await;
    b.attach("agent-1", false).await;
    b.prints("git -C ws/agent-1 log -1 --format=%s", "two")
        .await;
    b.prints("git -C ws/agent-1 status --porcelain", "A  staged.txt")
        .await;
    b.stop().await;
    a.node.kleyad.stop().await;
}

/// The bucket has all of a contribution that this host has not taken over. If it did so without
/// a grant for the workspace, it could not store that again, and could not end the Space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_taken_over_for_a_workspace_that_the_grant_leaves_out() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xED);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(WORK).await;
    a.release("agent-1").await;

    b.sh(BREAK_REPOSITORY).await;
    b.attach("agent-1", false).await;
    b.grant(&lab, &["main"]).await;
    b.sh(REPAIR_REPOSITORY).await;
    // With a branch, the unmount asks Git what is to be stored.
    let commit = "git -C repo/.git commit-tree -m own $(git -C repo/.git mktree < /dev/null)";
    b.sh(&format!(
        "git -C repo/.git update-ref refs/heads/own $({commit})"
    ))
    .await;
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    b.attach("main", false).await;
    b.publish("main").await;
    assert_eq!(b.shared().await.last_error, None);
    assert_unmounts(&b).await;

    a.attach("agent-1", true).await;
    a.prints("git -C ws/agent-1 log -1 --format=%s main", "two")
        .await;
    a.prints("git -C ws/agent-1 status --porcelain", "A  staged.txt")
        .await;
    a.stop().await;
    b.node.kleyad.stop().await;
}

/// Only the old grant permits publishing `shared/`, and all of the rest is then where every host
/// finds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_data_is_published_before_a_grant_is_limited_to_workspaces() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEF);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo plan > shared/plan.txt; echo built > artifacts/new; mv artifacts/new artifacts/log")
        .await;
    a.grant(&lab, &["agent-1"]).await;
    let shared = a.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    assert!(shared.unpublished.is_empty(), "{shared:?}");
    b.exchange().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s main; cat shared/plan.txt artifacts/log",
        "one\nplan\nbuilt",
    )
    .await;
    // Nothing of it is a contribution as well.
    a.flush("agent-1").await;
    b.follow().await;
    b.prints("ls artifacts; test ! -e artifacts/.ws/agent-1/log", "log")
        .await;
    a.stop().await;
    b.stop().await;
}

/// The branches go on with the workspace that the new grant permits. What the other one still has
/// of them is out of date, and not missing from the bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_that_is_left_out_does_not_wait_for_branches_that_another_one_has() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEE);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("touch -t 202001010000 ws/agent-1/one.txt").await;
    a.publish("agent-1").await;
    a.grant(&lab, &["main"]).await;
    a.attach("main", false).await;
    a.sh("git -C repo/.git branch other main").await;
    // Git would note the time of the file, and goes on without.
    let status = "git -C ws/agent-1 status --porcelain";
    assert_eq!(a.sh(status).await, "");
    a.publish("main").await;

    // It is stored again as soon as a grant permits that.
    a.grant(&lab, &["agent-1", "main"]).await;
    assert!(a.shared().await.is_pending());
    a.flush("agent-1").await;
    a.publish("main").await;
    a.grant(&lab, &["main"]).await;
    a.publish("main").await;
    // Nor does it count when the grant has ended.
    lab.clock.advance(11 * 86_400);
    a.daemon.daemon().evict_ended_grant_if_needed().await;
    let ended = a.shared().await;
    assert_eq!(ended.state, SharedPublicationState::Clean, "{ended:?}");
    a.grant(&lab, &["main"]).await;
    assert_unmounts(&a).await;

    b.grant(&lab, &["agent-1"]).await;
    b.follow().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s space/main/other",
        "one",
    )
    .await;
    b.attach("agent-1", true).await;
    b.prints("git -C ws/agent-1 log -1 --format=%s main", "one")
        .await;
    b.stop().await;
    a.node.kleyad.stop().await;
}

/// A host with a grant for everything only carries on what the last holder contributed. It stays
/// in the snapshots of the workspace, whatever the next grant permits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_carried_contribution_outlasts_a_grant_that_leaves_out_its_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF0);
    let (a, b, c) = (lab.host().await, lab.publisher().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo built > artifacts/new; mv artifacts/new artifacts/log")
        .await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.exchange().await;
    b.sh("echo two > ws/agent-1/two.txt").await;

    b.grant(&lab, &["main"]).await;
    b.attach("main", false).await;
    b.sh("echo x > ws/main/x.txt").await;
    b.publish("main").await;
    let work = "git -C repo/.git log -1 --format=%s space/agent-1/main
                cat artifacts/.ws/agent-1/log";
    c.follow().await;
    c.prints(work, "one\nbuilt").await;

    b.grant(&lab, &[]).await;
    b.exchange().await;
    b.flush("agent-1").await;
    c.follow().await;
    c.prints(work, "one\nbuilt").await;
    b.grant(&lab, &["main"]).await;
    b.release("main").await;
    assert_unmounts(&b).await;

    c.attach("agent-1", true).await;
    c.prints(
        "git -C ws/agent-1 log -1 --format=%s main; cat artifacts/log ws/agent-1/two.txt",
        "one\nbuilt\ntwo",
    )
    .await;
    a.stop().await;
    c.stop().await;
    b.node.kleyad.stop().await;
}

/// A branch that a host only repeated for the next holder was never its own. That it lacks the
/// branch does not say that somebody has deleted it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_carried_branch_stays_when_its_host_is_limited_to_the_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF2);
    let (a, b, c) = (lab.host().await, lab.publisher().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git branch side main").await;
    let main = a.sh("git -C repo/.git rev-parse main").await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.exchange().await;
    b.grant(&lab, &["agent-1"]).await;
    b.follow().await;
    let branches = "git -C repo/.git rev-parse main side";
    b.prints(branches, &format!("{main}\n{main}")).await;
    b.release("agent-1").await;
    c.attach("agent-1", false).await;
    c.prints(branches, &format!("{main}\n{main}")).await;
    for host in [a, b, c] {
        host.stop().await;
    }
}

//! What `jj` ignores in a worktree of each host, through the link that the host makes itself.

use super::*;

const LINK: &str = "readlink repo/.git/worktrees/agent-1/info/exclude";
const TARGET: &str = "../../../info/exclude";
/// Add a file, and one in which macOS keeps attributes, and commit with `jj`.
const COMMIT: &str = "cd ws/agent-1; mkdir -p $name; echo $name > $name/file
    printf '\\0\\5\\26\\7\\0\\2\\0\\0' > $name/._other
    jj commit --quiet -m $name; jj file list -r @-";
const WORKTREE: &str = "git -C repo worktree add -q --orphan -b main ../ws/agent-1
    cd ws/agent-1; jj git init --quiet --colocate";

fn commit(name: &str) -> String {
    format!("name={name}\n{COMMIT}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_host_has_a_link_of_its_own_and_stores_none() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9A);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(WORKTREE).await;
    assert_eq!(a.sh(&commit("one")).await, "one/file");
    assert_eq!(a.sh(LINK).await, TARGET);
    a.publish("agent-1").await;
    assert_eq!(a.shared().await.unpublished, [""; 0]);

    // The snapshot is the same one without it.
    let daemon = a.daemon.daemon();
    let agent = name("agent-1");
    let with = Box::pin(daemon.flush_workspace(&agent)).await.unwrap();
    a.sh("rm -r repo/.git/worktrees/agent-1/info").await;
    let without = Box::pin(daemon.flush_workspace(&agent)).await.unwrap();
    assert_eq!(with, without);
    a.release("agent-1").await;

    b.sh("echo '*.log' >> repo/.git/info/exclude").await;
    b.attach("agent-1", false).await;
    b.prints(LINK, TARGET).await;
    b.sh("touch ws/agent-1/b.log").await;
    b.prints("git -C ws/agent-1 status --porcelain", "").await;
    assert_eq!(b.sh(&commit("two")).await, "one/file\ntwo/file");
    b.sh("cd repo; git worktree repair; git worktree prune; git fsck --strict")
        .await;
    b.publish("agent-1").await;
    b.release("agent-1").await;

    // It comes back where it was deleted, and where it was, it stays.
    for host in [&a, &b] {
        host.attach("agent-1", false).await;
        host.prints(LINK, TARGET).await;
        host.release("agent-1").await;
    }
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_of_the_user_in_its_place_moves_with_the_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9B);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(WORKTREE).await;
    let file = "repo/.git/worktrees/agent-1/info/exclude";
    a.sh(&format!("rm {file}; printf '%s\\n' '*.own' '._*' > {file}"))
        .await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints(&format!("cat {file}"), "*.own\n._*").await;
    b.sh("touch ws/agent-1/b.own").await;
    assert_eq!(b.sh(&commit("one")).await, "one/file");
    // Without it, the next host makes the link.
    b.sh(&format!("rm {file}")).await;
    b.release("agent-1").await;
    a.attach("agent-1", false).await;
    a.prints(LINK, TARGET).await;
    a.stop().await;
    b.stop().await;
}

/// A copy has no `jj`, but its workspace can go on to a host that has.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_link_is_in_a_local_copy_and_no_edit_there() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9C);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.release("agent-1").await;

    let b = super::copied::Copied::new(&lab, "agent-1").await;
    assert_eq!(b.sh(LINK).await, TARGET);
    b.store("agent-1").await;
    let shared = b.shared().await;
    assert_eq!(shared.last_error, None);
    assert!(shared.unpublished.is_empty(), "{shared:?}");
    b.sh(
        "cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two
          cd ../../repo; git worktree repair; git worktree prune; git fsck --strict",
    )
    .await;
    b.store("agent-1").await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    a.prints("git -C ws/agent-1 log -1 --format=%s", "two")
        .await;
    a.prints(LINK, TARGET).await;
    b.0.stop().await;
    a.stop().await;
}

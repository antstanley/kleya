//! The refs in `refs/jj/keep/`, with which `jj` protects its commits from `git gc`, and operations
//! of `jj` that have to wait for refs.

use super::{
    jj_files::{forget_attributes, owner_and_limited},
    publication::SECOND_JJ_WORKSPACE,
    *,
};

const HEADS: &str = "ls repo/.jj/repo/op_heads/heads | grep -v lock";
const MAIN: &str = "git -C repo/.git rev-parse refs/heads/main";
/// Hold the lock that Git takes before it changes `main`.
const LOCK: &str = "mkdir -p repo/.git/refs/heads; : > repo/.git/refs/heads/main.lock";
const UNLOCK: &str = "rm repo/.git/refs/heads/main.lock";
/// Move the bookmark `main` in `agent-2`, which is an operation of `jj` and a ref of Git.
const MOVE_MAIN: &str = "
    cd ws/agent-2
    echo more > more.txt
    jj commit --quiet -m more
    jj bookmark set --quiet main -r @-";

impl Host {
    /// Whether Git here has a ref that keeps `commit`.
    pub(super) async fn keeps(&self, commit: &str) -> bool {
        let find = format!("git -C repo/.git rev-parse --verify -q refs/jj/keep/{commit}");
        self.try_sh(&find).await.0
    }

    /// Let `jj` delete what no operation here names. It spares what is as new as this command, and
    /// Git counts that in whole seconds.
    pub(super) async fn clean_up(&self) {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        self.in_workspace("jj util gc --expire=now 2>&1").await;
    }

    /// Look at the shared data once, without a flush of the workspaces.
    pub(super) async fn pass(&self) {
        let daemon = self.daemon.daemon();
        Box::pin(daemon.publish_shared()).await.unwrap();
    }
}

/// Two hosts with full access and a workspace of `jj` each, `agent-1` on the first one.
pub(super) async fn two_publishers(lab: &Lab) -> (Host, Host) {
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh(SECOND_JJ_WORKSPACE).await;
    a.release("agent-2").await;
    a.exchange().await;
    b.attach("agent-2", false).await;
    b.exchange().await;
    (a, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_on_one_host_deletes_no_commit_of_another() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x71);
    let (a, b) = two_publishers(&lab).await;
    b.sh("cd ws/agent-2; echo x > x.txt; jj describe --quiet -m work")
        .await;
    let current = "cd ws/agent-2; jj log --no-graph --ignore-working-copy -r @ -T commit_id";
    let work = b.sh(current).await;
    // The operation waits for the files of the workspace, so the other host knows only the refs.
    b.pass().await;
    a.exchange().await;
    assert!(a.keeps(&work).await);

    a.clean_up().await;
    assert!(!a.keeps(&work).await, "jj has deleted the ref");
    a.exchange().await;
    assert!(!a.keeps(&work).await, "it does not come back here");
    b.pass().await;
    assert!(b.keeps(&work).await);
    b.sh("git -C repo/.git gc --quiet --prune=now").await;
    let status = b.sh("cd ws/agent-2; jj status 2>&1; cat x.txt").await;
    assert!(status.contains("work"), "{status}");

    // Hosts that come later get it from the shared data.
    let next = lab.publisher().await;
    next.exchange().await;
    assert!(next.keeps(&work).await);
    // So does the host of the cleanup get the commit with the operation, even without its object.
    a.sh("git -C repo/.git gc --quiet --prune=now").await;
    b.exchange().await;
    a.exchange().await;
    let log = "cd ws/agent-1; jj log --no-graph -r 'all()' -T 'description.first_line() ++ \"\n\"'";
    forget_attributes().await;
    let log = a.sh(log).await;
    assert!(log.lines().any(|line| line == "work"), "{log}");
    for host in [a, b, next] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_wait_for_a_shared_ref_that_git_holds_locked() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x72);
    let (owner, limited) = owner_and_limited(&lab).await;
    let before = (limited.sh(HEADS).await, limited.sh(MAIN).await);
    owner.sh(MOVE_MAIN).await;
    owner.exchange().await;
    let after = (owner.sh(HEADS).await, owner.sh(MAIN).await);
    assert!(before.0 != after.0 && before.1 != after.1);

    limited.sh(LOCK).await;
    for _ in 0..2 {
        limited.pass().await;
        let problem = limited.shared().await.last_error.expect("a problem");
        assert!(
            problem.contains("'refs/heads/main' is not applied"),
            "{problem}"
        );
        assert!(problem.contains("main.lock"), "{problem}");
        limited.prints(HEADS, &before.0).await;
        limited.prints(MAIN, &before.1).await;
    }
    limited.sh(UNLOCK).await;
    limited.exchange_limited().await;
    limited.prints(MAIN, &after.1).await;
    limited.prints(HEADS, &after.0).await;
    forget_attributes().await;
    let bookmark = "jj log --no-graph -r main -T commit_id";
    assert_eq!(limited.in_workspace(bookmark).await, after.1);
    owner.stop().await;
    limited.stop().await;
}

/// The heads of this host wait for a flush of its workspace. Once that is done, the next pass
/// publishes them before it looks at the refs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_wait_for_refs_also_when_those_of_this_host_have_waited() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x73);
    let (a, b) = two_publishers(&lab).await;
    b.sh("cd ws/agent-2; jj describe --quiet -m mine").await;
    let mine = b.sh(HEADS).await;
    b.pass().await;
    a.sh(
        "cd ws/agent-1; echo more > more.txt; jj commit --quiet -m more
          jj bookmark set --quiet topic -r @-; jj git export --quiet",
    )
    .await;
    a.exchange().await;
    let theirs = a.sh(HEADS).await;
    let topic = "git -C repo/.git rev-parse refs/heads/topic";
    let moved = a.sh(topic).await;
    let is_moved = |now: &str| now == moved;
    assert!(!is_moved(&b.try_sh(topic).await.1));

    b.sh("mkdir -p repo/.git/refs/heads; : > repo/.git/refs/heads/topic.lock")
        .await;
    // This pass finds the lock and the heads of the other host, and those here wait for the flush.
    b.pass().await;
    b.prints(HEADS, &mine).await;
    b.flush("agent-2").await;
    for _ in 0..2 {
        b.pass().await;
        b.prints(HEADS, &mine).await;
        assert!(!is_moved(&b.try_sh(topic).await.1));
        b.flush("agent-2").await;
    }
    // What this host has done does not wait for the refs of others.
    a.exchange().await;
    forget_attributes().await;
    let both = a.sh(HEADS).await;
    assert!(both.contains(&mine) && both.contains(&theirs), "{both}");

    b.sh("rm repo/.git/refs/heads/topic.lock").await;
    b.exchange().await;
    b.prints(topic, &moved).await;
    b.prints(HEADS, &both).await;
    a.stop().await;
    b.stop().await;
}

/// The commit of an operation that comes after the cleanup, and that Git here has no ref for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_before_an_operation_comes_does_not_cost_its_commit() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x75);
    let (a, b) = two_publishers(&lab).await;
    b.sh("cd ws/agent-2; echo x > x.txt; jj describe --quiet -m work")
        .await;
    let current = "cd ws/agent-2; jj log --no-graph --ignore-working-copy -r @ -T commit_id";
    let work = b.sh(current).await;
    b.pass().await;
    a.exchange().await;
    a.clean_up().await;
    assert!(!a.keeps(&work).await, "nothing here needs it yet");
    b.exchange().await;
    // The operation is not used before the ref is there. The one here waits for no files then.
    a.flush("agent-1").await;
    let (before, lock) = (a.sh(HEADS).await, format!("refs/jj/keep/{work}.lock"));
    a.sh(&format!(
        "mkdir -p repo/.git/refs/jj/keep; : > repo/.git/{lock}"
    ))
    .await;
    a.pass().await;
    let problem = a.shared().await.last_error.expect("a problem");
    assert!(problem.contains(&lock), "{problem}");
    a.prints(HEADS, &before).await;
    a.sh(&format!("rm repo/.git/{lock}")).await;
    a.exchange().await;

    // Now an operation here names it.
    a.sh("git -C repo/.git gc --quiet --prune=now").await;
    let log = "cd ws/agent-1; jj log --no-graph -r 'all()' -T 'description.first_line() ++ \"\n\"'";
    forget_attributes().await;
    let log = a.sh(log).await;
    assert!(log.lines().any(|line| line == "work"), "{log}");
    assert!(a.keeps(&work).await);
    a.stop().await;
    b.stop().await;
}

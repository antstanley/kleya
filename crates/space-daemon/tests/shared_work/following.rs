//! When contributions are applied, and with which workspace they are made.

use super::*;

const MAIN: &str = "git -C repo/.git rev-parse refs/space/agent-1/main";
const COMMIT_TWO: &str = "cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two";
const CONFIG: &str = "git config --file repo/.git/config --list | sort";
const HEAD: &str = "git -C ws/agent-1 rev-parse HEAD";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_looks_by_itself_after_the_mount_and_an_announcement() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xD9);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    let first = a.sh(HEAD).await;
    let b = lab.host_with(&[], true).await;
    b.prints(MAIN, &first).await;
    connect(&a, &b).await;
    a.sh(COMMIT_TWO).await;
    let second = a.sh(HEAD).await;
    a.sh("set -o noclobber; echo mine > shared/claims/task")
        .await;
    a.publish("agent-1").await;
    b.prints(MAIN, &second).await;
    // The clock stands still, so a listing of the directory would never be out of date.
    b.prints("cat shared/claims/task", "mine").await;
    // The mount can still have caused the look that found the second one.
    a.sh("cd ws/agent-1; git commit -q --allow-empty -m three")
        .await;
    let third = a.sh(HEAD).await;
    a.publish("agent-1").await;
    b.prints(MAIN, &third).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_go_on_with_the_next_workspace_when_the_first_is_released() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDA);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo two > ws/agent-2/two.txt; echo built > artifacts/.part
          mv artifacts/.part artifacts/report.txt")
        .await;
    for workspace in ["agent-1", "agent-2"] {
        a.publish(workspace).await;
    }
    b.follow().await;
    let refs = "git -C repo/.git for-each-ref --format='%(refname:lstrip=2)'; ls artifacts/.ws";
    b.prints(refs, "agent-1/head\nagent-1/main\nagent-1").await;

    a.release("agent-1").await;
    a.sh("git -C repo/.git branch next main").await;
    a.publish("agent-2").await;
    b.follow().await;
    // The released workspace still has what its last holder contributed with it.
    let expected = "agent-1/head\nagent-1/main\nagent-2/main\nagent-2/next\nagent-1\nagent-2";
    b.prints(refs, expected).await;
    b.prints("cat artifacts/.ws/agent-2/report.txt", "built")
        .await;
    let (is_written, _) = b.try_sh("echo x > artifacts/.ws/agent-2/report.txt").await;
    assert!(!is_written, "what others contribute is read-only");
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ref_that_git_has_locked_is_left_for_the_next_look() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDB);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let first = a.sh(HEAD).await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(MAIN, &first).await;
    let lock = "repo/.git/refs/space/agent-1/main.lock";
    b.sh(&format!("mkdir -p $(dirname {lock}); : > {lock}"))
        .await;
    a.sh(COMMIT_TWO).await;
    a.publish("agent-1").await;
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    let problem = b.shared().await.last_error.expect("a problem");
    assert!(problem.contains("locked"), "{problem}");
    b.prints(MAIN, &first).await;

    // The next change of the lease is looked at without the wait after a failure.
    b.sh(&format!("rm {lock}")).await;
    a.sh("git -C repo/.git branch side main").await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(MAIN, &a.sh(HEAD).await).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contributions_that_cannot_be_applied_are_not_hidden_by_the_shared_data() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDD);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    let after_a_pass = || async {
        Box::pin(b.daemon.daemon().apply_contributions()).await;
        Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
        b.shared().await
    };
    Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
    assert_eq!(
        b.shared().await.last_applied_at,
        None,
        "one of two is there"
    );
    assert_eq!(after_a_pass().await.last_applied_at, Some(T0));

    let lock = "repo/.git/refs/space/agent-1/main.lock";
    b.sh(&format!("mkdir -p $(dirname {lock}); : > {lock}"))
        .await;
    a.sh(COMMIT_TWO).await;
    a.publish("agent-1").await;
    lab.clock.advance(400);
    let shared = after_a_pass().await;
    assert!(shared.last_error.is_some(), "{shared:?}");
    assert_eq!(shared.last_applied_at, Some(T0), "{shared:?}");

    b.sh(&format!("rm {lock}")).await;
    a.sh("git -C repo/.git branch side main").await;
    a.publish("agent-1").await;
    let shared = after_a_pass().await;
    assert_eq!(shared.last_error, None);
    assert_eq!(shared.last_applied_at, Some(T0 + 400));
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_without_a_mount_does_not_wait_for_contributions() {
    let lab = Lab::new(0xDE);
    let node = Node::new().await;
    let daemon = lab.start_daemon(&node, false);
    let mut attach = lab.grant_for(&daemon, Path::new("/"), &["agent-1"]).await;
    if let SpaceIpcRequest::AttachGrant {
        mountpoint,
        headless,
        ..
    } = &mut attach
    {
        (*mountpoint, *headless) = (None, true);
    }
    let attached = ipc_request(daemon.control_socket(), &attach).await;
    assert_eq!(attached.unwrap(), SpaceIpcResponse::Ok);
    Box::pin(daemon.daemon().apply_contributions()).await;
    Box::pin(daemon.daemon().publish_shared()).await.unwrap();
    let ipc_version = IPC_VERSION_V1;
    let status = SpaceIpcRequest::Status { ipc_version };
    let status = ipc_request(daemon.control_socket(), &status).await.unwrap();
    let SpaceIpcResponse::Status { durability, .. } = status else {
        panic!("expected a status, got {status:?}");
    };
    let shared = durability.unwrap().shared;
    assert_eq!(shared.scope, SharedPublicationScope::Contribution);
    assert_eq!(shared.last_applied_at, Some(T0), "{shared:?}");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_object_holds_up_no_other_commit() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDE);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.follow().await;
    // As `git gc` does. The value that stays meanwhile is then in no file of its own.
    b.sh("git -C repo/.git pack-refs --all").await;
    let first = a.sh(HEAD).await;
    a.sh(COMMIT_TWO).await;
    a.sh("git -C ws/agent-1 branch next").await;
    let second = a.sh(HEAD).await;
    let bytes = CONTRIBUTED_OBJECT_MEMORY_BYTES + 1;
    a.sh(&format!(
        "cd ws/agent-1; head -c {bytes} /dev/urandom > big; git add big; git commit -qm big"
    ))
    .await;
    a.publish("agent-1").await;
    let daemon = b.daemon.daemon();
    Box::pin(daemon.apply_contributions()).await;
    b.prints(&MAIN.replace("main", "next"), &second).await;
    b.prints(MAIN, &first).await;
    let shared = b.shared().await;
    let problem = shared.last_error.expect("it is not complete");
    assert!(problem.contains("still being fetched"), "{problem}");
    assert_eq!(shared.state, SharedPublicationState::Clean);

    Box::pin(daemon.fetch_large_objects()).await;
    b.follow().await;
    b.prints(MAIN, &a.sh(HEAD).await).await;
    let read = "git -C repo/.git cat-file blob space/agent-1/main:big | git hash-object --stdin";
    let sent = a.sh("git hash-object ws/agent-1/big").await;
    b.prints(read, &sent).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_git_config_of_a_host_keeps_the_managed_settings() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xDF);
    let a = lab.host().await;
    let managed =
        "checkout.workers=16\ncore.bare=true\ncore.filemode=true\ncore.repositoryformatversion=1\n\
                   extensions.relativeworktrees=true\ngc.auto=0\nmaintenance.auto=false\n\
                   worktree.userelativepaths=true";
    a.prints(CONFIG, managed).await;
    a.attach("agent-1", false).await;
    // As older versions of Git leave it, with a setting of the user.
    let old = "cd repo/.git; git config user.name Zoe; git config gc.auto 6700
               git config worktree.useRelativePaths false; chmod 600 config
               git config --unset maintenance.auto; git config --unset extensions.relativeWorktrees
               git config core.repositoryformatversion 0; git config checkout.workers 1";
    a.sh(old).await;
    let changed = a.sh(CONFIG).await;
    a.sh(": > repo/.git/config.lock").await;
    a.follow().await;
    assert_eq!(a.sh(CONFIG).await, changed, "Git is writing the file");
    a.sh("rm repo/.git/config.lock").await;
    a.follow().await;
    let corrected = managed.replace("\nworktree", "\nuser.name=Zoe\nworktree");
    a.prints(CONFIG, &corrected).await;
    a.prints(
        "stat -c %a repo/.git/config 2>/dev/null || stat -f %Lp repo/.git/config",
        "600",
    )
    .await;
    a.sh(
        "git -C repo/.git worktree add -q --orphan -b main \"$PWD/ws/agent-1\"
          git -C ws/agent-1 commit -q --allow-empty -m one",
    )
    .await;
    a.prints(
        "cat ws/agent-1/.git",
        "gitdir: ../../repo/.git/worktrees/agent-1",
    )
    .await;
    a.stop().await;
}

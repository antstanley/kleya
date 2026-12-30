//! Which workspaces are named as empty, or as having a repository of their own.

use super::*;
use space_core::model::{CheckoutState, RepositoryContent};

/// What the daemon says of the repository, and of `ws/agent-1`.
async fn asked(host: &Host) -> (RepositoryContent, Option<String>, Option<CheckoutState>) {
    let ipc_version = IPC_VERSION_V1;
    let answer = host.ipc(SpaceIpcRequest::Checkouts { ipc_version }).await;
    let SpaceIpcResponse::Checkouts {
        mountpoint,
        repository,
        branch,
        workspaces,
        ..
    } = answer
    else {
        panic!("expected checkouts, got {answer:?}");
    };
    // `/tmp` is a link on macOS.
    assert_eq!(Path::new(&mountpoint), host.mount.canonicalize().unwrap());
    let mut named = workspaces.into_iter();
    let state = named.find(|found| found.workspace == name("agent-1"));
    (repository, branch, state.map(|found| found.state))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_of_its_own_is_told_from_that_of_the_space() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9A);
    let host = lab.publisher().await;
    host.attach("agent-1", false).await;
    host.attach("agent-2", false).await;
    assert_eq!(asked(&host).await.2, Some(CheckoutState::Empty));
    host.sh(GIT_REPOSITORY).await;
    let own = Some(CheckoutState::OwnRepository);
    let again = "cd ws/agent-1; rm -rf .jj";
    let pointer = "cd ws/agent-1; printf 'gitdir: %s\\n'";
    for (script, state) in [
        // As Git before 2.48 writes it on another host.
        (
            format!("{pointer} /else/where/repo/.git/worktrees/agent-1 > .git"),
            None,
        ),
        (
            format!("{pointer} ../../repo/.git/worktrees/agent-1 > .git"),
            None,
        ),
        (format!("{again}; jj git init --quiet --colocate"), None),
        (
            format!("{again} .git; jj git init --quiet --no-colocate"),
            own,
        ),
        // The worktree is one of the Space, and the repository of `jj` beside it is not.
        (
            format!("{pointer} ../../repo/.git/worktrees/agent-1 > .git"),
            own,
        ),
        // A second workspace of a repository that has its commits elsewhere.
        (
            "cd ws/agent-2; jj git init --quiet; rm -rf ../agent-1/.jj ../agent-1/.git
             mkdir ../agent-1/.jj; printf ../../agent-2/.jj/repo > ../agent-1/.jj/repo"
                .into(),
            own,
        ),
        // The repository of the Space, which other hosts can have made.
        (
            "printf ../../../repo/.jj/repo > ws/agent-1/.jj/repo".into(),
            None,
        ),
        // It is that one also if its own pointer is from another host.
        (
            "mkdir -p repo/.jj/repo/store
             printf /else/where/repo/.git > repo/.jj/repo/store/git_target"
                .into(),
            None,
        ),
        (
            "printf /somewhere/.jj/repo > ws/agent-1/.jj/repo".into(),
            own,
        ),
        (
            format!("{again}; echo 'gitdir: ../../repo/.git/modules/x' > .git"),
            own,
        ),
        (
            format!("{pointer} ../../repo/.git/worktrees/agent-1/x > .git"),
            own,
        ),
        (
            "cd ws/agent-1; rm .git; ln -s ../agent-2/.git .git".into(),
            None,
        ),
        ("cd ws/agent-1; rm .git; git init -q".into(), own),
    ] {
        host.sh(&script).await;
        assert_eq!(asked(&host).await.2, state, "{script}");
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_repository_that_was_read_is_called_empty() {
    use RepositoryContent::{Empty, Filled, Unread};
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9B);
    let host = lab.publisher().await;
    host.attach("agent-1", false).await;
    let main = Some("main".to_owned());
    assert_eq!(asked(&host).await.0, Unread);
    host.exchange().await;
    let (repository, branch, _) = asked(&host).await;
    assert_eq!((repository, branch), (Empty, None));
    // Git makes the lock of a ref before the ref.
    host.sh("touch repo/.git/refs/heads/main.lock").await;
    assert_eq!(asked(&host).await.0, Empty);
    host.sh("rm repo/.git/refs/heads/main.lock").await;
    host.sh(
        "cd repo; git update-ref refs/tags/t \"$(git commit-tree -m t \\
             \"$(git hash-object -w -t tree --stdin < /dev/null)\")\"",
    )
    .await;
    let (repository, branch, _) = asked(&host).await;
    assert_eq!((repository, branch), (Filled, None));
    host.sh("git -C repo branch main t; git -C repo branch main-2 t")
        .await;
    assert_eq!(asked(&host).await.1, main);
    host.sh("git -C repo pack-refs --all").await;
    assert_eq!(asked(&host).await.1, main);
    host.sh("git -C repo branch -D main").await;
    let (repository, branch, _) = asked(&host).await;
    assert_eq!((repository, branch), (Filled, None));
    host.stop().await;
}

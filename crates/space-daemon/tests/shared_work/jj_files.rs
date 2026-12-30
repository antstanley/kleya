//! Ways in which `jj` hid commits and removed the files of an agent, because a Git ref that one of
//! its operations names was gone. The tests here fail without the managed setting of `jj`, but for
//! those of work that is only shown at `refs/space/`.
//!
//! Every workspace of `jj` has a Git worktree beside it, as `jj workspace add --colocate` makes it.
//! There each command of `jj` compares the refs of Git with those that it knows.

use super::*;

/// Make a repository of `jj` in the Space and a workspace of it in `ws/agent-2`, with one commit on
/// `main`. Then add the workspace `agent-1`. Both have a Git worktree.
///
/// `rm` has `-f` because macOS deletes a file `._<name>` with its file, and `rm -r` then misses it.
const TWO_WORKSPACES: &str = "
    git -C repo/.git worktree add -q --orphan -b start \"$PWD/ws/agent-2\"
    # In a worktree, `jj` does not read the patterns of the whole repository, but only these.
    mkdir repo/.git/worktrees/agent-2/info
    cp repo/.git/info/exclude repo/.git/worktrees/agent-2/info/
    cd ws/agent-2
    jj git init --quiet --colocate 2> /dev/null
    cp -R .jj/repo/. ../../repo/.jj/repo/
    # The daemon configures what is at '.jj/repo', which must not grow while 'rm' empties it.
    mv .jj/repo .jj/made; rm -rf .jj/made
    printf ../../../repo/.jj/repo > .jj/repo
    printf ../../../.git > ../../repo/.jj/repo/store/git_target
    echo base > base.txt
    jj commit --quiet -m base
    jj bookmark create --quiet main -r @-
    git -C ../../repo/.git worktree add -q --detach \"$PWD/../agent-1\" main
    jj workspace add --quiet --no-colocate --name agent-1 -r main ../agent-1/new
    mv ../agent-1/new/.jj ../agent-1/.jj
    rm -rf ../agent-1/new
    printf ../../../repo/.jj/repo > ../agent-1/.jj/repo
    jj -R ../agent-1 status --quiet";

/// A choice of the user, which the daemon leaves as it is.
pub(super) const HIDE_COMMITS: &str = "jj config set --repo git.abandon-unreachable-commits true";

/// The owner, who has full access and works in `agent-2`, and a host that is limited to `agent-1`.
pub(super) async fn owner_and_limited(lab: &Lab) -> (Host, Host) {
    let (owner, limited) = (lab.publisher().await, lab.host_for(&["agent-1"]).await);
    owner.attach("agent-1", false).await;
    owner.attach("agent-2", false).await;
    owner.sh(TWO_WORKSPACES).await;
    owner.exchange().await;
    owner.release("agent-1").await;
    owner.exchange().await;
    limited.exchange_limited().await;
    limited.attach("agent-1", false).await;
    limited.exchange_limited().await;
    limited.in_workspace("jj status").await;
    (owner, limited)
}

/// Wait for as long as a kernel can go on by what it knew before.
pub(super) async fn forget_attributes() {
    tokio::time::sleep(Duration::from_secs(4)).await;
}

impl Host {
    pub(super) async fn in_workspace(&self, script: &str) -> String {
        self.sh(&format!("cd ws/agent-1\n{script}")).await
    }

    /// The commit that `agent-1` is at.
    pub(super) async fn current(&self) -> String {
        self.in_workspace("jj log --no-graph -r @ -T commit_id")
            .await
    }

    /// Commit each of `files`, and leave an edit that is in no commit.
    pub(super) async fn work(&self, files: &[&str]) {
        for file in files {
            let commit = format!("echo {file} > {file}; jj commit --quiet -m {file}");
            self.in_workspace(&commit).await;
        }
        self.in_workspace("echo edit > edit; jj status --quiet")
            .await;
    }

    /// Run `jj` several times, and expect that it hides no commit and removes none of `files`.
    pub(super) async fn loses_nothing(&self, files: &[&str]) {
        forget_attributes().await;
        for _ in 0..3 {
            let said = self.in_workspace("jj status 2>&1; jj log 2>&1").await;
            assert!(!said.contains("Abandoned"), "{said}");
        }
        for file in files.iter().chain(&["edit", "base.txt"]) {
            let read = self.try_sh(&format!("cat ws/agent-1/{file}")).await;
            assert!(read.0, "{file} is gone: {}", read.1);
        }
        assert_eq!(self.shared().await.last_error, None);
    }

    /// The bookmarks and tags that `jj` knows, also those of remotes, with their commits. Those of
    /// a workspace are shown on some hosts only.
    pub(super) async fn jj_names(&self) -> String {
        let template =
            "separate(\" \", name, remote, normal_target.commit_id(), present) ++ \"\\n\"";
        let names =
            format!("for of in bookmark tag; do jj $of list --all --quiet -T '{template}'; done");
        let names = self.in_workspace(&names).await;
        let names = names.lines().filter(|name| !name.contains(" space"));
        names.collect::<Vec<_>>().join("\n")
    }

    /// Give the workspace to `next`, whose user has not run anything there yet.
    pub(super) async fn hand_to(&self, next: &Self) {
        self.release("agent-1").await;
        next.attach("agent-1", false).await;
    }
}

/// Contributions are at a place that `jj` does not import, so even with the setting that hides
/// commits nothing happens to them, and the operation log says nothing of the work of others.
async fn others_work_without_a_bookmark(seed: u8, hides_commits: bool) {
    let lab = Lab::new(seed);
    let (owner, limited) = owner_and_limited(&lab).await;
    if hides_commits {
        for (host, workspace) in [(&owner, "agent-2"), (&limited, "agent-1")] {
            host.sh(&format!("cd ws/{workspace}; {HIDE_COMMITS}")).await;
        }
    }
    limited.work(&["one", "two"]).await;
    limited.publish("agent-1").await;
    let operations = "cd ws/agent-2; jj status --quiet; jj op log --no-graph -T 'id ++ \"\n\"'";
    let before = owner.sh(operations).await;
    owner.follow().await;
    forget_attributes().await;
    let head = limited.current().await;
    let shown = "git -C ws/agent-2 rev-parse space/agent-1/head";
    owner.prints(shown, &head).await;
    assert_eq!(owner.sh(operations).await, before);
    let known = owner.sh("cd ws/agent-2; jj bookmark list --all").await;
    assert!(!known.contains("@space"), "{known}");

    // A branch of it is a bookmark at the next command of `jj`, and can be merged.
    owner
        .sh("cd ws/agent-2; git branch theirs space/agent-1/head
             jj new --quiet main theirs -m merge; test -f one -a -f two
             jj commit --quiet -m next")
        .await;
    owner.exchange().await;
    limited.exchange_limited().await;
    limited.loses_nothing(&["one", "two"]).await;
    owner.stop().await;
    limited.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_without_a_bookmark_stays_after_another_host_has_used_it() {
    if can_mount() {
        others_work_without_a_bookmark(0x81, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_without_a_bookmark_stays_also_without_the_setting() {
    if can_mount() {
        others_work_without_a_bookmark(0x8a, true).await;
    }
}

/// Push a bookmark to a remote on this machine, and go on.
async fn push_and_go_on(host: &Host) {
    host.in_workspace(
        "git init -q --bare \"$HOME/origin.git\"; jj git remote add origin \"$HOME/origin.git\"",
    )
    .await;
    host.work(&["pushed"]).await;
    host.in_workspace(
        "jj bookmark create --quiet feat -r @-; jj git push --quiet --bookmark feat
         jj commit --quiet -m more",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pushed_work_stays_on_the_next_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x82);
    let (owner, limited) = owner_and_limited(&lab).await;
    let next = lab.host_for(&["agent-1"]).await;
    push_and_go_on(&limited).await;
    let names = limited.jj_names().await;
    assert!(names.contains("feat origin "), "{names}");
    limited.hand_to(&next).await;
    next.loses_nothing(&["pushed"]).await;
    assert_eq!(next.jj_names().await, names);
    for host in [owner, limited, next] {
        host.stop().await;
    }
}

/// The remote still has the bookmark, so `jj` lists it as deleted, and that of the remote below it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_is_stored_after_a_pushed_bookmark_was_deleted() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x89);
    let (owner, limited) = owner_and_limited(&lab).await;
    let next = lab.host_for(&["agent-1"]).await;
    push_and_go_on(&limited).await;
    limited.publish("agent-1").await;
    limited
        .in_workspace("jj bookmark delete --quiet feat")
        .await;
    limited.work(&["later"]).await;
    limited.publish("agent-1").await;
    limited.hand_to(&next).await;
    next.loses_nothing(&["pushed", "later"]).await;
    let feat = next
        .in_workspace("jj bookmark list --quiet --all feat -T 'separate(\" \", name, remote, present) ++ \"\\n\"'")
        .await;
    assert!(
        feat.contains("feat false") && feat.contains("feat origin true"),
        "{feat}"
    );
    let branch = "git -C repo/.git rev-parse --verify refs/heads/feat";
    assert!(!next.try_sh(branch).await.0);
    for host in [owner, limited, next] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tagged_work_stays_on_the_next_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x83);
    let (owner, limited) = owner_and_limited(&lab).await;
    let next = lab.host_for(&["agent-1"]).await;
    limited.work(&["tagged"]).await;
    limited
        .in_workspace(
            "git tag v1 HEAD; git tag -a v2 -m two HEAD; jj status --quiet
             jj commit --quiet -m more",
        )
        .await;
    let names = limited.jj_names().await;
    assert!(names.contains("v1 ") && names.contains("v2 "), "{names}");
    limited.hand_to(&next).await;
    next.loses_nothing(&["tagged"]).await;
    assert_eq!(next.jj_names().await, names);
    for host in [owner, limited, next] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_on_a_shared_branch_stays_on_a_host_that_has_not_read_it() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x84);
    let (owner, limited) = owner_and_limited(&lab).await;
    let next = lab.host_for(&["agent-1"]).await;
    // Each has a commit of its own on `main`, so the one of the owner is shown beside it.
    limited.work(&["own"]).await;
    limited
        .in_workspace("jj bookmark set --quiet main -r @-")
        .await;
    limited.publish("agent-1").await;
    owner
        .sh(
            "cd ws/agent-2; echo shared > shared.txt; jj commit --quiet -m shared
              jj bookmark set --quiet main -r @-",
        )
        .await;
    owner.exchange().await;
    limited.exchange_limited().await;
    forget_attributes().await;
    limited
        .in_workspace("jj status --quiet; jj new --quiet main@space-shared")
        .await;
    limited.work(&["on-top"]).await;
    limited.hand_to(&next).await;
    next.loses_nothing(&["on-top", "shared.txt"]).await;
    for host in [owner, limited, next] {
        host.stop().await;
    }
}

/// Work on top of the branch `topic` of the owner, who then changes that with `change`.
async fn owner_changes_topic(seed: u8, change: &str) {
    let lab = Lab::new(seed);
    let (owner, limited) = owner_and_limited(&lab).await;
    owner
        .sh(
            "cd ws/agent-2; echo topic > topic.txt; jj commit --quiet -m topic
             jj bookmark create --quiet topic -r @-; jj new --quiet main",
        )
        .await;
    owner.exchange().await;
    limited.exchange_limited().await;
    forget_attributes().await;
    limited
        .in_workspace("jj status --quiet; jj new --quiet topic")
        .await;
    limited.work(&["on-topic"]).await;
    limited.publish("agent-1").await;
    owner.sh(&format!("cd ws/agent-2; {change}")).await;
    // The refs come before the operations, which wait until the workspace of the owner is stored.
    Box::pin(owner.daemon.daemon().publish_shared())
        .await
        .unwrap();
    limited.exchange_limited().await;
    limited.loses_nothing(&["on-topic", "topic.txt"]).await;
    owner.exchange().await;
    limited.exchange_limited().await;
    limited.loses_nothing(&["on-topic", "topic.txt"]).await;
    owner.stop().await;
    limited.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_stays_after_its_branch_was_deleted_with_jj() {
    if can_mount() {
        owner_changes_topic(0x85, "jj bookmark delete --quiet topic").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_stays_after_its_branch_was_deleted_with_git() {
    if can_mount() {
        owner_changes_topic(0x86, "git branch -q -D topic").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_stays_after_its_branch_was_moved_back() {
    if can_mount() {
        let back = "jj bookmark set --quiet --allow-backwards topic -r topic-";
        owner_changes_topic(0x87, back).await;
    }
}

/// The repository of the Space is one of Git only, as with `--vcs git`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pushed_work_stays_with_a_repository_of_jj_in_the_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x88);
    let (limited, next) = (lab.host().await, lab.host().await);
    limited.attach("agent-1", false).await;
    limited.sh(GIT_REPOSITORY).await;
    limited
        .in_workspace("jj git init --quiet --colocate 2> /dev/null; echo base > base.txt")
        .await;
    limited.publish("agent-1").await;
    push_and_go_on(&limited).await;
    let names = limited.jj_names().await;
    assert!(names.contains("feat origin "), "{names}");
    limited.hand_to(&next).await;
    next.loses_nothing(&["pushed"]).await;
    assert_eq!(next.jj_names().await, names);
    limited.stop().await;
    next.stop().await;
}

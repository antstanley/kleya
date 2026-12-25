//! Repositories that a user removes, damages or makes anew. Only what a user has deleted in a
//! repository that this host has shared goes on the other hosts.

use super::{publication::SECOND_JJ_WORKSPACE, *};

const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)'";
const HEADS: &str = "ls repo/.jj/repo/op_heads/heads | grep -v lock";
const OPERATIONS: &str = "ls repo/.jj/repo/op_store/operations";
const URL: &str = "git -C repo/.git config remote.origin.url";

impl Host {
    /// Publish and apply, whatever comes of it.
    async fn try_exchange(&self) {
        let _ = Box::pin(self.daemon.daemon().publish_shared()).await;
    }
}

/// Two hosts that share a repository of Git with two branches, a tag and a key of its config.
async fn sharing_git(lab: &Lab) -> (Host, Host) {
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("cd repo/.git; git branch other main; git tag v1 main
          git config remote.origin.url https://example.com/x")
        .await;
    a.exchange().await;
    b.exchange().await;
    b.prints(REFS, "refs/heads/main\nrefs/heads/other\nrefs/tags/v1")
        .await;
    (a, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_repository_in_place_of_a_shared_one_deletes_no_branch() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xA0);
    let (a, b) = sharing_git(&lab).await;
    let main = b.sh("git -C repo/.git rev-parse main").await;
    a.sh("rm -rf repo/.git || test ! -e repo/.git/HEAD; rm -rf ws/agent-1/.git ws/agent-1/one.txt")
        .await;
    a.sh(&GIT_REPOSITORY.replace("one", "new")).await;
    a.exchange().await;
    b.exchange().await;
    for name in ["main", "other", "v1"] {
        b.prints(&format!("git -C repo/.git rev-parse {name}"), &main)
            .await;
    }
    b.prints(URL, "https://example.com/x").await;
    a.exchange().await;
    let both = format!("{main}\n{main}");
    a.prints("git -C repo/.git rev-parse other v1", &both).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_repository_of_jj_ends_no_operation_of_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xA1);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh(SECOND_JJ_WORKSPACE).await;
    a.release("agent-2").await;
    a.exchange().await;
    b.attach("agent-2", false).await;
    b.exchange().await;
    let head = a.sh(HEADS).await;
    b.prints(HEADS, &head).await;
    a.sh("rm -rf repo/.jj || test ! -e repo/.jj/repo/op_heads/heads/*; rm -rf ws/agent-1/.jj")
        .await;
    a.sh(&JJ_REPOSITORY.replace("topic", "other")).await;
    for host in [&a, &b, &a, &b] {
        host.exchange().await;
    }
    let log = "cd ws/agent-2; jj --ignore-working-copy op log --no-graph -T 'id ++ \"\n\"'";
    let kept = b.sh(log).await;
    assert!(kept.contains(&head), "{head} is not in {kept}");
    for host in [&a, &b] {
        let there = host.sh(OPERATIONS).await;
        assert!(there.contains(&head), "{head} is not in {there}");
    }
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_config_that_is_gone_or_empty_removes_no_key_of_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xA2);
    let (a, b) = sharing_git(&lab).await;
    for damage in [
        ": > repo/.git/config",
        "rm repo/.git/config",
        "echo > repo/.git/config",
        "printf '# mine\\n[core]\\n[remote \"origin\"]\\n' > repo/.git/config",
        "printf '[user]\\n\\tname = Zoe\\n' > repo/.git/config",
    ] {
        a.sh(damage).await;
        // The managed settings do not make another config of it.
        a.follow().await;
        a.try_exchange().await;
        b.exchange().await;
        b.prints(URL, "https://example.com/x").await;
        a.prints(URL, "https://example.com/x").await;
        a.prints("git -C repo/.git config gc.auto", "0").await;
    }
    a.prints("git -C repo/.git config user.name", "Zoe").await;
    // What the user deletes from a whole config goes everywhere.
    a.sh("git -C repo/.git remote remove origin").await;
    a.exchange().await;
    b.exchange().await;
    b.prints("git -C repo/.git remote", "").await;
    a.stop().await;
    b.stop().await;
}

/// Each host has the managed settings for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_corrected_config_is_no_change_for_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xA4);
    let (a, b) = sharing_git(&lab).await;
    let roots = lab.store.list("roots/").await.unwrap();
    assert_eq!(roots.len(), 2);
    a.sh("git config --file repo/.git/config gc.auto 5; echo '# mine' >> repo/.git/config")
        .await;
    a.exchange().await;
    a.follow().await;
    a.exchange().await;
    a.prints("git -C repo/.git config gc.auto", "0").await;
    a.sh("grep -q '# mine' repo/.git/config").await;
    assert_eq!(a.shared().await.state, SharedPublicationState::Clean);
    assert_eq!(lab.store.list("roots/").await.unwrap(), roots);
    a.prints(URL, "https://example.com/x").await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_file_of_packed_refs_deletes_no_branch() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xA3);
    let (a, b) = sharing_git(&lab).await;
    a.sh("git -C repo/.git pack-refs --all").await;
    a.exchange().await;
    a.sh("rm repo/.git/packed-refs").await;
    a.try_exchange().await;
    b.exchange().await;
    b.prints(REFS, "refs/heads/main\nrefs/heads/other\nrefs/tags/v1")
        .await;
    // A branch that is in use moves only when its user says so.
    a.prints(
        REFS,
        "refs/heads/other\nrefs/remotes/space-shared/main\nrefs/tags/v1",
    )
    .await;
    // What the user deletes goes everywhere, also if it was packed.
    a.sh("git -C repo/.git branch -D other").await;
    a.exchange().await;
    b.exchange().await;
    b.prints(REFS, "refs/heads/main\nrefs/tags/v1").await;
    a.stop().await;
    b.stop().await;
}

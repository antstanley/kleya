//! Tags and remote-tracking refs, which go to the next holder of a workspace and to nobody else.

use super::*;

/// Tags of a commit, with a message and of a file, and refs of a remote on this machine.
const TAGS_AND_REMOTE: &str = "
    git init -q --bare \"$HOME/origin.git\"
    cd repo/.git
    git tag v1 main; git tag -a v2 -m two main; git tag blob main:one.txt
    git remote add origin \"$HOME/origin.git\"
    git push -q origin main
    git remote set-head origin main";
/// Every tag and remote-tracking ref, with its object and what a tag object leads to.
const PASSED_ON: &str = "git -C repo/.git for-each-ref \
    --format='%(refname) %(objectname) %(objecttype) %(*objectname)' refs/tags refs/remotes/origin \
    | grep -v ^refs/remotes/origin/HEAD || true";
const FSCK: &str = "git -C repo/.git fsck --strict --no-dangling 2>&1 | grep -v ^notice: || true";
const COPIES: &str = "git -C repo/.git for-each-ref --format='%(refname) %(objectname)' \
    refs/space-diverged";

impl Host {
    pub(super) async fn rev(&self, name: &str) -> String {
        let script = format!("git -C repo/.git rev-parse --verify '{name}'");
        self.sh(&script).await
    }

    /// Commit `file` in the workspace and return the commit.
    async fn commit(&self, file: &str) -> String {
        let script = format!(
            "cd ws/agent-1; echo {file} > {file}; git add {file}; git commit -qm {file}
             git rev-parse HEAD"
        );
        self.sh(&script).await
    }

    fn short_name(&self) -> String {
        self.node.kleyad.endpoint_id.short_hex()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tags_and_remote_tracking_refs_go_to_the_next_holders_only() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x91);
    let (a, b) = (lab.host().await, lab.host().await);
    let (c, other) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(TAGS_AND_REMOTE).await;
    let refs = a.sh(PASSED_ON).await;
    assert_eq!(refs.lines().count(), 4, "{refs}");
    a.publish("agent-1").await;
    let settings = ["config remote.origin.fetch", "config remote.origin.url"];
    assert_eq!(a.shared().await.unpublished, settings);
    other.follow().await;
    let all = "git -C repo/.git for-each-ref --format='%(refname)'";
    let shown = "refs/remotes/space/agent-1/head\nrefs/remotes/space/agent-1/main";
    other.prints(all, shown).await;

    for (from, next) in [(&a, &b), (&b, &c)] {
        from.hand_to(next).await;
        next.prints(PASSED_ON, &refs).await;
        next.prints(FSCK, "").await;
        // A link names a branch of a remote that may not be set up here.
        let link = "git -C repo/.git symbolic-ref -q refs/remotes/origin/HEAD";
        assert!(!next.try_sh(link).await.0);
        let shared = next.shared().await;
        assert_eq!(shared.last_error, None);
        assert!(shared.diverged_refs.is_empty(), "{shared:?}");
        next.publish("agent-1").await;
    }
    other.follow().await;
    other.prints(all, shown).await;
    for host in [a, b, c, other] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_that_differ_on_the_next_holder_lose_no_tag_and_keep_the_newer_remote() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x92);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let one = a.rev("main").await;
    let two = a.commit("two").await;
    let set = |refs: [(&str, &str); 4]| {
        let set = refs.map(|(name, to)| format!("git update-ref refs/{name} {to}\n"));
        format!("cd repo/.git\n{}", set.concat())
    };
    a.sh(&set([
        ("remotes/origin/older", &two),
        ("remotes/origin/newer", &one),
        ("remotes/origin/unrelated", &two),
        ("tags/v1", &one),
    ]))
    .await;
    a.hand_to(&b).await;
    b.prints(
        "git -C repo/.git rev-parse origin/older v1",
        &format!("{two}\n{one}"),
    )
    .await;
    b.sh("cd ws/agent-1; git switch -qc side HEAD~").await;
    let side = b.commit("side").await;
    b.sh(&set([
        ("remotes/origin/older", &one),
        ("remotes/origin/newer", &two),
        ("remotes/origin/unrelated", &side),
        ("tags/v1", &side),
    ]))
    .await;
    // One that was deleted there stays here.
    a.sh(&format!("git -C repo/.git update-ref refs/tags/mine {one}"))
        .await;
    b.hand_to(&a).await;
    let now = "git -C repo/.git rev-parse origin/older origin/newer origin/unrelated v1 mine";
    a.prints(now, &[&*two, &two, &side, &one, &one].join("\n"))
        .await;
    let copy = format!("refs/space-diverged/tags/v1-{}", b.short_name());
    a.prints(COPIES, &format!("{copy} {side}")).await;
    let shared = a.shared().await;
    assert_eq!(shared.diverged_refs, [copy]);
    assert_eq!(shared.last_error, None);
    a.prints(FSCK, "").await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_with_full_access_publishes_none_and_keeps_them_for_the_next_holder() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x93);
    let (limited, next) = (lab.host().await, lab.host().await);
    let (owner, other) = (lab.publisher().await, lab.publisher().await);
    limited.attach("agent-1", false).await;
    limited.sh(GIT_REPOSITORY).await;
    limited.sh(TAGS_AND_REMOTE).await;
    let refs = limited.sh(PASSED_ON).await;
    limited.hand_to(&owner).await;
    owner.exchange().await;
    owner.commit("more").await;
    owner.exchange().await;
    other.exchange().await;
    for host in [&owner, &other] {
        host.prints(PASSED_ON, "").await;
        assert_eq!(host.shared().await.unpublished, Vec::<String>::new());
    }
    owner.hand_to(&next).await;
    next.prints(PASSED_ON, &refs).await;
    next.prints(FSCK, "").await;
    assert_eq!(next.shared().await.last_error, None);
    for host in [limited, next, owner, other] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operations_wait_for_a_ref_that_git_holds_locked() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x94);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh(
        "cd ws/agent-1; jj git export --quiet; git -C ../../repo/.git tag v1 topic; jj git import --quiet; jj new --quiet",
    )
    .await;
    let names = a.jj_names().await;
    assert!(names.contains("v1 "), "{names}");
    a.release("agent-1").await;

    b.sh("mkdir -p repo/.git/refs/tags; touch repo/.git/refs/tags/v1.lock")
        .await;
    b.attach("agent-1", false).await;
    for _ in 0..2 {
        let error = b.shared().await.last_error.unwrap_or_default();
        assert!(error.contains("locked"), "{error}");
        assert!(!b.has_heads().await);
        assert!(
            !b.try_sh("git -C repo/.git rev-parse --verify topic")
                .await
                .0
        );
        Box::pin(b.daemon.daemon().apply_contributions()).await;
    }
    b.sh("rm repo/.git/refs/tags/v1.lock").await;
    b.follow().await;
    assert!(b.has_heads().await);
    super::jj_files::forget_attributes().await;
    let said = b.sh("cd ws/agent-1; jj status 2>&1; cat one.txt").await;
    assert!(!said.contains("Abandoned"), "{said}");
    assert_eq!(b.jj_names().await, names);
    a.stop().await;
    b.stop().await;
}

/// A host of an older version contributes its branches only. Without the other refs, the list in
/// the contribution is the one that such a host writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_contribution_without_tags_deletes_none() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x95);
    let (new, old) = (lab.host().await, lab.host().await);
    new.attach("agent-1", false).await;
    new.sh(GIT_REPOSITORY).await;
    new.sh(TAGS_AND_REMOTE).await;
    let refs = new.sh(PASSED_ON).await;
    new.hand_to(&old).await;
    old.sh(
        "cd repo/.git; git for-each-ref --format='delete %(refname)' refs/tags refs/remotes/origin \
         | git update-ref --stdin",
    )
    .await;
    let more = old.commit("more").await;
    old.hand_to(&new).await;
    new.prints("git -C repo/.git rev-parse main", &more).await;
    new.prints(PASSED_ON, &refs).await;
    let shared = new.shared().await;
    assert_eq!(shared.last_error, None);
    assert!(shared.diverged_refs.is_empty(), "{shared:?}");
    new.publish("agent-1").await;
    new.stop().await;
    old.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_without_its_object_is_named_and_the_rest_is_contributed() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x96);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("cd repo/.git; git tag v1 main
         lost=$(echo lost | git hash-object -w --stdin); git tag lost $lost
         rm -f objects/${lost:0:2}/${lost:2}")
        .await;
    super::jj_files::forget_attributes().await;
    a.publish("agent-1").await;
    assert_eq!(a.shared().await.unpublished, ["refs/tags/lost"]);
    let main = a.rev("main").await;
    a.hand_to(&b).await;
    b.prints(
        "git -C repo/.git rev-parse main v1",
        &format!("{main}\n{main}"),
    )
    .await;
    b.prints("git -C repo/.git tag", "v1").await;
    assert_eq!(b.shared().await.last_error, None);
    a.stop().await;
    b.stop().await;
}

/// Git writes the refs of a repository that is on a disk.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_with_a_worktree_gets_them_too() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x97);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main")
        .await;
    a.sh(TAGS_AND_REMOTE).await;
    a.publish("agent-1").await;
    a.release("agent-1").await;
    let b = super::copied::Copied::new(&lab, "agent-1").await;
    b.prints(PASSED_ON, &a.sh(PASSED_ON).await).await;

    a.sh(
        "cd ws/agent-2; echo two > two.txt; git add two.txt; git commit -qm two
         git push -q origin topic:main; git tag -a v3 -m three",
    )
    .await;
    let refs = a.sh(PASSED_ON).await;
    a.release("agent-2").await;
    b.join("agent-2").await;
    b.prints(PASSED_ON, &refs).await;
    b.prints("git -C ws/agent-1 status --porcelain", "").await;
    b.sh("git -C repo/.git fsck --connectivity-only").await;
    let shared = b.shared().await;
    assert_eq!(shared.last_error, None);
    // In a copy with worktrees no branch moves, so only the branch has a second name.
    let copy = format!("refs/heads/space-diverged/topic-{}", a.short_name());
    assert_eq!(shared.diverged_refs, [copy]);
    b.0.stop().await;
    a.stop().await;
}

/// Tags that were deleted while another workspace, or none, was held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_that_was_deleted_here_does_not_come_back_with_the_workspace() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x98);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(TAGS_AND_REMOTE).await;
    a.release("agent-1").await;
    let side = a
        .sh(
            "cd repo/.git; git tag -d v1 >/dev/null; git update-ref -d refs/remotes/origin/main
             git commit-tree -m side 'main^{tree}'",
        )
        .await;
    a.sh(&format!("git -C repo/.git tag -f v2 {side}")).await;
    let refs = a.sh(PASSED_ON).await;
    for host in [&a, &b] {
        host.attach("agent-1", false).await;
        host.prints(PASSED_ON, &refs).await;
        host.prints(COPIES, "").await;
        assert_eq!(host.shared().await.last_error, None);
        host.release("agent-1").await;
    }
    a.stop().await;
    b.stop().await;
}

/// What a host only repeats for the next holder was never its own, so it was not deleted there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_loses_full_access_takes_what_it_carried() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x99);
    let (limited, next) = (lab.host().await, lab.host().await);
    let owner = lab.publisher().await;
    limited.attach("agent-1", false).await;
    limited.sh(GIT_REPOSITORY).await;
    limited.sh(TAGS_AND_REMOTE).await;
    let refs = limited.sh(PASSED_ON).await;
    let main = limited.rev("main").await;
    limited.hand_to(&owner).await;
    owner.exchange().await;
    owner.commit("more").await;
    owner.publish("agent-1").await;
    owner.commit("again").await;
    owner.publish("agent-1").await;
    owner.grant(&lab, &["agent-1"]).await;
    owner.follow().await;
    owner.prints(PASSED_ON, &refs).await;
    owner.prints("git -C repo/.git rev-parse main", &main).await;
    owner.hand_to(&next).await;
    next.prints(PASSED_ON, &refs).await;
    for host in [limited, owner, next] {
        host.stop().await;
    }
}

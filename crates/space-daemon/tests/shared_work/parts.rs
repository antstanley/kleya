//! Repositories whose contribution takes several parts.

use super::*;
use space_core::{
    authority::{open_record, LEASE_AAD},
    crypto::s3_keys,
    merkle::decode_snapshot,
    model::{Blake3Digest, SnapshotHeader, WorkspaceLease},
};
use std::collections::BTreeSet;

/// Commits whose objects take more room in a listing than a snapshot lists itself.
const COMMITS: usize = 60;

fn with_many_commits(seed: u8) -> Lab {
    Lab {
        limit: MANY_COMMITS_LIMIT,
        ..Lab::new(seed)
    }
}

/// Make `COMMITS` commits in `agent-1`, each with a new file.
fn commits(name: &str) -> String {
    format!(
        "cd ws/agent-1
        for n in $(seq {COMMITS}); do
            echo {name} $n > {name}-$n.txt
            git add {name}-$n.txt
            git commit -qm \"{name} $n\"
        done"
    )
}

impl Lab {
    /// The snapshot that the lease of `agent-1` names.
    async fn header(&self) -> SnapshotHeader {
        let key = s3_keys::workspace_lease(&self.auth.keys, &name("agent-1"));
        let lease = self.store.get(&key).await.unwrap().unwrap().bytes;
        let lease: WorkspaceLease = open_record(&self.auth.keys, &key, LEASE_AAD, &lease).unwrap();
        let key = s3_keys::snapshot(&lease.root_snapshot);
        let top = self.store.get(&key).await.unwrap().unwrap().bytes;
        decode_snapshot(&self.auth.keys, &top).unwrap().header
    }

    async fn parts(&self) -> BTreeSet<Blake3Digest> {
        self.header().await.parts.into_iter().collect()
    }
}

/// `git gc` replaces all objects in the parts by a pack. No host may take that for a loss of
/// commits, and none may keep a part whose files are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_in_parts_reach_other_hosts_before_and_after_git_packs_them() {
    if !can_mount() {
        return;
    }
    let lab = with_many_commits(0xE8);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let shown = "git -C repo/.git rev-parse refs/remotes/space/agent-1/main";
    let intact =
        "git -C repo/.git fsck --connectivity-only 2>&1 | grep -vE '^(dangling|notice)' || true";
    let mut parts = BTreeSet::new();
    for (name, is_kept) in [("first", true), ("second", true)] {
        a.sh(&commits(name)).await;
        a.publish("agent-1").await;
        let now = lab.parts().await;
        assert_eq!(now.is_superset(&parts), is_kept, "{name}");
        assert_eq!(now.len(), parts.len() + 1, "{name}");
        parts = now;
        b.follow().await;
        let head = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
        b.prints(shown, &head).await;
    }

    a.sh("git -C repo/.git gc -q --prune=now").await;
    a.sh("cd ws/agent-1; echo last > last.txt; git add last.txt; git commit -qm last")
        .await;
    a.publish("agent-1").await;
    assert!(lab.parts().await.is_disjoint(&parts));
    let head = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    b.follow().await;
    b.prints(shown, &head).await;
    b.prints(intact, "").await;
    lab.collect_garbage().await;
    a.release("agent-1").await;

    // The next holder has all commits, and what it adds becomes a part beside the pack.
    c.attach("agent-1", false).await;
    let count = "git -C ws/agent-1 rev-list --count HEAD";
    c.prints(count, &(2 * COMMITS + 2).to_string()).await;
    c.sh(&commits("third")).await;
    c.publish("agent-1").await;
    assert!(!lab.parts().await.is_empty());
    lab.collect_garbage().await;
    b.follow().await;
    let head = c.sh("git -C ws/agent-1 rev-parse HEAD").await;
    b.prints(shown, &head).await;
    b.prints(intact, "").await;
    c.prints(count, &(3 * COMMITS + 2).to_string()).await;
    for host in [a, b, c] {
        assert_eq!(host.shared().await.last_error, None);
        host.stop().await;
    }
}

/// A host that can neither read its repository nor its last contribution stores the edits all the
/// same. No other host takes that for a contribution without branches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_contribution_is_not_taken_for_one_without_branches() {
    if !can_mount() {
        return;
    }
    let lab = with_many_commits(0xEA);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(&commits("first")).await;
    a.publish("agent-1").await;
    b.follow().await;
    let shown = "git -C repo/.git rev-parse refs/remotes/space/agent-1/main";
    let first = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    b.prints(shown, &first).await;

    // Whoever wants to read that part finds it damaged, in the memory of a peer as well.
    a.sh("cp repo/.git/config artifacts/config; echo '[broken' >> repo/.git/config")
        .await;
    a.sh("echo edit > ws/agent-1/edit.txt; echo x > repo/.git/objects/x")
        .await;
    a.daemon.daemon().forget_snapshots();
    b.daemon.daemon().forget_snapshots();
    for part in lab.parts().await {
        lab.store.delete(&s3_keys::snapshot(&part)).await.unwrap();
    }
    a.flush("agent-1").await;
    let header = lab.header().await;
    assert!(header.lacks_contribution && header.linked_tree.is_none());
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    let problem = b.shared().await.last_error.expect("a problem");
    assert!(
        problem.contains("could not store its contribution"),
        "{problem}"
    );
    b.prints(shown, &first).await;

    a.sh("cp artifacts/config repo/.git/config; rm repo/.git/objects/x")
        .await;
    a.sh("cd ws/agent-1; git add edit.txt; git commit -qm edit")
        .await;
    let head = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.publish("agent-1").await;
    assert!(!lab.header().await.lacks_contribution);
    b.follow().await;
    b.prints(shown, &head).await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints("git -C ws/agent-1 rev-parse HEAD", &head).await;
    b.prints("cat ws/agent-1/edit.txt", "edit").await;
    a.stop().await;
    b.stop().await;
}

/// The operations of `jj` are many small files, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_in_parts_move_with_their_workspace() {
    if !can_mount() {
        return;
    }
    let lab = with_many_commits(0xE9);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    let edits = "cd ws/agent-1
        for n in $(seq 40); do echo $n > n.txt; jj commit --quiet -m \"n $n\"; done";
    a.sh(edits).await;
    a.publish("agent-1").await;
    let parts = lab.parts().await;
    assert!(!parts.is_empty());
    a.sh("cd ws/agent-1; echo more > n.txt; jj commit --quiet -m more")
        .await;
    a.publish("agent-1").await;
    assert_eq!(lab.parts().await, parts);
    let log = "cd ws/agent-1; jj log --no-graph -T 'change_id ++ \" \" ++ commit_id ++ \"\\n\"'";
    let operations = "cd ws/agent-1; jj op log --no-graph -T 'id ++ \"\\n\"' | sort";
    let (expected, before) = (a.sh(log).await, a.sh(operations).await);
    b.follow().await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    b.prints(log, &expected).await;
    let after = b.sh(operations).await;
    let after: BTreeSet<&str> = after.lines().collect();
    assert!(before.lines().all(|operation| after.contains(operation)));
    a.stop().await;
    b.stop().await;
}

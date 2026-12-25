//! The edits and commits of a quarantine come back through the mount, for programs that use it.

use super::*;
use space_core::model::{QuarantineInfo, RestoreReport};

impl Host {
    async fn quarantine(&self) -> QuarantineInfo {
        let request = SpaceIpcRequest::ListQuarantines {
            ipc_version: IPC_VERSION_V1,
            name: None,
            after: None,
        };
        match self.ipc(request).await {
            SpaceIpcResponse::Quarantines {
                mut quarantines, ..
            } if quarantines.len() == 1 => quarantines.remove(0),
            other => panic!("expected one quarantine, got {other:?}"),
        }
    }

    async fn restore(&self, of: &QuarantineInfo) -> RestoreReport {
        let restored = self.ipc(SpaceIpcRequest::RestoreQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            snapshot: of.stored.as_ref().unwrap().snapshot,
            workspace: name("agent-1"),
            dry_run: false,
        });
        match restored.await {
            SpaceIpcResponse::QuarantineRestored { report } => *report,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    async fn delete(&self, of: &QuarantineInfo) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::DeleteQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            snapshot: of.stored.as_ref().map(|stored| stored.snapshot),
        })
        .await
    }
}

/// What the first host does while the second has its workspace.
const LOST_WORK: &str = "
    echo built > artifacts/.part; mv artifacts/.part artifacts/report.txt
    seq 5000 > artifacts/.part; mv artifacts/.part artifacts/numbers
    cd ws/agent-1
    git checkout -qb topic
    echo two > two.txt; git add two.txt; git commit -qm two
    echo mine > one.txt; echo '#!/bin/sh' > run; chmod 755 run; ln -s run link";

const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)' 'refs/remotes/space/*@*'";

/// Delete `listed` on a host that shows its commits. A Git command that has locked the refs puts
/// that off, and the record is gone by then.
async fn delete_beside_git(host: &Host, listed: QuarantineInfo) {
    // The name of a ref with `@` is one that Git takes, also once they are packed.
    host.sh("git -C repo/.git pack-refs --all").await;
    let lock = "repo/.git/packed-refs.lock";
    host.sh(&format!(": > {lock}")).await;
    let refused = host.delete(&listed).await;
    let SpaceIpcResponse::Error { reason, .. } = refused else {
        panic!("deleted beside a Git command: {refused:?}");
    };
    assert!(reason.contains("repeat the command"), "{reason}");
    host.sh(&format!("rm {lock}")).await;
    let again = QuarantineInfo {
        stored: None,
        ..listed
    };
    assert_eq!(host.delete(&again).await, SpaceIpcResponse::Ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_find_the_files_and_commits_of_a_quarantine() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEA);
    let (a, b) = (lab.host().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.attach("agent-1", true).await;
    b.sh("echo theirs > ws/agent-1/one.txt").await;
    b.flush("agent-1").await;
    a.sh(LOST_WORK).await;
    let lost = a.sh("git -C ws/agent-1 rev-parse topic").await;
    let daemon = a.daemon.daemon();
    let fenced = Box::pin(daemon.flush_workspace(&name("agent-1"))).await;
    assert!(fenced.unwrap_err().to_string().contains("fenced"));

    // The programs of the new holder see the edits beside their own, and the commits.
    let listed = b.quarantine().await;
    assert!(listed.has_contribution && !listed.is_own);
    let index = b.sh("sha256sum < repo/.git/worktrees/agent-1/index").await;
    let head = b.sh("cat repo/.git/worktrees/agent-1/HEAD").await;
    let report = b.restore(&listed).await;
    assert_eq!((report.written, report.beside), (3, 1), "{report:?}");
    let commits = report.commits.expect("it has commits");
    let place = format!("refs/remotes/space/{}/", listed.id.name);
    assert_eq!((commits.refs, commits.problem), (place.clone(), None));
    b.prints(
        "cat ws/agent-1/one.txt; readlink ws/agent-1/link",
        "theirs\nrun",
    )
    .await;
    b.prints("cat ws/agent-1/one.txt.conflict-*", "mine").await;
    b.prints("ls -l ws/agent-1/run | cut -c1-10", "-rwxr-xr-x")
        .await;
    b.prints(&format!("git -C repo/.git rev-parse {place}topic"), &lost)
        .await;
    let show = format!("git -C repo/.git show {place}topic:two.txt");
    b.prints(&show, "two").await;
    let artifacts = format!(
        "cd artifacts/.ws/{}; cat report.txt; tail -n 1 numbers",
        listed.id.name
    );
    b.prints(&artifacts, "built\n5000").await;
    // It is none of the workspaces that others contribute, so it stays whatever they do.
    b.follow().await;
    b.publish("agent-1").await;
    b.prints(&show, "two").await;
    b.prints(&artifacts, "built\n5000").await;
    // The index and HEAD of the worktree are those of the new holder.
    b.prints("sha256sum < repo/.git/worktrees/agent-1/index", &index)
        .await;
    b.prints("cat repo/.git/worktrees/agent-1/HEAD", &head)
        .await;

    delete_beside_git(&b, listed).await;
    b.prints(REFS, "").await;
    b.prints("ls artifacts/.ws", "").await;
    b.prints("cat ws/agent-1/one.txt.conflict-*", "mine").await;

    // On the host that had them, the tree goes, and its own commits and artifacts stay.
    let left = a.quarantine().await;
    let tree = format!("ls ws/.quarantine/{}/", left.id.name);
    a.prints(&tree, "link\none.txt\nrun\ntwo.txt").await;
    assert_eq!(a.delete(&left).await, SpaceIpcResponse::Ok);
    a.prints("ls ws/.quarantine", "").await;
    a.prints(
        "git -C repo/.git rev-parse topic; cat artifacts/report.txt",
        &format!("{lost}\nbuilt"),
    )
    .await;
    a.stop().await;
    b.stop().await;
}

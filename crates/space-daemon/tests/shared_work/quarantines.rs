//! The edits and commits of a quarantine come back through the mount, for programs that use it.

use super::*;
use space_core::model::{LocalStoreRecord, QuarantineInfo, RestoreReport};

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

    async fn delete(&self, of: &QuarantineInfo, discard_commits: bool) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::DeleteQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            snapshot: of.stored.as_ref().map(|stored| stored.snapshot),
            discard_commits,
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

const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)' 'refs/space/*@*'";

/// Commits and artifacts that a host only shows go with the quarantine, so it is not deleted
/// before they are in a branch and in `artifacts/`.
async fn merge_what_is_lost(host: &Host, listed: &QuarantineInfo) {
    let refusal = || async {
        match host.delete(listed, false).await {
            SpaceIpcResponse::Error { reason, .. } => reason,
            other => panic!("commits were discarded without being asked for: {other:?}"),
        }
    };
    let reason = refusal().await;
    assert!(reason.contains("has 4 commits"), "{reason}");
    for lost in ["topic ", "artifacts/report.txt", "artifacts/numbers"] {
        assert!(reason.contains(lost), "{reason}");
    }
    let name = &listed.id.name;
    let merge = format!("git -C repo/.git branch rescued 'refs/space/{name}/topic'");
    host.sh(&merge).await;
    let reason = refusal().await;
    assert!(reason.contains("has 2 commits"), "{reason}");
    let copy = format!(
        "for one in report.txt numbers; do
           cp artifacts/.ws/{name}/$one artifacts/.part; mv artifacts/.part artifacts/$one
         done"
    );
    host.sh(&copy).await;
    host.publish("agent-1").await;
}

/// Delete `listed` on a host that shows its commits. A Git command that has locked the refs puts
/// that off, and the record is gone by then.
async fn delete_beside_git(host: &Host, listed: QuarantineInfo) {
    // The name of a ref with `@` is one that Git takes, also once they are packed.
    host.sh("git -C repo/.git pack-refs --all").await;
    let lock = "repo/.git/packed-refs.lock";
    host.sh(&format!(": > {lock}")).await;
    let refused = host.delete(&listed, false).await;
    let SpaceIpcResponse::Error { reason, .. } = refused else {
        panic!("deleted beside a Git command: {refused:?}");
    };
    assert!(reason.contains("repeat the command"), "{reason}");
    host.sh(&format!("rm {lock}")).await;
    let again = QuarantineInfo {
        stored: None,
        ..listed
    };
    assert_eq!(host.delete(&again, false).await, SpaceIpcResponse::Ok);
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
    let place = format!("refs/space/{}/", listed.id.name);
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

    merge_what_is_lost(&b, &listed).await;
    // An earlier version has shown them at another place, where they can still be.
    let left = format!("refs/remotes/space/{}/topic", listed.id.name);
    b.sh(&format!("git -C repo/.git update-ref {left} {place}topic"))
        .await;
    delete_beside_git(&b, listed).await;
    b.prints(&format!("git -C repo/.git for-each-ref {left}"), "")
        .await;
    b.follow().await;
    b.prints(REFS, "").await;
    b.prints("ls artifacts/.ws", "").await;
    b.prints("git -C repo/.git show rescued:two.txt", "two")
        .await;
    b.prints("tail -n 1 artifacts/numbers", "5000").await;
    b.prints("cat ws/agent-1/one.txt.conflict-*", "mine").await;

    delete_where_it_was_made(&a, &lost).await;
    a.stop().await;
    b.stop().await;
}

/// On the host that had them, the tree goes, and its own commits and artifacts stay.
async fn delete_where_it_was_made(host: &Host, topic: &str) {
    let left = host.quarantine().await;
    let tree = format!("ls ws/.quarantine/{}/", left.id.name);
    host.prints(&tree, "link\none.txt\nrun\ntwo.txt").await;
    assert_eq!(host.delete(&left, false).await, SpaceIpcResponse::Ok);
    host.prints("ls ws/.quarantine", "").await;
    host.prints(
        "git -C repo/.git rev-parse topic; cat artifacts/report.txt",
        &format!("{topic}\nbuilt"),
    )
    .await;
}

/// A program has a file open that a restore replaces, and writes to it when that is over. The
/// kernel has to go on with a file that has no name any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_can_still_write_to_a_file_that_was_replaced() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEB);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh("seq 3000 > ws/agent-1/open.txt; echo base > ws/agent-1/idle.txt")
        .await;
    a.flush("agent-1").await;
    b.attach("agent-1", true).await;
    a.sh("echo theirs > ws/agent-1/open.txt; echo theirs > ws/agent-1/idle.txt")
        .await;
    let daemon = a.daemon.daemon();
    let fenced = Box::pin(daemon.flush_workspace(&name("agent-1"))).await;
    fenced.unwrap_err();

    let signals = tempfile::tempdir().unwrap();
    let (ready, go) = (signals.path().join("ready"), signals.path().join("go"));
    let program = format!(
        "exec 3>>ws/agent-1/open.txt 4<ws/agent-1/idle.txt
         : > {}; while [ ! -e {} ]; do sleep 0.02; done
         echo late >&3; exec 3>&-; cat <&4",
        ready.display(),
        go.display()
    );
    let restored = async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let report = b.restore(&b.quarantine().await).await;
        std::fs::write(&go, "").unwrap();
        report
    };
    let (read, report) = tokio::join!(b.sh(&program), restored);
    assert_eq!((report.written, report.beside), (2, 0), "{report:?}");
    // What was open could still be read.
    assert_eq!(read.trim(), "base");
    b.flush("agent-1").await;
    let files = "cd ws/agent-1; ls; tail -n 2 open.txt; cat open.txt.conflict-*; cat idle.txt";
    let short = b.quarantine().await.id.host.short_hex();
    let expected =
        format!("idle.txt\nopen.txt\nopen.txt.conflict-{short}\n3000\nlate\ntheirs\ntheirs");
    b.prints(files, &expected).await;
    a.stop().await;
    b.stop().await;
}

/// A host that has lost its local store finds its own artifacts only in the quarantine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_without_its_store_gets_its_own_artifacts_back() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEC);
    let (mut a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh("echo base > ws/agent-1/one.txt").await;
    a.flush("agent-1").await;
    b.attach("agent-1", true).await;
    a.sh("echo mine > ws/agent-1/one.txt
         echo built > artifacts/.part; mv artifacts/.part artifacts/report.txt")
        .await;
    let fenced = Box::pin(a.daemon.daemon().flush_workspace(&name("agent-1"))).await;
    fenced.unwrap_err();

    let store = LocalStoreRecord::store_dir(&a.node.state_dir(), &lab.auth.config.space_name);
    let ended = a.daemon.shutdown().await;
    ended.unwrap();
    assert!(store.exists(), "it has a quarantine");
    std::fs::remove_dir_all(store).unwrap();
    a.daemon = lab.start_daemon(&a.node, false);
    a.grant(&lab, &["agent-1", "agent-2"]).await;
    a.attach("agent-1", true).await;

    let listed = a.quarantine().await;
    assert!(listed.is_own && !listed.is_local, "{listed:?}");
    let commits = a.restore(&listed).await.commits.expect("it has artifacts");
    assert_eq!(commits.problem, None);
    let shown = format!(
        "cat ws/agent-1/one.txt artifacts/.ws/{}/report.txt",
        listed.id.name
    );
    a.prints(&shown, "mine\nbuilt").await;
    a.stop().await;
    b.stop().await;
}

/// The commit and the message of a tag are in no branch, and a restore shows no tags.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quarantine_is_not_deleted_with_a_tag_that_is_nowhere_else() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xED);
    let (a, b) = (lab.host().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.attach("agent-1", true).await;
    a.sh("cd ws/agent-1; echo mine > one.txt; cd ../../repo/.git
         git tag light $(git commit-tree -m light 'main^{tree}'); git tag same main
         git tag -a noted -m noted main; git update-ref refs/remotes/origin/main light")
        .await;
    let (light, noted) = (a.rev("light").await, a.rev("noted").await);
    let fenced = Box::pin(a.daemon.daemon().flush_workspace(&name("agent-1"))).await;
    fenced.unwrap_err();

    let listed = b.quarantine().await;
    b.restore(&listed).await;
    let shown = &listed.id.name;
    b.sh(&format!(
        "git -C repo/.git branch main 'refs/space/{shown}/main'"
    ))
    .await;
    let SpaceIpcResponse::Error { reason, .. } = b.delete(&listed, false).await else {
        panic!("tags were discarded without being asked for");
    };
    assert!(reason.contains("has 2 commits"), "{reason}");
    for lost in [
        format!("refs/tags/light {light}"),
        format!("refs/tags/noted {noted}"),
    ] {
        assert!(reason.contains(&lost), "{reason}");
    }
    // What the message says is enough to keep them.
    b.sh(&format!(
        "cd repo/.git; git update-ref refs/tags/light {light}
         git update-ref refs/tags/noted {noted}"
    ))
    .await;
    assert_eq!(b.delete(&listed, false).await, SpaceIpcResponse::Ok);
    b.prints("git -C repo/.git cat-file -p noted | tail -n 1", "noted")
        .await;
    a.stop().await;
    b.stop().await;
}

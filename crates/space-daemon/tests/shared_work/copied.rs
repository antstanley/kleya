//! Work that moves between a host with a mount and one that has the Space as a local copy.

use super::*;
use crate::disk_support::{disk_dir, DiskDir};
use space_core::model::LocalCopyState;
use std::collections::BTreeMap;

/// A host that has the Space as a local copy, and the directory of that.
pub(super) struct Copied(pub(super) Host, #[allow(dead_code)] DiskDir);

impl std::ops::Deref for Copied {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.0
    }
}

impl Copied {
    /// Begin a copy with `workspace`.
    pub(super) async fn new(lab: &Lab, workspace: &str) -> Self {
        let dir = disk_dir();
        let node = Node::new().await;
        std::fs::create_dir(node.tmp.path().join("home")).unwrap();
        let mount = dir.path().join("work");
        let host = Host {
            _guard: MountGuard::with_limit(&mount, lab.limit),
            daemon: lab.start_daemon(&node, false),
            step_limit: lab.limit / 4,
            node,
            mount,
        };
        let mut attach = lab
            .grant_for(&host.daemon, &host.mount, &["agent-1", "agent-2"])
            .await;
        if let SpaceIpcRequest::AttachGrant {
            copy,
            workspace: wanted,
            lease_mode,
            ..
        } = &mut attach
        {
            *copy = true;
            *wanted = Some(name(workspace));
            *lease_mode = Some(LeaseMode::Optimistic);
        }
        assert_eq!(host.ipc(attach).await, SpaceIpcResponse::Ok);
        let copied = Self(host, dir);
        copied.copy_in().await;
        copied
    }

    /// Have the daemon do what it does by itself until all workspaces are there.
    async fn copy_in(&self) {
        let since = Instant::now();
        loop {
            let ipc_version = IPC_VERSION_V1;
            let status = self.ipc(SpaceIpcRequest::Status { ipc_version }).await;
            let SpaceIpcResponse::Status { copy, .. } = status else {
                panic!("expected a status, got {status:?}");
            };
            let copy = copy.expect("there is a copy");
            assert!(copy.failed.is_empty(), "{copy:?}");
            if copy.copying.is_empty() {
                assert_eq!(copy.state, LocalCopyState::Ready, "{copy:?}");
                return;
            }
            assert!(since.elapsed() < STEP_LIMIT, "{copy:?}");
            Box::pin(self.daemon.daemon().tend_local_copy()).await;
        }
    }

    pub(super) async fn join(&self, workspace: &str) {
        self.attach(workspace, false).await;
        self.copy_in().await;
    }

    /// Store everything of the workspace, as `kleya space ws flush` does.
    pub(super) async fn store(&self, workspace: &str) {
        let flushed = self.ipc(SpaceIpcRequest::WsFlush {
            ipc_version: IPC_VERSION_V1,
            workspace: name(workspace),
        });
        assert_eq!(flushed.await, SpaceIpcResponse::Ok);
    }
}

/// Whether the disk of the copies takes `one` and `other` for one name.
fn is_one_file(one: &str, other: &str) -> bool {
    let dir = disk_dir();
    std::fs::write(dir.path().join(one), "").unwrap();
    dir.path().join(other).exists()
}

/// Names of the refs in what [`moves::OWN_REFS`] prints, by their commits.
fn by_commit(refs: &str) -> BTreeMap<&str, &str> {
    let refs = refs.lines().map(|line| line.split_once(' ').unwrap());
    refs.collect()
}

/// `KLEYA_COPY_TEST_DIR` can name a directory on a disk that ignores case, such as an XFS that was
/// made with `-n version=ci`. There Git refuses many of these refs beside each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_whose_names_differ_only_in_case_come_to_a_copy() {
    if !can_mount() {
        return;
    }
    let (ignores_case, ignores_form) = (
        is_one_file("Foo", "foo"),
        is_one_file("caf\u{e9}", "cafe\u{301}"),
    );
    let lab = Lab::new(0xF5);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let refs = a.make_refs_of_one_file().await;
    a.release("agent-1").await;

    let b = Copied::new(&lab, "agent-1").await;
    let shared = b.shared().await;
    assert_eq!(shared.last_error, None);
    let there = b.sh(moves::OWN_REFS).await;
    let (wanted, found) = (by_commit(&refs), by_commit(&there));
    let renamed = wanted
        .iter()
        .filter(|(oid, name)| found.get(*oid) != Some(*name));
    let renamed: Vec<_> = renamed.map(|(oid, name)| (*name, found.get(oid))).collect();
    // Three pairs of branches, the tags, and the two forms of a letter.
    let copies = 4 * usize::from(ignores_case) + usize::from(ignores_form);
    assert_eq!(shared.diverged_refs.len(), copies, "{shared:?}");
    assert_eq!(
        renamed.len(),
        copies + usize::from(ignores_case),
        "{renamed:?}"
    );
    for (name, copy) in renamed {
        // The next fetch brings a remote-tracking ref.
        let is_there = copy.is_some_and(|copy| copy.contains("space-diverged/"));
        assert_eq!(is_there, !name.starts_with("refs/remotes/"), "{name}");
    }
    b.sh("git -C repo/.git fsck --connectivity-only").await;

    // They have their names on the next hosts, on one that had them and on one that did not.
    b.store("agent-1").await;
    b.release("agent-1").await;
    a.attach("agent-1", false).await;
    a.prints(moves::OWN_REFS, &refs).await;
    a.publish("agent-1").await;
    a.release("agent-1").await;
    let c = lab.host().await;
    c.attach("agent-1", false).await;
    c.prints(moves::OWN_REFS, &refs).await;
    for host in [&a, &c] {
        let shared = host.shared().await;
        assert_eq!((shared.last_error, shared.diverged_refs), (None, vec![]));
    }
    b.0.stop().await;
    a.stop().await;
    c.stop().await;
}

/// `jj` takes a ref that one of its operations names and Git does not have for deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_that_differ_only_in_case_go_through_a_copy_to_jj() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF7);
    let (owner, a) = jj_files::owner_and_limited(&lab).await;
    a.in_workspace(
        "git init -q --bare \"$HOME/origin.git\"
         jj git remote add origin \"$HOME/origin.git\"
         jj commit --quiet -m work; jj bookmark create --quiet feat Feat -r @-
         commit=$(git rev-parse HEAD)
         for name in tags/v1 tags/V1 remotes/origin/feat remotes/origin/Feat; do
             git update-ref refs/$name $commit
         done
         jj git import --quiet",
    )
    .await;
    let names = a.jj_names().await;
    for name in ["Feat origin ", "feat origin ", "V1 ", "v1 "] {
        assert!(names.contains(name), "{names}");
    }
    a.release("agent-1").await;

    let b = Copied::new(&lab, "agent-1").await;
    b.store("agent-1").await;
    b.release("agent-1").await;
    let c = lab.host_for(&["agent-1"]).await;
    c.attach("agent-1", false).await;
    assert_eq!(c.jj_names().await, names);
    b.0.stop().await;
    for host in [owner, a, c] {
        host.stop().await;
    }
}

/// One such pair would otherwise keep the refs of all hosts from this one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contributions_with_names_that_differ_only_in_case_show_in_a_copy() {
    if !can_mount() {
        return;
    }
    let ignores_case = is_one_file("Foo", "foo");
    let lab = Lab::new(0xF6);
    let a = lab.host().await;
    let b = Copied::new(&lab, "agent-2").await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("cd repo/.git; for name in Foo Head foo; do git update-ref refs/heads/$name main; done")
        .await;
    a.publish("agent-1").await;
    let all = ["Foo", "Head", "foo", "head", "main"];
    for _ in 0..2 {
        b.follow().await;
        let shown = all
            .iter()
            .filter(|name| !ignores_case || !["Head", "foo"].contains(name));
        let shown: Vec<_> = shown.map(|name| format!("space/agent-1/{name}")).collect();
        b.prints(SHOWN, &shown.join("\n")).await;
    }
    // There is room now.
    a.sh("git -C repo/.git update-ref -d refs/heads/Foo").await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints("git -C repo/.git rev-parse space/agent-1/foo", &{
        a.sh("git -C repo/.git rev-parse main").await
    })
    .await;
    b.0.stop().await;
    a.stop().await;
}

const STATUS: &str = "git -C ws/agent-1 status --porcelain";
const SHOWN: &str = "git -C repo/.git for-each-ref --format='%(refname:lstrip=2)' refs/remotes";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_moves_from_a_mount_to_a_copy_and_back() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF1);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    // A rebase that stops, a staged file and one that Git does not know.
    let conflict = "cd ws/agent-1
        git switch -qc side; echo side > one.txt; git commit -qam side
        git switch -q main; echo main > one.txt; git commit -qam main
        git switch -q side; git rebase -q main || true
        echo two > two.txt; git add two.txt; echo three > three.txt";
    a.try_sh(conflict).await;
    let changes = a.sh(STATUS).await;
    assert_eq!(changes, "UU one.txt\nA  two.txt\n?? three.txt");
    let refs = "git -C repo/.git for-each-ref refs/heads";
    let branches = a.sh(refs).await;
    a.release("agent-1").await;

    let b = Copied::new(&lab, "agent-1").await;
    b.prints(STATUS, &changes).await;
    b.prints(refs, &branches).await;
    b.sh("cd ws/agent-1; echo both > one.txt; git add one.txt
          GIT_EDITOR=true git rebase --continue; git switch -qc more
          echo more > more.txt; git add more.txt")
        .await;
    b.prints("git -C ws/agent-1 log --format=%s side", "side\nmain\none")
        .await;
    b.sh("git -C repo/.git fsck --connectivity-only").await;
    let branches = b.sh(refs).await;
    b.store("agent-1").await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    a.prints(STATUS, "A  more.txt\n?? three.txt").await;
    a.prints("git -C ws/agent-1 symbolic-ref HEAD", "refs/heads/more")
        .await;
    a.prints(refs, &branches).await;
    assert_eq!(a.shared().await.last_error, None);
    a.sh("cd ws/agent-1; git commit -qm more").await;
    let more = a.sh("git -C ws/agent-1 rev-parse more").await;
    a.release("agent-1").await;

    // The copy still has the repository, whose branches stay where programs have them.
    b.join("agent-1").await;
    b.prints(STATUS, "?? three.txt").await;
    b.prints("git -C ws/agent-1 rev-parse HEAD", &more).await;
    assert_eq!(b.shared().await.last_error, None);
    b.0.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_of_a_mount_and_a_copy_show_on_the_other() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF2);
    let a = lab.host().await;
    let b = Copied::new(&lab, "agent-2").await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    // Random content, so that the pack is one that nobody has.
    a.sh(
        "cd ws/agent-1; head -c 300000 /dev/urandom > big; git add big; git commit -qm big
          git -C ../../repo/.git repack -adq",
    )
    .await;
    let first = a.sh("git -C ws/agent-1 rev-parse main").await;
    a.publish("agent-1").await;

    b.follow().await;
    b.prints(SHOWN, "space/agent-1/head\nspace/agent-1/main")
        .await;
    b.prints("git -C repo/.git rev-parse space/agent-1/main", &first)
        .await;
    b.sh("git -C repo/.git fsck --connectivity-only").await;
    b.prints(
        "ls repo/.git/objects/pack | sed 's/.*\\.//' | sort -u",
        "idx\npack\nrev",
    )
    .await;
    // Only the daemon has written to `refs/remotes`, and no branch has come from there.
    b.prints("git -C repo/.git for-each-ref refs/heads", "")
        .await;

    b.sh(
        "git -C repo/.git worktree add -q -b mine \"$PWD/ws/agent-2\" space/agent-1/main
          cd ws/agent-2; echo mine > mine.txt; git add mine.txt; git commit -qm mine
          git -C ../../repo/.git repack -adq",
    )
    .await;
    let second = b.sh("git -C ws/agent-2 rev-parse HEAD").await;
    b.store("agent-2").await;
    a.follow().await;
    a.prints("git -C repo/.git rev-parse space/agent-2/mine", &second)
        .await;
    a.sh("git -C repo/.git fsck --connectivity-only").await;

    // What a program does to these refs is undone, and what leaves the store leaves the disk.
    b.sh(
        "git -C repo/.git update-ref -d refs/remotes/space/agent-1/main
          rm -r repo/.git/refs/remotes",
    )
    .await;
    a.sh("cd ws/agent-1; git switch -qc other; git branch -D main")
        .await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(SHOWN, "space/agent-1/head\nspace/agent-1/other")
        .await;
    b.0.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_further_workspace_moves_no_branch_of_a_copy() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF3);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main")
        .await;
    a.publish("agent-1").await;
    a.release("agent-1").await;
    let b = Copied::new(&lab, "agent-1").await;
    b.sh("cd ws/agent-1; echo here > here.txt; git add here.txt; git commit -qm here")
        .await;
    let here = b.sh("git -C ws/agent-1 rev-parse main").await;
    let before = b.sh("git -C ws/agent-1 rev-parse topic").await;

    // The other host goes on with `main` too, and with its own branch.
    a.sh(
        "cd ws/agent-2; echo there > there.txt; git add there.txt; git commit -qm there
          git -C ../../repo/.git update-ref refs/heads/main topic",
    )
    .await;
    let there = a.sh("git -C ws/agent-2 rev-parse topic").await;
    a.release("agent-2").await;
    b.join("agent-2").await;
    b.prints("git -C ws/agent-1 rev-parse main", &here).await;
    b.prints("git -C ws/agent-1 status --porcelain", "").await;
    b.prints(
        "git -C ws/agent-2 rev-parse HEAD topic",
        &format!("{there}\n{before}"),
    )
    .await;
    let copies = "git -C repo/.git for-each-ref --format='%(objectname)' \
                  refs/heads/space-diverged";
    b.prints(copies, &format!("{there}\n{there}")).await;
    assert_eq!(b.shared().await.diverged_refs.len(), 2);
    b.sh("git -C repo/.git fsck --connectivity-only").await;
    b.0.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_branches_show_beside_those_of_a_copy() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xF4);
    let a = lab.publisher().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git config remote.origin.url https://example.com/work.git")
        .await;
    a.publish("agent-1").await;
    let first = a.sh("git -C ws/agent-1 rev-parse main").await;
    a.daemon.daemon().publish_shared().await.unwrap();
    let b = Copied::new(&lab, "agent-2").await;
    let url = "git -C repo/.git config remote.origin.url";
    b.prints(url, "https://example.com/work.git").await;
    b.daemon.daemon().publish_shared().await.unwrap();
    let main = "git -C repo/.git rev-parse space-shared/main";
    b.prints(main, &first).await;
    b.prints("git -C repo/.git for-each-ref refs/heads", "")
        .await;
    b.sh("git -C repo/.git worktree add -q -b main \"$PWD/ws/agent-2\" space-shared/main")
        .await;

    a.sh(
        "git -C repo/.git config remote.origin.url https://example.com/other.git
          cd ws/agent-1; echo two > two.txt; git add two.txt; git commit -qm two",
    )
    .await;
    let second = a.sh("git -C ws/agent-1 rev-parse main").await;
    a.publish("agent-1").await;
    a.daemon.daemon().publish_shared().await.unwrap();
    b.daemon.daemon().publish_shared().await.unwrap();
    b.prints(main, &second).await;
    b.prints("git -C ws/agent-2 rev-parse main", &first).await;
    b.prints("git -C ws/agent-2 status --porcelain", "").await;
    // Only programs change the settings of a repository on the disk.
    b.prints(url, "https://example.com/work.git").await;
    b.sh("cd ws/agent-2; git merge -q --ff-only space-shared/main; cat two.txt")
        .await;
    assert_eq!(b.shared().await.last_error, None);
    b.0.stop().await;
    a.stop().await;
}

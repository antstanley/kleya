//! What must stay true of commits and branches while workspaces move between hosts with others.

use super::*;
use space_core::limits::FILE_NAME_BYTES_MAX;
use std::{ffi::OsString, os::unix::fs::PermissionsExt as _, path::Path};

/// The repository of [`GIT_REPOSITORY`] in another workspace, with other commits and branches.
fn repository_in(workspace: &str, branch: &str) -> String {
    GIT_REPOSITORY
        .replace("agent-1", workspace)
        .replace("-b main", &format!("-b {branch}"))
        .replace("one", branch)
}

/// Refs of which many disks could only have every second one: they differ in case, in the form of
/// a letter with an accent, or have the name of a directory of the other one but for its case.
pub(super) const REFS_OF_ONE_FILE: [&str; 12] = [
    "refs/heads/Dir/a",
    "refs/heads/Foo",
    "refs/heads/Fox/x",
    "refs/heads/cafe\u{301}",
    "refs/heads/caf\u{e9}",
    "refs/heads/dir/b",
    "refs/heads/foo",
    "refs/heads/fox",
    "refs/remotes/origin/A",
    "refs/remotes/origin/a",
    "refs/tags/V1",
    "refs/tags/v1",
];

/// Refs that are not from other hosts, with their commits.
pub(super) const OWN_REFS: &str = "git -C repo/.git for-each-ref \
    --format='%(objectname) %(refname)' refs/heads refs/remotes/origin refs/space-diverged refs/tags";

impl Host {
    /// Make [`REFS_OF_ONE_FILE`], each with a commit of its own. Returns all refs.
    pub(super) async fn make_refs_of_one_file(&self) -> String {
        for name in REFS_OF_ONE_FILE {
            self.sh(&format!(
                "cd repo/.git; commit=$(git commit-tree -p main -m '{name}' 'main^{{tree}}')
                 git update-ref '{name}' $commit"
            ))
            .await;
        }
        let refs = self.sh(OWN_REFS).await;
        assert_eq!(refs.lines().count(), REFS_OF_ONE_FILE.len() + 1, "{refs}");
        refs
    }
}

/// The server of a mount tells all names apart, whatever the disk below it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_whose_names_differ_only_in_case_move_between_mounts() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE8);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let refs = a.make_refs_of_one_file().await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints(OWN_REFS, &refs).await;
    let shared = b.shared().await;
    assert_eq!((shared.last_error, shared.diverged_refs), (None, vec![]));
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_stay_when_a_workspace_that_did_not_carry_them_comes_back() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE0);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git branch keep main").await;
    let kept = a.sh("git -C repo/.git rev-parse keep").await;
    a.publish("agent-1").await;
    a.publish("agent-2").await;
    a.release("agent-2").await;

    b.attach("agent-2", false).await;
    b.sh(&repository_in("agent-2", "other")).await;
    b.release("agent-2").await;

    a.attach("agent-2", false).await;
    assert_eq!(a.shared().await.last_error, None);
    a.prints("git -C repo/.git rev-parse keep", &kept).await;
    a.prints("git -C repo/.git log -1 --format=%s other", "other")
        .await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_stay_when_another_workspace_carries_them_on_the_other_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE1);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-2", false).await;
    a.sh(&repository_in("agent-2", "main")).await;
    a.sh("git -C repo/.git branch keep main").await;
    let kept = a.sh("git -C repo/.git rev-parse keep").await;
    a.release("agent-2").await;

    b.attach("agent-1", false).await;
    b.attach("agent-2", false).await;
    // The snapshot that names the branches is only replaced once another one does.
    b.flush("agent-2").await;
    c.follow().await;
    let shown = "git -C repo/.git for-each-ref --format='%(objectname)' \
                 'refs/space/*/keep' | sort -u";
    c.prints(shown, &kept).await;
    b.flush("agent-1").await;
    // The other one has outdated branches now.
    b.publish("agent-2").await;
    c.follow().await;
    let names = "git -C repo/.git for-each-ref --format='%(refname:lstrip=2)'";
    c.prints(names, "agent-1/keep\nagent-1/main\nagent-2/head")
        .await;
    b.release("agent-2").await;

    a.attach("agent-2", false).await;
    assert_eq!(a.shared().await.last_error, None);
    a.prints("git -C repo/.git rev-parse keep", &kept).await;
    for host in [a, b, c] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_without_a_bookmark_keep_a_name_when_operations_are_set_aside() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE2);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; echo two > two.txt; jj describe --quiet -m two")
        .await;
    let current = a
        .sh("cd ws/agent-1; jj log --no-graph -r @ -T commit_id")
        .await;
    a.release("agent-1").await;

    b.attach("agent-2", false).await;
    b.sh(&JJ_REPOSITORY
        .replace("agent-1", "agent-2")
        .replace("topic", "mine"))
        .await;
    // There are as many concurrent operations as `jj` is asked to merge at most.
    b.sh(
        "cd ws/agent-2; op=$(jj op log --no-graph -n 1 -T 'id.short(64)')
          for n in $(seq 16); do
            jj --quiet --at-operation $op bookmark create -r @ other-$n || exit 1
          done",
    )
    .await;
    b.attach("agent-1", false).await;
    let problem = b
        .shared()
        .await
        .last_error
        .expect("operations are set aside");
    assert!(problem.contains("not used"), "{problem}");
    let count = format!("git -C repo/.git for-each-ref --contains {current} | wc -l");
    let (_, names) = b.try_sh(&count).await;
    assert_ne!(names.trim(), "0", "nothing names the current commit");
    b.flush("agent-2").await;
    b.publish("agent-1").await;
    c.follow().await;
    let subject = format!("git -C repo/.git log -1 --format=%s {current}");
    c.prints(&subject, "two").await;
    let (_, names) = c.try_sh(&count).await;
    assert_ne!(
        names.trim(),
        "0",
        "nothing names the current commit elsewhere"
    );
    for host in [a, b, c] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_merge_of_a_contribution_can_be_finished_elsewhere() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE3);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(
        "cd ws/agent-1; git switch -qc side; echo side > one.txt; git commit -qam side
          git switch -q main",
    )
    .await;
    a.publish("agent-1").await;
    b.attach("agent-2", false).await;
    b.follow().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s space/agent-1/side",
        "side",
    )
    .await;
    b.sh(
        "git -C repo/.git worktree add -q -b merged \"$PWD/ws/agent-2\" space/agent-1/main
          cd ws/agent-2; echo mine > one.txt; git commit -qam mine
          ! git merge -q space/agent-1/side",
    )
    .await;
    b.publish("agent-2").await;
    // The origin forgets the commit that is being merged.
    a.sh(
        "cd ws/agent-1; git branch -qD side; rm -rf ../../repo/.git/logs
          rm -rf ../../repo/.git/worktrees/agent-1/logs; git gc -q --prune=now",
    )
    .await;
    a.publish("agent-1").await;
    b.release("agent-2").await;
    assert!(lab.collect_garbage().await > 0);

    c.attach("agent-2", false).await;
    c.prints("cat ws/agent-2/one.txt | grep -c '^[=<>]'", "3")
        .await;
    c.sh(
        "cd ws/agent-2; echo both > one.txt; git add one.txt; git commit -qm both
          git log --format=%s HEAD^2 > /dev/null",
    )
    .await;
    c.publish("agent-2").await;
    c.release("agent-2").await;

    // The merge has ended for the host that began it, too.
    b.attach("agent-2", false).await;
    b.prints("git -C ws/agent-2 log -1 --format=%s", "both")
        .await;
    b.prints("ls repo/.git/worktrees/agent-2 | grep MERGE_ || true", "")
        .await;
    for host in [a, b, c] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_in_the_state_of_a_worktree_does_not_move() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE4);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(
        "cd repo/.git/worktrees/agent-1; mkdir -p logs; rm -f logs/HEAD
          ln -s ../../../../../elsewhere logs/HEAD; ln -s /etc/hosts ORIG_HEAD",
    )
    .await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints("git -C ws/agent-1 log -1 --format=%s", "one")
        .await;
    b.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two")
        .await;
    // The only one is what the host has made itself.
    b.prints(
        "find repo/.git -type l",
        "repo/.git/worktrees/agent-1/info/exclude",
    )
    .await;
    b.stop().await;
    a.stop().await;
}

/// Git says of the tree without entries that it is there, whether it is or not. `jj` makes a commit
/// with it in each new repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_empty_tree_reaches_the_next_host() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9D);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh("git -C repo worktree add -q --orphan -b main ../ws/agent-1
          cd ws/agent-1; jj git init --quiet --colocate
          echo one > one.txt; jj commit --quiet -m one; jj bookmark create --quiet main -r @-")
        .await;
    let check = "git -C repo fsck --strict --no-dangling";
    a.sh(check).await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.sh(check).await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_that_another_workspace_has_checked_out_does_not_move() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEE);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.release("agent-1").await;
    b.attach("agent-2", false).await;
    b.sh("git -C repo/.git worktree add -q -f \"$PWD/ws/agent-2\" main")
        .await;
    a.attach("agent-1", false).await;
    a.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two")
        .await;
    a.publish("agent-1").await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    // Its index would not fit to another commit.
    b.prints("git -C ws/agent-2 status --porcelain --branch", "## main")
        .await;
    let subject = "git -C ws/agent-1 log -1 --format=%s";
    b.prints(&format!("{subject} main"), "one").await;
    b.prints(&format!("{subject} HEAD"), "two").await;
    let copies = b.shared().await.diverged_refs;
    assert_eq!(copies.len(), 1, "{copies:?}");
    b.prints(&format!("{subject} {}", copies[0]), "two").await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn artifacts_that_do_not_fit_beside_those_of_the_host_get_another_name() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEF);
    let (a, b) = (lab.host().await, lab.host().await);
    let long = "n".repeat(FILE_NAME_BYTES_MAX);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(&format!(
        "cd artifacts; mkdir -p dir/sub
          for to in dir/sub/x dir/y {long}; do echo theirs > .part; mv .part $to; done"
    ))
    .await;
    a.publish("agent-1").await;
    a.release("agent-1").await;
    b.sh(&format!(
        "cd artifacts; for to in dir {long}; do echo ours > .part; mv .part $to; done"
    ))
    .await;

    b.attach("agent-1", false).await;
    assert_eq!(b.shared().await.last_error, None);
    b.prints("git -C ws/agent-1 log -1 --format=%s", "one")
        .await;
    b.prints(&format!("cd artifacts; cat dir {long}"), "ours\nours")
        .await;
    let copies = b.shared().await.conflict_paths;
    assert_eq!(copies.len(), 3, "{copies:?}");
    b.prints(
        &format!("cat {}", copies.join(" ")),
        "theirs\ntheirs\ntheirs",
    )
    .await;
    b.prints("cd artifacts/dir.conflict-*; ls", "sub\ny").await;
    b.sh(&format!("rm {}", copies.join(" "))).await;
    a.stop().await;
    b.stop().await;
}

/// A commit on `topic` whose file has other content than its name says.
const DAMAGED_COMMIT: &str = "
    cd ws/agent-1; git switch -q topic; echo good > new.txt; git add new.txt; git commit -qm new
    forged=$(echo forged | git hash-object -w --stdin); good=$(git rev-parse HEAD:new.txt)
    git switch -q main; cd ../../repo/.git/objects
    mv -f ${forged:0:2}/${forged:2} ${good:0:2}/${good:2}";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_with_missing_commits_is_not_taken_for_a_deleted_one() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xED);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(&repository_in("agent-1", "main")).await;
    a.sh("git -C repo/.git branch topic main; git -C repo/.git branch old main")
        .await;
    a.publish("agent-1").await;
    let first = a.sh("git -C repo/.git rev-parse topic").await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.sh(DAMAGED_COMMIT).await;
    b.sh("git -C repo/.git branch -D old").await;
    b.flush("agent-1").await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    let problem = a.shared().await.last_error.expect("a problem");
    assert!(problem.contains("object"), "{problem}");
    let branches =
        "git -C repo/.git for-each-ref --format='%(refname:short) %(objectname)' refs/heads";
    a.prints(branches, &format!("main {first}\ntopic {first}"))
        .await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bookmarks_are_shown_if_another_workspace_is_the_one_of_jj() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEC);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(&JJ_REPOSITORY.replace("agent-1", "agent-2")).await;
    a.publish("agent-1").await;
    b.follow().await;
    b.prints(
        "git -C repo/.git log -1 --format=%s space/agent-1/topic",
        "one",
    )
    .await;
    a.stop().await;
    b.stop().await;
}

/// Let programs of this process find Git, but no `jj`. `None` if the system itself has one.
///
/// Nextest runs each test in a process of its own.
pub(super) fn hide_jj(dir: &Path) -> Option<OsString> {
    let system = "/usr/bin:/bin:/usr/sbin:/sbin";
    let has = |dir: &Path, program: &str| dir.join(program).is_file();
    if std::env::split_paths(system).any(|dir| has(&dir, "jj")) {
        return None;
    }
    let before = std::env::var_os("PATH")?;
    let git = std::env::split_paths(&before).find(|dir| has(dir, "git"))?;
    std::os::unix::fs::symlink(git.join("git"), dir.join("git")).unwrap();
    std::env::set_var("PATH", format!("{}:{system}", dir.display()));
    Some(before)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_go_through_a_host_without_jj() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEB);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.publish("agent-1").await;
    let operations = "cd ws/agent-1; jj --ignore-working-copy op log --no-graph -T 'id ++ \"\n\"'";
    let expected = a.sh(operations).await;
    a.release("agent-1").await;

    let dir = tempfile::tempdir().unwrap();
    if let Some(path) = hide_jj(dir.path()) {
        b.attach("agent-1", false).await;
        b.sh("echo two > ws/agent-1/two.txt").await;
        b.publish("agent-1").await;
        let left = b.shared().await.unpublished;
        // A service manager starts the daemon without the `PATH` of its user. The one of Homebrew is
        // found then, whose directories the group `admin` can write to.
        let elsewhere = ["/opt/homebrew/bin/jj", "/usr/local/bin/jj"];
        if elsewhere.iter().any(|jj| Path::new(jj).is_file()) {
            assert_eq!(left, [""; 0]);
        } else {
            assert_eq!(left, ["jj: jj is not installed"]);
            let bin = b.home().join(".cargo/bin");
            std::fs::create_dir_all(&bin).unwrap();
            let shared = std::fs::Permissions::from_mode(0o777);
            std::fs::set_permissions(&bin, shared).unwrap();
            let jj = std::env::split_paths(&path).map(|dir| dir.join("jj"));
            let jj = jj.into_iter().find(|jj| jj.is_file()).unwrap();
            std::os::unix::fs::symlink(jj, bin.join("jj")).unwrap();
            b.sh("echo three > ws/agent-1/three.txt").await;
            b.publish("agent-1").await;
            let left = b.shared().await.unpublished;
            assert!(left[0].contains(".cargo/bin/jj is not used"), "{left:?}");

            let own = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&bin, own).unwrap();
            b.sh("echo four > ws/agent-1/four.txt").await;
            b.publish("agent-1").await;
            assert_eq!(b.shared().await.unpublished, [""; 0]);
        }
        b.release("agent-1").await;
        std::env::set_var("PATH", path);
    }
    c.attach("agent-1", false).await;
    c.prints(operations, &expected).await;
    c.prints(
        "cd ws/agent-1; jj log --no-graph -r topic -T description",
        "one",
    )
    .await;
    for host in [a, b, c] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repositories_of_submodules_stay_where_they_are() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xEA);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let state = "repo/.git/worktrees/agent-1";
    a.sh(&format!(
        "mkdir -p {state}/modules/lib; echo a > {state}/modules/lib/HEAD
         echo '[core]' > {state}/config.worktree"
    ))
    .await;
    a.publish("agent-1").await;
    let left = a.shared().await.unpublished;
    let names = [
        "worktrees/agent-1/config.worktree",
        "worktrees/agent-1/modules",
    ];
    assert!(
        names.iter().all(|it| left.iter().any(|name| name == it)),
        "{left:?}"
    );
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    b.prints("git -C ws/agent-1 log -1 --format=%s", "one")
        .await;
    b.prints(
        &format!("ls {state} | grep -c 'modules\\|config' || true"),
        "0",
    )
    .await;
    b.sh(
        "echo two > ws/agent-1/two.txt; git -C ws/agent-1 add .; git -C ws/agent-1 commit -qm two",
    )
    .await;
    b.publish("agent-1").await;
    b.release("agent-1").await;

    a.attach("agent-1", false).await;
    a.prints("git -C ws/agent-1 log -1 --format=%s", "two")
        .await;
    a.prints(
        &format!("cat {state}/modules/lib/HEAD {state}/config.worktree"),
        "a\n[core]",
    )
    .await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_ref_of_the_new_holder_costs_no_branch() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE5);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let main = a.sh("git -C ws/agent-1 rev-parse main").await;
    a.release("agent-1").await;
    b.sh("mkdir -p repo/.git/refs/heads
          echo 1111111111111111111111111111111111111111 > repo/.git/refs/heads/broken")
        .await;
    b.attach("agent-1", false).await;
    b.prints("git -C repo/.git rev-parse main", &main).await;
    b.publish("agent-1").await;
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_without_a_name_move_on_with_the_operations_that_know_them() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xE7);
    let (a, b, c) = (lab.host().await, lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh(
        "cd ws/agent-1; echo aside > aside.txt; jj describe --quiet -m aside
          jj new --quiet topic; echo two > two.txt; jj describe --quiet -m draft
          jj describe --quiet -m two",
    )
    .await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    assert_eq!(b.shared().await.last_error, None);
    // Git deletes what nothing names.
    b.sh("git -C repo/.git gc -q --prune=now").await;
    b.sh("cd ws/agent-1; jj new --quiet -m three; echo three > three.txt; jj status --quiet")
        .await;
    b.release("agent-1").await;
    b.stop().await;
    assert!(lab.collect_garbage().await > 0);

    c.attach("agent-1", false).await;
    assert_eq!(c.shared().await.last_error, None);
    c.sh("cd ws/agent-1; jj log --no-graph -r 'all()' -T 'description ++ \"\\n\"'")
        .await;
    c.prints(
        "cd ws/agent-1; jj file show -r 'description(substring:aside)' aside.txt",
        "aside",
    )
    .await;
    c.sh("cd ws/agent-1; for n in 1 2 3; do jj undo --quiet; done; jj log --no-graph -r @")
        .await;
    a.stop().await;
    c.stop().await;
}

/// No copy has a place below a branch of that name. It is kept beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_in_the_place_of_the_copies_holds_nothing_up() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9B);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("cd repo/.git; git tag v1 main; git branch side main")
        .await;
    a.publish("agent-1").await;
    b.sh("git init -q --bare repo/.git; cd repo/.git
          other=$(git commit-tree -m other $(git mktree < /dev/null))
          git branch space-diverged $other; git branch side $other; git tag v1 $other
          git update-ref refs/space-diverged $other")
        .await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    assert_eq!(b.shared().await.last_error, None);
    let side = a.sh("git -C repo/.git rev-parse side").await;
    let shared = b.shared().await;
    assert_eq!(shared.diverged_refs.len(), 2, "{shared:?}");
    for copy in &shared.diverged_refs {
        b.prints(
            &format!("git -C repo/.git rev-parse --verify {copy}"),
            &side,
        )
        .await;
    }
    a.stop().await;
    b.stop().await;
}

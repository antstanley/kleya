//! Work of hosts whose grants are for everything. All of them have the same branches, bookmarks,
//! artifacts and files in `shared/`.

use super::*;
use space_core::{limits::SHARED_POLL_SECONDS, model::ControlFrame, ports::PutCondition};

const MAIN: &str = "git -C repo/.git rev-parse refs/heads/main";
const HEAD: &str = "git -C ws/agent-1 rev-parse HEAD";
const HEADS: &str = "repo/.jj/repo/op_heads/heads";
const OPERATIONS: &str = "repo/.jj/repo/op_store/operations";

impl Host {
    /// Workspaces that this host holds.
    async fn leased(&self) -> Vec<WorkspaceName> {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status {
                leased_workspaces, ..
            } => leased_workspaces,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// Apply what others publish, on a host that may not.
    pub(super) async fn exchange_limited(&self) {
        let daemon = self.daemon.daemon();
        Box::pin(daemon.publish_shared()).await.unwrap();
        assert_eq!(self.shared().await.last_error, None);
    }

    /// Publish and apply, and expect that nothing is left to do.
    pub(super) async fn exchange(&self) {
        let daemon = self.daemon.daemon();
        Box::pin(daemon.publish_shared()).await.unwrap();
        // The operations of `jj` wait for the files that they are about.
        for workspace in self.leased().await {
            self.flush(workspace.as_str()).await;
        }
        Box::pin(daemon.publish_shared()).await.unwrap();
        let shared = self.shared().await;
        assert_eq!(shared.scope, SharedPublicationScope::Shared);
        assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
        assert_eq!(shared.last_error, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_artifacts_and_files_are_the_same_on_all_hosts() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB0);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git tag v1 main
          echo built > artifacts/new; mv artifacts/new artifacts/report.txt
          mkdir shared/notes; echo note > shared/notes/a.txt; chmod 750 shared/notes")
        .await;
    a.flush("agent-1").await;
    a.exchange().await;
    b.exchange().await;
    let main = a.sh(MAIN).await;
    b.prints(MAIN, &main).await;
    b.prints("git -C repo/.git rev-parse v1", &main).await;
    b.prints("git -C repo/.git show main:one.txt", "one").await;
    b.prints("cat artifacts/report.txt shared/notes/a.txt", "built\nnote")
        .await;
    b.prints(
        "stat -c %a shared/notes 2>/dev/null || stat -f %Lp shared/notes",
        "750",
    )
    .await;
    b.prints(
        "git -C repo/.git for-each-ref --format='%(refname)'",
        "refs/heads/main\nrefs/tags/v1",
    )
    .await;

    // The other direction, on another workspace.
    b.attach("agent-2", false).await;
    b.sh(
        "git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main
          cd ws/agent-2; echo two > two.txt; git add .; git commit -qm two
          echo more >> ../../shared/notes/a.txt; rm ../../artifacts/report.txt",
    )
    .await;
    let topic = b.sh("git -C ws/agent-2 rev-parse HEAD").await;
    b.exchange().await;
    a.exchange().await;
    a.prints("git -C repo/.git rev-parse topic", &topic).await;
    a.prints("cat shared/notes/a.txt; ls artifacts", "note\nmore")
        .await;
    a.prints(HEAD, &main).await;
    let checked = a.sh("git -C repo/.git fsck --strict --no-dangling").await;
    assert!(!checked.contains("missing"), "{checked}");
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_two_hosts_change_at_once_is_kept_on_both() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB1);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo base | tee shared/plan.txt > artifacts/new
          mv artifacts/new artifacts/plan.txt")
        .await;
    a.exchange().await;
    b.exchange().await;
    b.attach("agent-2", false).await;
    b.sh("git -C repo/.git worktree add -q \"$PWD/ws/agent-2\" main")
        .await;
    for (host, workspace) in [(&a, "agent-1"), (&b, "agent-2")] {
        host.sh(&format!(
            "cd ws/{workspace}; echo {workspace} > new.txt; git add .; git commit -qm {workspace}
             cd ../..; echo {workspace} | tee shared/plan.txt > artifacts/new
             mv -f artifacts/new artifacts/plan.txt"
        ))
        .await;
    }
    let of_a = a.sh(MAIN).await;
    let of_b = b.sh(MAIN).await;
    a.exchange().await;
    b.exchange().await;
    a.exchange().await;
    let refs = "git -C repo/.git for-each-ref --format='%(objectname)' | sort -u";
    let mut both = [of_a.as_str(), of_b.as_str()];
    both.sort_unstable();
    for host in [&a, &b] {
        host.prints(refs, &both.join("\n")).await;
        for area in ["shared", "artifacts"] {
            host.prints(&format!("cat {area}/plan* | sort"), "agent-1\nagent-2")
                .await;
        }
        // The first one that is published keeps the name.
        host.prints("cat shared/plan.txt artifacts/plan.txt", "agent-1\nagent-1")
            .await;
    }
    assert_eq!(b.shared().await.conflict_paths.len(), 2);
    a.stop().await;
    b.stop().await;
}

/// Add the workspace `agent-2` to a [`JJ_REPOSITORY`]. `jj` makes the directory of a workspace
/// itself, and Kleya has it already.
pub(super) const SECOND_JJ_WORKSPACE: &str = "
    cd ws/agent-1; jj workspace add --quiet --name agent-2 -r topic ../agent-2/new
    cd ../agent-2; mv new/.jj new/one.txt .; rmdir new
    printf ../../../repo/.jj/repo > .jj/repo";

/// Commits of a repository of `jj` that are in no other, by their descriptions and bookmarks.
const JJ_LOG: &str = "jj log --no-graph --ignore-working-copy -r 'all() ~ root()' \
                      -T 'description.first_line() ++ \"|\" ++ bookmarks ++ \"\n\"' | sort";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_operations_of_jj_are_merged_on_all_hosts() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB2);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh(SECOND_JJ_WORKSPACE).await;
    a.release("agent-2").await;
    a.exchange().await;
    b.attach("agent-2", false).await;
    b.exchange().await;
    let log_of = |workspace: &str| format!("cd ws/{workspace}; {JJ_LOG}");
    let known = a.sh(&log_of("agent-1")).await;
    b.prints(&log_of("agent-2"), &known).await;

    for (host, workspace) in [(&a, "agent-1"), (&b, "agent-2")] {
        host.sh(&format!(
            "cd ws/{workspace}; echo x > {workspace}.txt; jj describe --quiet -m {workspace}
             jj bookmark create --quiet of-{workspace} -r @; jj new --quiet"
        ))
        .await;
    }
    for host in [&a, &b, &a] {
        host.exchange().await;
    }
    let merged = a.sh(&log_of("agent-1")).await;
    for expected in ["agent-1|of-agent-1", "agent-2|of-agent-2", "one|topic"] {
        assert!(merged.lines().any(|line| line == expected), "{merged}");
    }
    b.prints(&log_of("agent-2"), &merged).await;
    a.exchange().await;
    b.exchange().await;
    b.prints(&log_of("agent-2"), &merged).await;
    a.stop().await;
    b.stop().await;
}

const _: () = assert!(KNOWN_BEFORE_LIMIT.as_secs() < SHARED_POLL_SECONDS);

/// `prints` waits for less time than there is between two polls of the bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_look_at_once_when_shared_data_or_a_jj_operation_is_announced() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB9);
    let a = lab.publisher().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; jj git export --quiet").await;
    a.exchange().await;
    let b = lab.host_with(&[], true).await;
    let heads = format!("ls {HEADS} | grep -v lock");
    b.prints(&heads, &a.sh(&heads).await).await;
    connect(&a, &b).await;

    a.sh("mkdir shared/notes; echo note > shared/notes/a.txt")
        .await;
    a.sh("git -C repo/.git branch announced topic").await;
    let daemon = a.daemon.daemon();
    Box::pin(daemon.publish_shared()).await.unwrap();
    let topic = a.sh("git -C repo/.git rev-parse topic").await;
    b.prints("git -C repo/.git rev-parse announced", &topic)
        .await;
    b.prints("cat shared/notes/a.txt", "note").await;

    a.sh("cd ws/agent-1; jj describe --quiet -m second").await;
    a.exchange().await;
    let head = a.sh(&heads).await;
    b.prints(&heads, &head).await;
    let told = b.daemon.daemon().content().control_log();
    let is_told = told.iter().any(|(_, frame)| match frame {
        ControlFrame::AnnounceOpHeads { added, removed } => {
            added.iter().any(|id| id.as_str() == head) && removed.len() == 1
        }
        _ => false,
    });
    assert!(is_told, "{told:?}");

    // The store decides about this one, so it is published before the program goes on.
    a.sh("mkdir shared/notes/taken").await;
    b.prints("ls -d shared/notes/taken", "shared/notes/taken")
        .await;
    a.stop().await;
    b.stop().await;
}

/// Whoever looks because of an announcement and changes nothing announces nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_that_have_the_same_announce_nothing_more() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xBA);
    let (a, b) = (
        lab.host_with(&[], true).await,
        lab.host_with(&[], true).await,
    );
    connect(&a, &b).await;
    a.attach("agent-1", false).await;
    b.attach("agent-2", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; jj git export --quiet; echo a > ../../shared/a")
        .await;
    b.sh("echo b > shared/b").await;
    a.prints("cat shared/b", "b").await;
    b.prints("cat shared/a; git -C repo/.git rev-parse topic", &{
        a.sh("cat shared/a; git -C repo/.git rev-parse topic").await
    })
    .await;
    let told = || [&a, &b].map(|host| host.daemon.daemon().content().control_log().len());
    let (mut before, mut since, began) = (told(), Instant::now(), Instant::now());
    assert!(before.iter().all(|count| *count > 0), "{before:?}");
    // Longer than a flush, a publication and the pauses between them take.
    while since.elapsed() < KNOWN_BEFORE_LIMIT {
        assert!(began.elapsed() < 4 * KNOWN_BEFORE_LIMIT, "{:?}", told());
        tokio::time::sleep(Duration::from_millis(100)).await;
        if told() != before {
            (before, since) = (told(), Instant::now());
        }
    }
    a.stop().await;
    b.stop().await;
}

/// The heads wait for the files of the workspaces, but not until nobody changes any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_of_a_busy_workspace_are_published() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB8);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.exchange().await;
    a.sh("cd ws/agent-1; jj describe --quiet -m second").await;
    let head = a.sh(&format!("ls {HEADS} | grep -v lock")).await;
    for step in 0..2 {
        Box::pin(a.daemon.daemon().publish_shared()).await.unwrap();
        a.sh(&format!("echo {step} > ws/agent-1/x.txt")).await;
        a.flush("agent-1").await;
        a.sh(&format!("echo {step} > ws/agent-1/y.txt")).await;
    }
    b.exchange().await;
    b.prints(&format!("ls {HEADS} | grep -v lock"), &head).await;
    a.stop().await;
    b.stop().await;
}

const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)'";

/// A host with a grant for everything repeats what it does not make its own, so the work reaches
/// the next one that may only contribute.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publishing_holder_hands_a_contribution_on() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB3);
    let (a, b, c) = (lab.host().await, lab.publisher().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh(
        "echo built > artifacts/new; mv artifacts/new artifacts/report.txt
          echo two > ws/agent-1/two.txt",
    )
    .await;
    let first = a.sh(HEAD).await;
    a.release("agent-1").await;

    b.attach("agent-1", false).await;
    b.exchange().await;
    b.prints(HEAD, &first).await;
    b.prints("git -C ws/agent-1 status --porcelain", "?? two.txt")
        .await;
    let shown = "refs/remotes/space/agent-1/head\nrefs/remotes/space/agent-1/main";
    b.prints(REFS, shown).await;
    b.prints(
        "ls artifacts; cat artifacts/.ws/agent-1/report.txt",
        "built",
    )
    .await;
    b.sh("echo three > ws/agent-1/three.txt").await;
    b.release("agent-1").await;
    let other = lab.publisher().await;
    other.exchange().await;
    other.prints(&format!("{REFS}; ls artifacts"), "").await;

    c.attach("agent-1", false).await;
    c.prints("git -C repo/.git rev-parse main", &first).await;
    c.prints(
        "cat artifacts/report.txt ws/agent-1/three.txt",
        "built\nthree",
    )
    .await;
    for host in [a, b, c, other] {
        host.stop().await;
    }
}

/// Once a shared branch has the commits, nobody repeats them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_contribution_ends_when_a_shared_branch_has_it() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB4);
    let (a, b, c) = (lab.host().await, lab.publisher().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    let first = a.sh(HEAD).await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.sh("git -C repo/.git branch main space/agent-1/main")
        .await;
    b.exchange().await;
    b.sh("echo x > ws/agent-1/x.txt").await;
    b.exchange().await;
    b.release("agent-1").await;

    c.exchange_limited().await;
    c.prints("git -C repo/.git rev-parse main", &first).await;
    c.attach("agent-1", false).await;
    c.prints("cat ws/agent-1/x.txt", "x").await;
    // The shared branch is no work of this host.
    c.sh("cd ws/agent-1; git switch -qc topic; git add .; git commit -qm x")
        .await;
    c.publish("agent-1").await;
    let other = lab.publisher().await;
    other.exchange().await;
    other.follow().await;
    let refs = "refs/heads/main\nrefs/remotes/space/agent-1/head\nrefs/remotes/space/agent-1/topic";
    other.prints(REFS, refs).await;
    for host in [a, b, c, other] {
        host.stop().await;
    }
}

/// A host that may no longer publish contributes what it could not publish before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_become_a_contribution_when_the_grant_names_workspaces() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB5);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("echo base > shared/plan.txt").await;
    a.exchange().await;
    let first = a.sh(HEAD).await;
    a.sh(
        "cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two
          echo more > ../../artifacts/new; mv ../../artifacts/new ../../artifacts/new.txt;
          echo mine > ../../shared/plan.txt",
    )
    .await;
    let second = a.sh(HEAD).await;
    a.sh("cp repo/.git/config ../config; echo '[broken' >> repo/.git/config")
        .await;
    a.grant(&lab, &["agent-1"]).await;
    a.sh("cp ../config repo/.git/config").await;
    a.flush("agent-1").await;
    a.exchange_limited().await;
    let shared = a.shared().await;
    assert_eq!(shared.scope, SharedPublicationScope::Contribution);
    assert_eq!(shared.unpublished, ["shared/plan.txt"], "{shared:?}");
    b.exchange().await;
    b.follow().await;
    b.prints("git -C repo/.git rev-parse main", &first).await;
    b.prints("git -C repo/.git rev-parse space/agent-1/main", &second)
        .await;
    b.prints(
        "cat shared/plan.txt artifacts/.ws/agent-1/new.txt",
        "base\nmore",
    )
    .await;
    let (is_written, _) = a.try_sh("echo x > shared/other").await;
    assert!(
        !is_written,
        "only a grant for everything lets a host write there"
    );

    // With such a grant it is published after all.
    a.grant(&lab, &[]).await;
    a.exchange().await;
    b.exchange().await;
    b.prints("git -C repo/.git rev-parse main", &second).await;
    b.prints("cat shared/plan.txt artifacts/new.txt", "mine\nmore")
        .await;
    a.stop().await;
    b.stop().await;
}

/// Make a commit on top of `branch` without checking it out, and move the branch there.
fn move_branch(branch: &str, message: &str) -> String {
    format!(
        "cd repo/.git; new=$(git commit-tree -p {branch} -m {message} '{branch}^{{tree}}')
         git update-ref refs/heads/{branch} $new; echo $new"
    )
}

/// The value of a branch in use is shown beside it. Not taking it is no wish to undo it. A
/// workspace with the name of the branch is shown somewhere else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_in_use_stays_and_does_not_undo_the_shared_one() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB6);
    let (a, b, c) = (
        lab.publisher().await,
        lab.publisher().await,
        lab.host().await,
    );
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.exchange().await;
    b.exchange().await;
    let first = a.sh(MAIN).await;
    let second = b.sh(&move_branch("main", "second")).await;
    b.exchange().await;
    c.grant(&lab, &["main"]).await;
    c.attach("main", false).await;
    c.exchange_limited().await;
    c.sh("git -C repo/.git worktree add -q -b topic \"$PWD/ws/main\" main")
        .await;
    c.publish("main").await;
    let aside = "git -C repo/.git rev-parse refs/remotes/space-shared/main";
    for _ in 0..3 {
        a.exchange().await;
        b.exchange().await;
        a.prints(&format!("{MAIN}; {aside}"), &format!("{first}\n{second}"))
            .await;
        b.prints(MAIN, &second).await;
    }
    a.follow().await;
    a.prints("git -C repo/.git rev-parse space/main/topic", &second)
        .await;
    a.sh("cd ws/agent-1; git merge -q --ff-only space-shared/main")
        .await;
    a.exchange().await;
    a.prints(MAIN, &second).await;
    // Edits made on the old value are merged like those on any other branch.
    let third = b.sh(&move_branch("main", "third")).await;
    b.exchange().await;
    a.sh("cd ws/agent-1; echo mine > mine.txt; git add .; git commit -qm mine")
        .await;
    a.exchange().await;
    b.exchange().await;
    b.prints(MAIN, &third).await;
    let copies = "git -C repo/.git for-each-ref --format='%(subject)' refs/heads/space-diverged";
    b.prints(copies, "mine").await;
    for host in [a, b, c] {
        host.stop().await;
    }
}

/// The stored value of a branch is applied as soon as nothing here uses it any more, although
/// nobody publishes anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_that_is_free_again_gets_the_shared_value() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB9);
    let (a, b, c) = (
        lab.publisher().await,
        lab.publisher().await,
        lab.host().await,
    );
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.exchange().await;
    c.attach("agent-2", false).await;
    c.exchange_limited().await;
    let first = c.sh(MAIN).await;
    c.sh("git -C repo/.git worktree add -q \"$PWD/ws/agent-2\" main")
        .await;
    b.exchange().await;
    let second = b.sh(&move_branch("main", "second")).await;
    b.exchange().await;
    for host in [&a, &c] {
        for _ in 0..2 {
            Box::pin(host.daemon.daemon().publish_shared())
                .await
                .unwrap();
        }
        host.prints(MAIN, &first).await;
    }
    c.sh("cd ws/agent-2; git switch -q --detach").await;
    c.flush("agent-2").await;
    a.release("agent-1").await;
    for host in [&a, &c] {
        Box::pin(host.daemon.daemon().publish_shared())
            .await
            .unwrap();
        host.prints(MAIN, &second).await;
    }
    for host in [a, b, c] {
        host.stop().await;
    }
}

/// Whatever a host does whose grant names workspaces, and whoever goes on with its workspace, no
/// shared ref moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limited_host_moves_no_shared_ref() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB7);
    let (a, limited) = (lab.publisher().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git branch other main; git -C repo/.git tag v1 main")
        .await;
    a.exchange().await;
    let shared = "git -C repo/.git for-each-ref refs/heads refs/tags";
    let before = a.sh(shared).await;
    limited.attach("agent-2", false).await;
    limited.exchange_limited().await;
    limited
        .sh("git -C repo/.git worktree add -q \"$PWD/ws/agent-2\" main")
        .await;
    for step in [
        "cd ws/agent-2; echo x > x.txt; git add .; git commit -qm x",
        "git -C repo/.git branch -D other",
        "git -C repo/.git tag -f v1 main; git -C repo/.git tag v2 main",
        "cd ws/agent-2; git commit -q --amend -m rewritten; git branch new",
        "git -C repo/.git pack-refs --all; git -C repo/.git update-ref -d refs/tags/v1",
    ] {
        limited.sh(step).await;
        limited.publish("agent-2").await;
        limited.exchange_limited().await;
        a.exchange().await;
        a.prints(shared, &before).await;
    }
    limited.release("agent-2").await;
    let next = lab.publisher().await;
    next.exchange().await;
    next.attach("agent-2", false).await;
    next.sh("echo y > ws/agent-2/y.txt").await;
    next.exchange().await;
    next.release("agent-2").await;
    a.exchange().await;
    for host in [&a, &next] {
        host.prints(shared, &before).await;
    }
    for host in [a, limited, next] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_record_of_an_operation_does_not_end_the_operation() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB4);
    let host = lab.publisher().await;
    let (heads, operations) = (HEADS, OPERATIONS);
    host.sh(&format!("mkdir -p {operations}")).await;
    let ids = ["a", "b"].map(|digit| digit.repeat(128));
    for id in &ids {
        host.sh(&format!(
            "echo {id} > {operations}/{id}; touch {heads}/{id}"
        ))
        .await;
    }
    host.exchange().await;
    let stored = lab.store.list("refs/op_heads/").await.unwrap();
    assert_eq!(stored.len(), ids.len());

    // Whichever of them it is, the operation is still here, and nobody has replaced it.
    for record in &stored {
        let damaged = b"damaged".to_vec();
        lab.store
            .put(&record.key, damaged.clone(), PutCondition::Unconditional)
            .await
            .unwrap();
        host.exchange().await;
        host.prints(&format!("ls {heads}"), &ids.join("\n")).await;
        let now = lab.store.get(&record.key).await.unwrap().unwrap();
        assert_ne!(now.bytes, damaged, "it is stored again");
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_shared_directories_cannot_be_taken_away() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB5);
    let host = lab.publisher().await;
    for dir in ["artifacts", "shared"] {
        for script in [format!("rmdir {dir}"), format!("mv {dir} repo/other")] {
            let (is_done, said) = host.try_sh(&script).await;
            assert!(!is_done, "{script}: {said}");
        }
    }
    host.stop().await;
}

impl Host {
    /// Give the repository an operation of `jj` that nobody can read, as its only head.
    async fn operation(&self, digit: &str) -> String {
        let id = digit.repeat(128);
        let (heads, operations) = (HEADS, OPERATIONS);
        self.sh(&format!(
            "mkdir -p {operations}; rm -f {heads}/*; echo {id} > {operations}/{id}; \
             touch {heads}/{id}"
        ))
        .await;
        id
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_that_is_not_shared_any_more_ends_no_operation_of_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB6);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.sh("git -C repo/.git config core.kleya 1").await;
    let first = a.operation("a").await;
    a.exchange().await;
    b.exchange().await;
    b.prints(&format!("ls {HEADS}"), &first).await;

    // Operations that were deleted come back, instead of ending those of the others.
    b.sh(&format!("rm -r {HEADS}/* {OPERATIONS}/*")).await;
    let daemon = b.daemon.daemon();
    Box::pin(daemon.publish_shared()).await.unwrap();
    b.exchange().await;
    b.prints(
        &format!("ls {HEADS}; cat {OPERATIONS}/{first}"),
        &format!("{first}\n{first}"),
    )
    .await;

    a.sh("touch repo/.git/shallow").await;
    let second = "b".repeat(128);
    b.sh(&format!(
        "echo {second} > {OPERATIONS}/{second}; touch {HEADS}/{second}"
    ))
    .await;
    b.exchange().await;
    let stored = lab.store.list("refs/op_heads/").await.unwrap().len();
    assert_eq!(stored, 2);
    a.exchange().await;
    let stored = lab.store.list("refs/op_heads/").await.unwrap().len();
    assert_eq!(stored, 2, "nobody has replaced the first one");
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_repository_deletes_no_branch_of_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xB7);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.sh("git -C repo/.git branch other main").await;
    let commit = a.sh(MAIN).await;
    a.exchange().await;
    b.exchange().await;
    b.prints(MAIN, &commit).await;

    // What `kleya-spaced` writes itself stays.
    a.sh("rm -rf repo/.git 2> /dev/null || test ! -e repo/.git/HEAD")
        .await;
    let daemon = a.daemon.daemon();
    Box::pin(daemon.publish_shared()).await.unwrap();
    let shared = a.shared().await;
    assert_eq!(shared.unpublished, ["repository: it has no `HEAD`"]);
    b.exchange().await;
    b.prints(MAIN, &commit).await;

    // A new repository gets everything that the others have.
    a.sh("git init -q --bare repo/.git").await;
    a.exchange().await;
    a.prints(MAIN, &commit).await;
    a.prints("git -C repo/.git log --format=%H other", &commit)
        .await;
    b.exchange().await;
    b.prints(MAIN, &commit).await;
    b.prints("git -C repo/.git rev-parse other", &commit).await;
    a.stop().await;
    b.stop().await;
}

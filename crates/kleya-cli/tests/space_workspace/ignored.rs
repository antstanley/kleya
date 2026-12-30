//! What `jj` leaves out of commits in a workspace, with real Git and `jj`: files in which macOS
//! keeps attributes, and whatever else `repo/.git/info/exclude` names.

use crate::{
    begin::live,
    host::{ended, Host},
    nfs_client::kernel::can_mount,
};
use space_core::model::VcsMode;

/// Files that no commit may have. On a Mac the client makes some of the first kind itself. It
/// deletes one that is not in its format when it creates the file beside it, so these come last.
const LEFT_OUT: &str = "mkdir -p sub; echo mine > sub/mine; echo mine > mine
    for file in ._x sub/._mine; do printf '\\0\\5\\26\\7\\0\\2\\0\\0' > $file; done
    ln -s /elsewhere .venv";
const FILES: &str = "ls-tree -r --name-only";
const LINK: &str = "repo/.git/worktrees/agent-1/info/exclude";

impl Host {
    /// Files of `revision`.
    async fn files_of(&self, revision: &str) -> String {
        self.prints(&format!("git -C repo {FILES} {revision}"))
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_commit_has_only_files_of_the_user_without_a_pause_before_it() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(&format!(
        "echo '*.log' >> repo/.git/info/exclude
         cd repo; git worktree add -q --orphan -b main ../ws/agent-1; cd ../ws/agent-1
         {LEFT_OUT}; touch a.log
         jj git init --colocate; jj commit -m one; jj bookmark create main -r @-"
    ))
    .await;
    assert_eq!(host.files_of("main").await, "mine\nsub/mine");

    // The patterns may change later, and one of the user in `.gitignore` still wins.
    host.prints(
        "echo '*.tmp' >> repo/.git/info/exclude
         cd ws/agent-1; touch a.tmp keep.log; echo '!keep.log' > .gitignore
         jj commit -m two; jj bookmark set main -r @-",
    )
    .await;
    let files = ".gitignore\nkeep.log\nmine\nsub/mine";
    assert_eq!(host.files_of("main").await, files);
    let both = "cd ws/agent-1; git status --porcelain; jj diff --summary";
    assert_eq!(host.prints(both).await, "");

    // With `--from`, and with a second workspace of the same repository.
    let from = ["space", "ws", "attach", "demo", "agent-2", "--from", "main"];
    let out = ended(host.kleya(&from)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    host.prints(
        "cd ws/agent-2; touch b.log b.tmp ._b; echo b > b
         jj commit -m three; jj bookmark create next -r @-",
    )
    .await;
    assert_eq!(
        host.files_of("next").await,
        ".gitignore\nb\nkeep.log\nmine\nsub/mine"
    );
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_works_with_the_directory_of_a_worktree_as_before() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(
        "cd repo; git worktree add -q --orphan -b main ../ws/agent-1; cd ../ws/agent-1
         echo a > a; git add a; git commit -qm one",
    )
    .await;
    let target = format!("readlink {LINK}");
    assert_eq!(host.prints(&target).await, "../../../info/exclude");
    let checks = "cd repo; git worktree repair; git worktree prune -v; git worktree list | wc -l
                  git fsck --strict 2>&1 | grep -v notice || true";
    assert_eq!(host.prints(checks).await.trim(), "2");
    // Git has another file in the same directory.
    let sparse = "cd ws/agent-1; mkdir b; echo b > b/b; git add .; git commit -qm two
                  git sparse-checkout set --no-cone /a; ls; git sparse-checkout disable; ls";
    assert_eq!(host.prints(sparse).await, "a\na\nb");
    assert_eq!(host.prints(&target).await, "../../../info/exclude");

    // Git cannot move the directory of a workspace, but the one that it has for it goes.
    let attach = ["space", "ws", "attach", "demo", "agent-2"];
    let out = ended(host.kleya(&attach)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    host.prints("cd repo; git worktree add -q --detach ../ws/agent-2 main")
        .await;
    host.prints("rm -rf ws/agent-2/.git ws/agent-2/a ws/agent-2/b; git -C repo worktree prune")
        .await;
    assert_eq!(host.prints("ls repo/.git/worktrees").await, "agent-1");
    let out = host
        .types("cd repo; git worktree remove --force ../ws/agent-1")
        .await;
    assert!(!out.stderr.contains("info"), "{out:#?}");
    assert_eq!(host.prints("ls repo/.git/worktrees").await, "", "{out:#?}");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_of_the_user_at_the_place_of_the_link_counts() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(&format!(
        "git -C repo worktree add -q --orphan -b main ../ws/agent-1
         rm {LINK}; echo '*.own' > {LINK}
         cd ws/agent-1; touch a.own ._a b
         jj git init --colocate; jj commit -m one; jj bookmark create main -r @-"
    ))
    .await;
    let files = host.files_of("main").await;
    assert!(files.contains("._a") && files.ends_with('b'), "{files}");
    assert!(!files.contains("own"), "{files}");
    assert_eq!(host.prints(&format!("cat {LINK}")).await, "*.own");
    assert!(!host
        .prints("cat repo/.git/info/exclude")
        .await
        .contains("own"));
    host.end().await;
}

/// The commands of the troubleshooting guide for commits of an earlier version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_that_are_in_commits_already_can_be_taken_out() {
    if !can_mount() {
        return;
    }
    let guide = include_str!("../../../../docs/troubleshooting.md");
    let (_, section) = guide
        .split_once("\n### Files `._<name>` are in a commit\n")
        .unwrap();
    let block = section.split("```bash\n").nth(1).unwrap();
    let block = block.split("```").next().unwrap();
    let block = block.replace("~/space/work/ws/agent-1", "ws/agent-1");

    for shell in ["bash", "zsh"] {
        if shell == "zsh" && !std::path::Path::new("/bin/zsh").exists() {
            continue;
        }
        let host = live(VcsMode::Both).await;
        host.prints(&format!(
            "git -C repo worktree add -q --orphan -b main ../ws/agent-1
             mv {LINK} {LINK}-kept; cd ws/agent-1; {LEFT_OUT}; rm .venv
             jj git init --colocate; jj commit -m one; jj bookmark create main -r @-
             echo two > two; jj commit -m two; jj bookmark set main -r @-
             echo three > three; jj describe -m three
             cd ../..; mv {LINK}-kept {LINK}"
        ))
        .await;
        let before = host.files_of("main").await;
        assert!(before.contains("._x") && before.contains("sub/._mine"));
        let typed = format!("{shell} -e <<'TYPED'\n{block}\nTYPED");
        host.prints(&typed).await;
        assert_eq!(host.files_of("main").await, before);
        host.prints("cd ws/agent-1; jj bookmark set main -r @-")
            .await;
        assert_eq!(
            host.files_of("main").await,
            "mine\nsub/mine\ntwo",
            "{shell}"
        );
        // Nor does the commit have what the user is working on.
        let current = "cd ws/agent-1; jj log --no-graph -r @ -T description; jj diff --name-only";
        assert_eq!(host.prints(current).await, "three\nthree", "{shell}");
        // The files themselves are still there.
        host.prints("ls ws/agent-1/._x ws/agent-1/sub/._mine").await;
        host.end().await;
    }
}

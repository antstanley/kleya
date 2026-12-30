//! How work begins in a Space: the lines of the guide, the hint for an empty workspace, and
//! `ws attach --from` with real Git and `jj`.

use crate::{
    host::{ended, Host, Out},
    nfs_client::kernel::can_mount,
};
use space_core::model::VcsMode;
use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, time::Duration};

const GUIDE: &str = include_str!("../../../../docs/spaces.md");
const PROBLEMS: &str = include_str!("../../../../docs/troubleshooting.md");
const FROM: [&str; 6] = ["space", "ws", "attach", "demo", "agent-2", "--from"];
/// A commit on `main` in the repository, and none of a workspace.
const COMMIT: &str = "cd repo
    commit=$(git commit-tree -m first \"$(git hash-object -w -t tree --stdin < /dev/null)\")
    git update-ref refs/heads/main $commit";

pub(super) async fn live(vcs: VcsMode) -> Host {
    Host::start_with(None, vcs, true).await
}

impl Host {
    /// Run a script in the root of the mount as a user types it.
    pub(super) async fn types(&self, script: &str) -> Out {
        let dir = self.home.path().join("typed");
        fs::create_dir_all(&dir).unwrap();
        // The user calls the program by its name.
        let _ = std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_kleya"), dir.join("kleya"));
        let mut shell = self.kleya(&[]);
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let env: Vec<_> = shell.as_std().get_envs().collect();
        let env: Vec<_> = env
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
            .collect();
        shell = tokio::process::Command::new("/bin/bash");
        shell
            .env_clear()
            .envs(env)
            .env("PATH", path)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .args(["-ec", &format!("cd \"$1\"\n{script}"), "bash"])
            .arg(&self.mountpoint)
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        ended(shell).await
    }

    pub(super) async fn prints(&self, script: &str) -> String {
        let out = self.types(script).await;
        assert_eq!(out.code, Some(0), "{script}: {out:#?}");
        out.stdout.trim().to_owned()
    }

    async fn from(&self, revision: &str) -> Out {
        ended(self.kleya(&[&FROM[..], &[revision]].concat())).await
    }

    /// Whether nothing is left of a checkout in `agent-2`.
    async fn is_clean(&self) -> bool {
        let left = "ls -A ws/agent-2; ls repo/.git/worktrees 2> /dev/null | grep agent-2 || true
             git -C repo for-each-ref refs/heads/agent-2";
        self.prints(left).await.is_empty()
    }

    /// A directory for the `PATH`, in which `program` is `script`.
    fn program(&self, program: &str, script: &str) -> String {
        let dir = self.home.path().join(format!("fake-{program}"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(program);
        fs::write(&file, format!("#!/bin/bash\n{script}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        format!("{}:{}", dir.display(), std::env::var("PATH").unwrap())
    }
}

/// The blocks of commands in a section of a page.
fn typed(page: &str, section: &str) -> Vec<String> {
    let (_, text) = page.split_once(&format!("\n{section}\n")).unwrap();
    let text = text.split("\n### ").next().unwrap();
    let blocks = text.split("```bash\n").skip(1);
    let blocks = blocks.map(|block| block.split("```").next().unwrap().to_owned());
    blocks.collect()
}

/// The lines of the guide in the Space of `host`.
fn here(host: &Host, block: &str) -> String {
    let mount = host.mountpoint.display().to_string();
    let block = block.replace("~/space/work", &mount);
    block.replace(" work ", " demo ")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_guide_can_be_typed_line_by_line() {
    if !can_mount() {
        return;
    }
    let blocks = typed(GUIDE, "### Begin with `jj`");
    let [new, second, existing] = &blocks[..] else {
        panic!("expected three blocks: {blocks:#?}");
    };
    let host = live(VcsMode::Both).await;
    let out = host.types(&here(&host, new)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    assert!(out.stdout.contains("main"), "{out:#?}");
    let out = host.types(&here(&host, second)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    // Both are commits of the Space, and the second one is built on the first.
    let log = "git -C repo log --format=%s notes; git -C repo log --format=%s main";
    assert_eq!(
        host.prints(log).await,
        "docs: add notes\ndocs: begin\ndocs: begin"
    );
    // On a Mac, `._README.md` and others are beside the files of the user.
    let files = "git -C repo ls-tree -r --name-only main; git -C repo ls-tree -r --name-only notes";
    assert_eq!(host.prints(files).await, "README.md\nREADME.md\nnotes.md");
    let ours = ended(host.kleya(&["space", "status", "demo"])).await;
    assert!(!ours.stderr.contains("repository of its own"), "{ours:#?}");
    host.end().await;

    let host = live(VcsMode::Jj).await;
    let origin = host.home.path().join("origin.git");
    let make = format!(
        "git init -q --bare -b main {0}; cd {0}\n{1}",
        origin.display(),
        COMMIT.replace("cd repo", "")
    );
    host.prints(&make).await;
    let url = "https://github.com/example/project.git";
    assert!(existing.contains(url));
    let existing = existing.replace(url, &origin.display().to_string());
    let out = host.types(&here(&host, &existing)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    assert!(out.stdout.contains("first"), "{out:#?}");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_guide_can_be_typed_with_git_alone() {
    if !can_mount() {
        return;
    }
    let blocks = typed(GUIDE, "### Begin with `jj`");
    let instead = "git add .\ngit commit -m \"docs: begin\"";
    for part in instead.lines() {
        assert!(GUIDE.contains(&format!("`{part}`")), "{part}");
    }
    let without_jj = |block: &str| {
        let lines = block.lines().filter(|line| !line.starts_with("jj "));
        format!("{}\n{instead}", lines.collect::<Vec<_>>().join("\n"))
    };
    let host = live(VcsMode::Git).await;
    for block in &blocks[..2] {
        host.prints(&here(&host, &without_jj(block))).await;
    }
    let log = "git -C repo log --format=%s agent-2; git -C repo log --format=%s main";
    let said = "docs: begin\ndocs: begin\ndocs: begin";
    assert_eq!(host.prints(log).await, said);
    host.end().await;

    // Without `jj`, a Space that was made for it names the command to use, and that works.
    let host = live(VcsMode::Both).await;
    host.prints(COMMIT).await;
    let mut command = host.kleya(&[&FROM[..], &["main"]].concat());
    let git = host.prints("command -v git").await;
    let path = host.program("git", &format!("exec {git} \"$@\""));
    command.env("PATH", path.split(':').next().unwrap());
    let out = ended(command).await;
    assert_eq!(out.code, Some(74), "{out:#?}");
    assert!(out.stderr.contains("jj is not installed"), "{out:#?}");
    let (_, run) = out.stderr.split_once("With Git alone, run: ").unwrap();
    host.prints(run).await;
    let head = "git -C ws/agent-2 log --format=%s";
    assert_eq!(host.prints(head).await, "first");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_workspace_gets_the_command_that_fills_it() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    let attach = ["space", "ws", "attach", "demo", "agent-2"];
    let run = |stderr: &str| stderr.split_once("run: ").unwrap().1.trim().to_owned();
    // The first pass over the shared data has to end before anybody knows that there is nothing.
    let begins = "and so is the repository of the Space";
    let mut out = ended(host.kleya(&attach)).await;
    for _ in 0..100 {
        if out.stderr.contains(begins) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        out = ended(host.kleya(&attach)).await;
    }
    assert!(out.stderr.contains(begins), "{out:#?}");
    assert_eq!(out.stdout, "attached workspace 'agent-2' in space 'demo'\n");
    host.prints(&run(&out.stderr)).await;
    host.prints("cd ws/agent-2; echo x > x; jj commit -m x; jj bookmark create main -r @-")
        .await;
    let out = ended(host.kleya(&attach)).await;
    assert_eq!((out.code, out.stderr.as_str()), (Some(0), ""));

    // The command for a workspace that is empty in a Space with a branch, and the one by hand.
    let attach = ["space", "ws", "attach", "demo", "agent-1"];
    let out = ended(host.kleya(&attach)).await;
    let line = run(&out.stderr);
    let (command, by_hand) = line.split_once(" (by hand: ").unwrap();
    let made = "cat ws/agent-1/x; git -C ws/agent-1 rev-parse HEAD; cd ws/agent-1; jj st";
    host.prints(by_hand.strip_suffix(')').unwrap()).await;
    let first = host.prints(made).await;
    host.prints("rm -rf ws/agent-1/.git ws/agent-1/.jj ws/agent-1/* repo/.git/worktrees/agent-1")
        .await;
    host.prints(command).await;
    let second = host.prints(made).await;
    assert_eq!(first.lines().take(2).last(), second.lines().take(2).last());
    let kept = "cd ws/agent-1; jj config list --repo git.abandon-unreachable-commits";
    assert_eq!(
        host.prints(kept).await,
        "git.abandon-unreachable-commits = false"
    );
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_for_git_is_on_a_branch_and_refuses_what_it_cannot_do() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Git).await;
    let out = host.from("main").await;
    assert_eq!(out.code, Some(2), "{out:#?}");
    assert!(
        out.stderr
            .contains("no revision 'main'. It has no commit yet"),
        "{out:#?}"
    );
    host.prints(COMMIT).await;
    let first = host.prints("git -C repo rev-parse main").await;

    for bad in ["", "-f", "nothing", "main:", "main^{tree}"] {
        let out = host.from(bad).await;
        assert_eq!(out.code, Some(2), "{bad}: {out:#?}");
        assert!(host.is_clean().await, "{bad}");
    }
    let out = host.from("main").await;
    let said = format!(
        "attached workspace 'agent-2' in space 'demo'\n\
         checked out the new branch 'agent-2' in workspace 'agent-2', at {}\n",
        &first[..12]
    );
    assert_eq!((out.code, &out.stdout), (Some(0), &said), "{out:#?}");
    // macOS puts attributes of `.git` in a file `._.git`, which Git does not show.
    let state = "cd ws/agent-2; git symbolic-ref HEAD; git status --porcelain
                 ls -A | grep -v '^[.]_'";
    assert_eq!(host.prints(state).await, "refs/heads/agent-2\n.git");
    let out = host.from("main").await;
    assert_eq!(out.code, Some(2));
    assert!(out.stderr.contains("has files"), "{out:#?}");

    // The branch of the workspace is there already: at the revision, elsewhere, and in use.
    let empty = "rm -rf ws/agent-2/.git repo/.git/worktrees/agent-2";
    host.prints(empty).await;
    let out = host.from("main").await;
    assert!(out.stdout.contains("checked out 'main' in"), "{out:#?}");
    assert_eq!(host.prints(state).await, "refs/heads/agent-2\n.git");
    host.prints("cd ws/agent-2; git commit -q --allow-empty -m next")
        .await;
    host.prints(empty).await;
    let out = host.from("main").await;
    assert_eq!(out.code, Some(2), "{out:#?}");
    assert!(out.stderr.contains("use --from agent-2"), "{out:#?}");
    host.prints("git -C repo worktree add -q ../ws/agent-1 agent-2")
        .await;
    let out = host.from("agent-2").await;
    assert_eq!(out.code, Some(2), "{out:#?}");
    assert!(out.stderr.contains("already used by worktree"), "{out:#?}");
    assert_eq!(host.prints("ls -A ws/agent-2").await, "");
    host.end().await;
}

/// `jj` does not import the work of others, and has their commit after the checkout all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_can_begin_at_the_work_of_another_host() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(COMMIT).await;
    // Only the ref at the place for such work has the commit.
    let theirs = "cd repo; tree=$(git rev-parse 'main^{tree}')
                  oid=$(git commit-tree -p main -m theirs $tree)
                  git update-ref refs/space/agent-9/feature $oid; echo $oid";
    let mut out = None;
    for _ in 0..3 {
        // No host has contributed it, so the daemon may remove the ref in between.
        let oid = host.prints(theirs).await;
        let ended = host.from("space/agent-9/feature").await;
        let is_done = ended.code == Some(0);
        out = Some((oid, ended));
        if is_done {
            break;
        }
    }
    let (oid, out) = out.unwrap();
    assert_eq!(out.code, Some(0), "{out:#?}");
    let parent = "cd ws/agent-2; jj log --no-graph -r @- -T 'commit_id ++ \" \" ++ description'";
    assert_eq!(host.prints(parent).await, format!("{oid} theirs"));
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_that_fails_or_is_interrupted_leaves_nothing() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(COMMIT).await;
    let jj = "command -v jj";
    let jj = host.prints(jj).await;
    let git = host.prints("command -v git").await;
    let old = "echo 'jj 0.47.9'";
    let late = format!("[ \"$1\" = --version ] && exec {jj} --version; echo 'Error: no'; exit 1");
    let late = late.replace("'Error: no'", "'Error: no' >&2");
    let half =
        format!("{git} \"$@\" || exit; [ \"$1\" != worktree ] || {{ echo bad >&2; exit 3; }}");
    let refuses = "echo 'fatal: unknown repository extension found:' >&2
                   printf '\\trelativeworktrees\\n' >&2; exit 128";
    for (program, script, reason) in [
        (
            "git",
            refuses,
            "git has failed: fatal: unknown repository extension found: relativeworktrees",
        ),
        (
            "jj",
            old,
            "'jj 0.47.9' is not jj 0.48.0 or newer, and the Space was made for jj",
        ),
        ("jj", &late, "jj has failed: Error: no"),
        ("git", &half, "git has failed: bad"),
    ] {
        let mut command = host.kleya(&[&FROM[..], &["main"]].concat());
        command.env("PATH", host.program(program, script));
        let out = ended(command).await;
        assert_eq!(out.code, Some(74), "{out:#?}");
        assert!(out.stderr.contains(reason), "{out:#?}");
        assert!(!out.stderr.contains("are left"), "{out:#?}");
        assert!(host.is_clean().await, "{reason}");
    }

    let begun = host.home.path().join("begun");
    let slow = format!(
        "[ \"$1\" = --version ] && exec {jj} --version; touch {}; exec sleep 60",
        begun.display()
    );
    let mut command = host.kleya(&[&FROM[..], &["main"]].concat());
    command.env("PATH", host.program("jj", &slow));
    let child = command.spawn().unwrap();
    wait_for(&begun).await;
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    let ended = child.wait_with_output().await.unwrap();
    assert_eq!(ended.status.code(), Some(130), "{ended:?}");
    assert!(host.is_clean().await);

    let out = host.from("main").await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    let head = "git -C ws/agent-2 symbolic-ref -q HEAD || echo detached";
    assert_eq!(host.prints(head).await, "detached");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_checkout_keeps_what_others_have_made_meanwhile() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Git).await;
    host.prints(COMMIT).await;
    let git = host.prints("command -v git").await;
    let mount = host.mountpoint.display();
    // The last question before `worktree add` is the one for the branch of the workspace.
    let asks = "[[ \"$*\" = *refs/heads/agent-2^* ]]";
    let commit = "GIT_AUTHOR_NAME=T GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=T \
                  GIT_COMMITTER_EMAIL=t@example.com";
    for (meanwhile, left) in [
        // A program writes the first file.
        (
            format!("echo mine > {mount}/ws/agent-2/notes.md"),
            "cat ws/agent-2/notes.md; rm ws/agent-2/notes.md",
        ),
        // A branch of that name arrives from another host.
        (
            format!(
                "new=$({commit} {git} -C {mount}/repo commit-tree -m mine main^{{tree}})
                 {git} -C {mount}/repo update-ref refs/heads/agent-2 $new"
            ),
            "git -C repo log --format=%s agent-2; git -C repo update-ref -d refs/heads/agent-2",
        ),
    ] {
        let script = format!("{git} \"$@\"; code=$?; if {asks}; then {meanwhile}; fi; exit $code");
        let mut command = host.kleya(&[&FROM[..], &["main"]].concat());
        command.env("PATH", host.program("git", &script));
        let out = ended(command).await;
        assert_ne!(out.code, Some(0), "{out:#?}");
        assert!(out.stderr.contains("already exists"), "{out:#?}");
        assert_eq!(host.prints(left).await, "mine", "{out:#?}");
        assert!(host.is_clean().await);
    }
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_checkout_goes_without_the_files_of_the_user() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    host.prints(
        "cd ws/agent-1; git init -q; mkdir -p a/b; echo x > a/b/c; echo y > d; ln -s d e
         git add .; git commit -qm first; git -C ../../repo fetch -q ../ws/agent-1 HEAD:main
         rm -rf .git a d e",
    )
    .await;
    let jj = host.prints("command -v jj").await;
    let writes = format!(
        "[ \"$1\" = --version ] && exec {jj} --version
         ls a/b/c d e > /dev/null && echo mine > a/mine
         git -C ../../repo worktree add -q --detach ../ws/agent-1 main
         echo 'Error: no' >&2; exit 1"
    );
    let mut command = host.kleya(&[&FROM[..], &["main"]].concat());
    command.env("PATH", host.program("jj", &writes));
    let out = ended(command).await;
    assert_eq!(out.code, Some(74), "{out:#?}");
    let left = "workspace 'agent-2' has files that the checkout did not make, and they stay there";
    assert!(out.stderr.contains(left), "{out:#?}");
    let state =
        "cd ws/agent-2; find . -mindepth 1 ! -name '._*' | sort; cat a/mine; ls ../../repo/.git/worktrees";
    // The worktree that somebody has made meanwhile for another workspace stays too.
    assert_eq!(host.prints(state).await, "./a\n./a/mine\nmine\nagent-1");
    host.prints("rm -r ws/agent-2/a").await;
    let out = host.from("main").await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    host.end().await;
}

async fn wait_for(file: &Path) {
    for _ in 0..600 {
        if file.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("'{}' does not appear", file.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_status_warns_of_a_repository_that_is_not_the_one_of_the_space() {
    if !can_mount() {
        return;
    }
    let host = live(VcsMode::Both).await;
    let status = || async { ended(host.kleya(&["space", "status", "demo"])).await };
    let warning = "workspace 'agent-1' has a repository of its own";
    host.prints("echo x > ws/agent-1/x; mkdir ws/agent-1/sub; git init -q ws/agent-1/sub")
        .await;
    assert!(!status().await.stderr.contains(warning));
    for init in [
        "jj git init --colocate",
        "jj git init --no-colocate",
        "git init -q",
    ] {
        host.prints(&format!("cd ws/agent-1; {init}")).await;
        assert!(status().await.stderr.contains(warning), "{init}");
        let json = ["space", "status", "demo", "--json"];
        let out = ended(host.kleya(&json)).await;
        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        let named = &json["data"]["checkouts"]["workspaces"];
        let own = serde_json::json!([{ "workspace": "agent-1", "state": "own-repository" }]);
        assert_eq!(named, &own);
        assert!(!out.stderr.contains(warning));
        host.prints("rm -rf ws/agent-1/.git ws/agent-1/.jj").await;
    }
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_commits_of_a_jj_repository_without_git_files_can_be_brought_over() {
    if !can_mount() {
        return;
    }
    let (_, says) = PROBLEMS
        .split_once("is not colocated. Run `")
        .expect("the guide has the commands");
    let mut commands = says.split('`').step_by(2);
    let (export, fetch) = (commands.next().unwrap(), commands.next().unwrap());
    let host = live(VcsMode::Both).await;
    let make = "cd ws/agent-1; jj git init --no-colocate; echo a > a; jj commit -m one
                jj bookmark create rescued -r @-";
    host.prints(make).await;
    let plain = host
        .types("git -C repo fetch ../ws/agent-1 rescued:rescued")
        .await;
    assert!(
        plain
            .stderr
            .contains("does not appear to be a git repository"),
        "{plain:#?}"
    );
    host.prints(&format!("cd ws/agent-1; {export}; cd ../../repo; {fetch}"))
        .await;
    let log = "git -C repo log --format=%s rescued";
    assert_eq!(host.prints(log).await, "one");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_commits_of_a_repository_of_its_own_can_be_brought_over() {
    if !can_mount() {
        return;
    }
    let blocks = typed(PROBLEMS, "### A workspace `has a repository of its own`");
    let [rescue] = &blocks[..] else {
        panic!("expected one block: {blocks:#?}");
    };
    let host = live(VcsMode::Both).await;
    host.prints(
        "cd ws/agent-1; jj git init; echo a > a; jj commit -m one
         echo b > .b; mkdir c; echo c > c/c",
    )
    .await;
    let old = host.home.path().join("agent-1-old").display().to_string();
    let out = host
        .types(&here(&host, rescue).replace("~/agent-1-old", &old))
        .await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    let state = "cd ws/agent-1; cat a .b c/c; git -C ../../repo log --format=%s rescued";
    assert_eq!(host.prints(state).await, "a\nb\nc\n\none");
    let out = ended(host.kleya(&["space", "status", "demo"])).await;
    assert!(!out.stderr.contains("repository of its own"), "{out:#?}");

    // Files that were deleted with their `.git` leave a worktree that Git still knows.
    host.prints("cd ws/agent-1; rm -rf .git .jj .b a c").await;
    let from = [
        "space", "ws", "attach", "demo", "agent-1", "--from", "rescued",
    ];
    let out = ended(host.kleya(&from)).await;
    let known = "is a missing but already registered worktree";
    assert!(out.stderr.contains(known), "{out:#?}");
    host.prints("git -C repo worktree prune").await;
    let out = ended(host.kleya(&from)).await;
    assert_eq!(out.code, Some(0), "{out:#?}");
    host.end().await;
}

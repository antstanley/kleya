//! When the managed setting of `jj` is made, and what it leaves alone.

use super::{moves::hide_jj, *};
use std::{fs, os::unix::fs::PermissionsExt as _};

/// What `jj` says of the setting in the repository that `ws/agent-1` uses.
const VALUE: &str =
    "jj -R ws/agent-1 --ignore-working-copy config list --repo git.abandon-unreachable-commits";
const KEPT: &str = "git.abandon-unreachable-commits = false";
const SETTINGS: &str =
    "cat \"$(jj -R ws/agent-1 --ignore-working-copy config path --repo 2> /dev/null)\"";
/// A repository of `jj` in the workspace, which uses the Git repository of the Space.
const OWN_REPOSITORY: &str = "cd ws/agent-1; jj git init --quiet --colocate 2> /dev/null";

impl Host {
    pub(super) fn home(&self) -> PathBuf {
        self.node.tmp.path().join("home")
    }

    async fn problem(&self) -> Option<String> {
        self.shared().await.last_error
    }

    async fn look(&self) {
        Box::pin(self.daemon.daemon().apply_contributions()).await;
    }
}

/// A host on which `ws/agent-1` is a Git worktree with one commit.
async fn with_git(lab: &Lab) -> Host {
    let host = lab.host().await;
    host.attach("agent-1", false).await;
    host.sh(GIT_REPOSITORY).await;
    host
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_gets_the_setting_when_it_is_made_moved_or_replaced() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x91);
    let (a, b) = (with_git(&lab).await, lab.host().await);
    a.look().await;
    a.sh(OWN_REPOSITORY).await;
    a.sh("cd ws/agent-1; jj config set --repo ui.color never")
        .await;
    a.prints(
        VALUE,
        "Warning: No matching config key for: git.abandon-unreachable-commits",
    )
    .await;
    // Each of these finds it: a look for contributions, a pass over the shared data and a flush.
    a.look().await;
    a.prints(VALUE, KEPT).await;
    for by in ["pass", "flush"] {
        a.sh("rm -rf ws/agent-1/.jj").await;
        a.sh(OWN_REPOSITORY).await;
        if by == "pass" {
            a.exchange_limited().await;
        } else {
            a.flush("agent-1").await;
        }
        a.prints(VALUE, KEPT).await;
    }
    let id = a.sh("cat ws/agent-1/.jj/repo/config-id").await;
    a.release("agent-1").await;

    // The ID comes along, but the settings do not. They are there when the attach answers.
    b.attach("agent-1", false).await;
    assert_eq!(b.sh("cat ws/agent-1/.jj/repo/config-id").await, id);
    assert_eq!(b.sh(VALUE).await, KEPT);
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_repository_has_the_setting_before_its_operations_come() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x92);
    let (a, mut b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    assert_eq!(b.sh(VALUE).await, KEPT);

    // The daemon is updated: a new one goes on with a repository that lacks the setting.
    b.sh(&format!(
        "{SETTINGS} > /dev/null; rm -rf \"$HOME/jj/repos\""
    ))
    .await;
    b.daemon.shutdown().await.unwrap();
    b.daemon = lab.start_daemon(&b.node, false);
    b.grant(&lab, &["agent-1"]).await;
    b.attach("agent-1", false).await;
    assert_eq!(b.sh(VALUE).await, KEPT);
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_user_has_set_stays() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x93);
    let a = with_git(&lab).await;
    a.sh(OWN_REPOSITORY).await;
    // Neither of the programs that are named here runs.
    let settings = "# mine\n[ui]\ncolor = \"never\" # keep\npager = \"touch ran\"\n\
                    [aliases]\nconfig = [\"util\", \"exec\", \"--\", \"touch\", \"ran\"]\n";
    let write = format!(
        "cd ws/agent-1; jj config set --repo ui.color never
         cat > \"$(jj config path --repo)\" <<'END'\n{settings}END"
    );
    a.sh(&write).await;
    a.look().await;
    let with_setting = format!("{settings}\n[git]\nabandon-unreachable-commits = false");
    a.prints(SETTINGS, &with_setting).await;
    a.sh("! ls ran ws/agent-1/ran / | grep -x ran").await;

    // The opposite is an answer too, also for a new daemon.
    let opposite = "jj -R ws/agent-1 config set --repo git.abandon-unreachable-commits true";
    a.sh("rm -rf ws/agent-1/.jj").await;
    a.sh(OWN_REPOSITORY).await;
    a.sh(opposite).await;
    a.look().await;
    a.prints(VALUE, &KEPT.replace("false", "true")).await;
    assert_eq!(a.problem().await, None);
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_of_an_old_repository_go_to_the_user() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x94);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("rm -f repo/.jj/repo/config-id; echo 'ui.color = \"never\"' > repo/.jj/repo/config.toml")
        .await;
    a.publish("agent-1").await;
    a.prints(
        SETTINGS,
        "ui.color = \"never\"\n\n[git]\nabandon-unreachable-commits = false",
    )
    .await;
    a.stop().await;
}

/// `jj` stops in a repository with settings if it cannot write to the directory for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_is_stored_and_moves_after_a_user_has_set_something() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x95);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; jj config set --repo ui.color never")
        .await;
    for host in [&a, &b] {
        host.attach("agent-1", false).await;
        host.sh("cd ws/agent-1; echo more >> more.txt; jj commit --quiet -m more")
            .await;
        host.publish("agent-1").await;
        assert_eq!(host.shared().await.unpublished, [""; 0]);
        host.release("agent-1").await;
    }
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_outside_the_space_is_left_alone() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x96);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh("jj git init --quiet \"$HOME/other\"
          mkdir ws/agent-1/.jj; printf \"$HOME/other/.jj/repo\" > ws/agent-1/.jj/repo")
        .await;
    a.look().await;
    a.sh("! ls \"$HOME/other/.jj/repo/config-id\" \"$HOME/jj\" 2> /dev/null")
        .await;
    assert_eq!(a.problem().await, None);
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pointer_that_is_too_large_is_not_followed() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9a);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    // Another host could have put a file of any size there.
    a.sh(
        "cd ws/agent-1; jj git init --quiet x 2> /dev/null; mkdir .jj
          { printf './%.0s' $(seq 512); printf ../x/.jj/repo; } > .jj/repo",
    )
    .await;
    a.look().await;
    a.sh("! ls ws/agent-1/x/.jj/repo/config-id 2> /dev/null")
        .await;
    assert_eq!(a.problem().await, None);
    a.sh("printf ../x/.jj/repo > ws/agent-1/.jj/repo").await;
    a.look().await;
    assert_eq!(a.sh(&VALUE.replace("agent-1", "agent-1/x")).await, KEPT);
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_in_a_repository_with_an_id_is_tried_again() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9b);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.sh("cd ws/agent-1; jj config set --repo ui.color never
          jj config path --repo > \"$HOME/path\"
          echo 'broken =' > \"$(cat \"$HOME/path\")\"")
        .await;
    a.look().await;
    let problem = a.problem().await.expect("the settings cannot be read");
    assert!(problem.starts_with("jj may hide commits in ws/agent-1: "));
    let id = a.sh("cat repo/.jj/repo/config-id").await;
    a.sh("echo > \"$(cat \"$HOME/path\")\"").await;
    a.attach("agent-1", false).await;
    assert_eq!(a.problem().await, None);
    assert_eq!(a.sh(VALUE).await, KEPT);
    assert_eq!(a.sh("cat repo/.jj/repo/config-id").await, id);
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_status_says_why_a_setting_is_missing_and_all_else_works() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x97);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    let set_mode = |mode| fs::set_permissions(a.home(), fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o500);
    a.look().await;
    let problem = a.problem().await.expect("the setting is missing");
    assert!(problem.starts_with("jj may hide commits in ws/agent-1: "));
    assert!(problem.contains("Permission denied"), "{problem}");
    a.flush("agent-1").await;
    let shared = a.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    // An attach tries it again at once, and any other look a little later.
    set_mode(0o700);
    a.look().await;
    assert_eq!(a.problem().await, Some(problem));
    a.attach("agent-1", false).await;
    assert_eq!(a.problem().await, None);
    assert_eq!(a.sh(VALUE).await, KEPT);
    a.release("agent-1").await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_jj_is_named_once() {
    if !can_mount() || Path::new("/usr/local/bin/jj").exists() {
        return;
    }
    let lab = Lab::new(0x98);
    let (limited, owner) = (lab.host().await, lab.publisher().await);
    for host in [&limited, &owner] {
        host.attach("agent-1", true).await;
        host.sh("rm -rf ws/agent-1/.jj").await;
        let make = JJ_REPOSITORY.replace("git init -q --bare repo/.git", "");
        host.sh(&make).await;
    }
    let dir = tempfile::tempdir().unwrap();
    let jj = std::env::var_os("PATH").unwrap();
    let jj = std::env::split_paths(&jj).map(|dir| dir.join("jj"));
    let jj = jj.into_iter().find(|jj| jj.is_file()).unwrap();
    if hide_jj(dir.path()).is_none() || Path::new("/opt/homebrew/bin/jj").exists() {
        return;
    }
    owner.look().await;
    let missing = "jj may hide commits in ws/agent-1: jj is not installed";
    assert_eq!(owner.problem().await.as_deref(), Some(missing));

    // The one of the user is found, although the `PATH` of the daemon does not have it.
    let bin = owner.home().join(".cargo/bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(jj, bin.join("jj")).unwrap();
    owner.attach("agent-1", false).await;
    assert_eq!(owner.problem().await, None);
    owner
        .sh(&format!(
            "PATH=\"$HOME/.cargo/bin:$PATH\"; test \"$({VALUE})\" = '{KEPT}'"
        ))
        .await;
    limited.stop().await;
    owner.stop().await;
}

/// `jj` is not for a local copy, but nothing keeps a program from using it there.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jj_in_a_local_copy_has_the_setting() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x99);
    let a = with_git(&lab).await;
    a.release("agent-1").await;
    let copied = copied::Copied::new(&lab, "agent-1").await;
    copied.sh(OWN_REPOSITORY).await;
    copied.look().await;
    assert_eq!(copied.sh(VALUE).await, KEPT);
    a.stop().await;
    copied.0.stop().await;
}

/// Neither what the user has set to print a value nor another value on top of it hides it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_value_of_the_user_is_found_however_it_is_shown() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9c);
    let a = with_git(&lab).await;
    let of_repository = |value: &str| {
        format!(
            "grep -x 'abandon-unreachable-commits = {value}' \
             \"$(jj -R ws/agent-1 --ignore-working-copy config path --repo 2> /dev/null)\""
        )
    };
    let set = "jj -R ws/agent-1 config set";
    let opposite = "git.abandon-unreachable-commits true";
    for (settings, value) in [
        (
            format!("{set} --repo {opposite}; {set} --workspace {opposite}"),
            "true",
        ),
        (
            format!("{set} --repo {opposite}; {set} --repo templates.config_list '\"\"'"),
            "true",
        ),
        // `jj` cannot use this one at all.
        (
            format!("{set} --repo templates.config_list '\"missing\"'"),
            "false",
        ),
    ] {
        a.sh("rm -rf ws/agent-1/.jj").await;
        a.sh(OWN_REPOSITORY).await;
        a.sh(&settings).await;
        a.attach("agent-1", false).await;
        assert_eq!(a.problem().await, None, "{settings}");
        let (is_there, printed) = a.try_sh(&of_repository(value)).await;
        assert!(is_there, "{settings}: {printed}");
    }
    a.stop().await;
}

/// The `jj` of the daemon has a directory of its own, and would move them there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_of_an_old_repository_wait_for_the_directory_of_the_user() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9d);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    let set_mode = |mode| fs::set_permissions(a.home(), fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o500);
    a.sh(
        "rm -f repo/.jj/repo/config-id; echo 'ui.color = \"never\"' > repo/.jj/repo/config.toml
          echo 'ui.editor = \"mine\"' > ws/agent-1/.jj/workspace-config.toml",
    )
    .await;
    a.look().await;
    a.flush("agent-1").await;
    let left =
        "jj: the settings in repo/.jj/repo/config.toml cannot be moved to your configuration \
                directory yet";
    assert_eq!(a.shared().await.unpublished, [left]);
    a.sh(
        "test ! -L repo/.jj/repo/config.toml; test ! -e repo/.jj/repo/config-id
          test ! -L ws/agent-1/.jj/workspace-config.toml",
    )
    .await;
    set_mode(0o700);
    a.attach("agent-1", false).await;
    assert_eq!(a.problem().await, None);
    assert_eq!(
        a.sh(SETTINGS).await,
        "ui.color = \"never\"\n\n[git]\nabandon-unreachable-commits = false"
    );
    let editor = "jj -R ws/agent-1 --ignore-working-copy config list --workspace ui.editor";
    assert_eq!(a.sh(editor).await, "ui.editor = \"mine\"");

    // The next host has everything all the same.
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.sh("cat ws/agent-1/one.txt; jj -R ws/agent-1 log -r topic")
        .await;
    a.stop().await;
    b.stop().await;
}

/// Settings of a workspace can come to a repository that the daemon has looked at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_settings_of_a_workspace_go_to_the_user_too() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9e);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.publish("agent-1").await;
    assert_eq!(a.sh(VALUE).await, KEPT);
    // The daemon has to ask about a new operation.
    a.sh("cd ws/agent-1; jj commit --quiet -m more
          echo 'ui.editor = \"mine\"' > .jj/workspace-config.toml")
        .await;
    a.publish("agent-1").await;
    let editor = "jj -R ws/agent-1 --ignore-working-copy config list --workspace ui.editor";
    assert_eq!(a.sh(editor).await, "ui.editor = \"mine\"");
    a.stop().await;
}

/// It has settings, but `~/.config/jj` was cleaned up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attach_makes_a_setting_again_that_was_deleted() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x9f);
    let a = with_git(&lab).await;
    a.sh(OWN_REPOSITORY).await;
    a.look().await;
    assert_eq!(a.sh(VALUE).await, KEPT);
    a.sh("rm -rf \"$HOME/jj/repos\"").await;
    a.attach("agent-1", false).await;
    assert_eq!(a.sh(VALUE).await, KEPT);
    a.stop().await;
}

/// Have the `jj` that this process finds run `script` before a command about settings. It is gone
/// with the directory that this returns.
fn replace_jj(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let jj = std::env::split_paths(&path).map(|dir| dir.join("jj"));
    let jj = jj.into_iter().find(|jj| jj.is_file()).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *' config '*) {script};; esac\nexec '{}' \"$@\"\n",
        jj.display()
    );
    fs::write(dir.path().join("jj"), script).unwrap();
    fs::set_permissions(dir.path().join("jj"), fs::Permissions::from_mode(0o755)).unwrap();
    let dirs = std::iter::once(dir.path().to_owned()).chain(std::env::split_paths(&path));
    // Nextest runs each test in a process of its own.
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    dir
}

/// On a Mac, the kernel can say for a moment that a file of a workspace is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_that_jj_reports_once_is_not_shown() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xa2);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    let left = tempfile::tempdir().unwrap();
    let left = left.path().join("left");
    let fails = |times: usize| {
        fs::write(&left, "x".repeat(times)).unwrap();
        format!(
            "f='{}'; if test -s \"$f\"; then n=$(cat \"$f\"); printf %s \"${{n#x}}\" > \"$f\"; \
             echo 'Error: not now' >&2; exit 1; fi",
            left.display()
        )
    };
    let _dir = replace_jj(&fails(1));
    a.attach("agent-1", false).await;
    assert_eq!(a.problem().await, None);
    assert_eq!(fs::read_to_string(&left).unwrap(), "", "it was asked twice");
    a.sh(&format!("test \"$({VALUE})\" = '{KEPT}'")).await;

    fails(2);
    a.sh("rm -rf \"$HOME/jj/repos\"").await;
    a.attach("agent-1", false).await;
    let problem = "jj may hide commits in ws/agent-1: Error: not now";
    assert_eq!(a.problem().await.as_deref(), Some(problem));
    a.stop().await;
}

/// A `jj` that does not answer about settings, and is the usual one otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_jj_that_hangs_holds_up_neither_an_attach_nor_a_release() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xa0);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(JJ_REPOSITORY).await;
    let _dir = replace_jj("exec sleep 600");
    let since = Instant::now();
    a.attach("agent-1", false).await;
    let problem = "jj may hide commits in ws/agent-1: jj has not answered within 5 seconds";
    assert_eq!(a.problem().await.as_deref(), Some(problem));
    a.publish("agent-1").await;
    a.release("agent-1").await;
    assert!(
        since.elapsed() < Duration::from_secs(20),
        "{:?}",
        since.elapsed()
    );
    a.look().await;
    assert_eq!(a.problem().await, None);
    a.stop().await;
}

/// The Space has operations of `jj`, and this workspace a repository of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_with_its_own_repository_is_stored_beside_a_shared_one() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xa1);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.attach("agent-2", false).await;
    a.sh(JJ_REPOSITORY).await;
    a.publish("agent-1").await;
    a.sh(
        "cd ws/agent-2; jj git init --quiet 2> /dev/null; echo own > own.txt
          jj commit --quiet -m own; rm -f .jj/repo/config-id
          echo 'ui.color = \"never\"' > .jj/repo/config.toml",
    )
    .await;
    a.flush("agent-2").await;
    assert_eq!(a.problem().await, None);
    a.release("agent-2").await;
    a.stop().await;
}

//! Commits that Git makes and checks in `kleya space exec`.

use crate::{
    host::{ended, Host},
    nfs_client::kernel::can_mount,
};
use space_core::model::AuthorIdentity;
use std::process::Stdio;
use tokio::process::Command;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_signs_and_verifies_commits_with_the_running_kleya() {
    if !can_mount() {
        return;
    }
    let author = AuthorIdentity::new("Agent {workspace}", "{workspace}@example.com").unwrap();
    let host = Host::start(Some(author)).await;
    let made = host
        .exec(&format!(
            "cd '{}'
             git -C repo rev-parse --git-dir >/dev/null 2>&1 || git init --quiet repo
             git -C repo worktree add --quiet --orphan -b agent-1 ../ws/agent-1
             cd ws/agent-1
             echo one > file; git add file; git commit --quiet -m first
             git verify-commit HEAD 2>&1
             git log -1 --format='%G? %GS %an'",
            host.mountpoint.display()
        ))
        .await;
    assert_eq!(made.code, Some(0), "{made:?}");
    assert!(made.stdout.contains("Good \"git\" signature"), "{made:?}");
    let last = made.stdout.lines().last();
    assert_eq!(
        last,
        Some("G agent-1@example.com Agent agent-1"),
        "{made:?}"
    );

    let verified = ended(host.kleya(&["space", "verify-commit", "demo", "agent-1"])).await;
    assert_eq!(verified.code, Some(0), "{verified:?}");
    assert!(
        verified.stdout.starts_with("verified=true "),
        "{verified:?}"
    );
    host.end().await;
}

/// Git runs `kleya` in another directory than whoever has set `KLEYA_CONFIG`.
#[tokio::test]
async fn git_calls_do_not_need_the_configuration() {
    let home = tempfile::tempdir().unwrap();
    for (operation, told) in [("sign", "KLEYA_SPACE"), ("check-novalidate", "signature")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home.path())
            .env("KLEYA_CONFIG", "not-here.toml")
            .current_dir(home.path())
            .args(["-Y", operation, "-n", "git"])
            .stdin(Stdio::null());
        let output = command.output().await.unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(stderr.contains(told), "{stderr}");
    }
}

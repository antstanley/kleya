//! Who commits in `kleya space exec` are made by.

use crate::{
    host::{ended, files_with, Host, Log},
    nfs_client::kernel::can_mount,
};
use space_core::model::{AuthorIdentity, SpaceIpcResponse};
use std::time::{Duration, Instant};

/// For how long the kernel may show the list of signers as it was: `acregmax`, and some time for
/// a busy host.
const OLD_SIGNERS_MAX: Duration = Duration::from_secs(3 + 7);

/// Prints author and committer as Git takes them, and the author for `jj`.
const PRINT: &str =
    "for who in AUTHOR COMMITTER; do git var GIT_${who}_IDENT | sed 's/>.*/>/'; done
     echo \"$JJ_USER <$JJ_EMAIL>\"";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_author_comes_from_the_preset_then_from_the_space() {
    if !can_mount() {
        return;
    }
    let author = AuthorIdentity::new("Agent {workspace}", "{workspace}@example.com").unwrap();
    let host = Host::start(Some(author)).await;
    let preset = [
        ("GIT_AUTHOR_NAME", "A B"),
        ("GIT_COMMITTER_NAME", "A B"),
        ("GIT_AUTHOR_EMAIL", "a@b.c"),
        ("GIT_COMMITTER_EMAIL", "a@b.c"),
    ];
    let mut generation = 0;
    for (synced, expected) in [
        (&preset[..0], "Agent agent-1 <agent-1@example.com>"),
        (&preset[..2], "A B <agent-1@example.com>"),
        (&preset[2..4], "Agent agent-1 <a@b.c>"),
        (&preset[..], "A B <a@b.c>"),
    ] {
        generation += 1;
        host.sync(generation, synced).await;
        let out = host.exec(PRINT).await;
        assert_eq!(out.code, Some(0), "{out:?}");
        let lines: Vec<&str> = out.stdout.lines().collect();
        assert_eq!(lines, [expected; 3], "{out:?}");
        assert_eq!(out.stderr, "");
    }

    // Not one of the four, and could make Git run something. The packet before it stays.
    let bad = [("GIT_AUTHOR_NAME", "C D"), ("GIT_SSH_COMMAND", "false")];
    let refused = host.try_sync(generation + 1, &bad).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    let script = format!("{PRINT}\ntest -z \"${{GIT_SSH_COMMAND+set}}\"");
    let out = host.exec(&script).await;
    assert_eq!(out.code, Some(0), "{out:?}");
    assert_eq!(out.stdout.lines().next(), Some("A B <a@b.c>"));
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invented_author_is_named_and_no_credential_is_stored() {
    if !can_mount() {
        return;
    }
    let log = Log::of_process();
    let host = Host::start(None).await;
    let token = "not-a-token-but-long-enough-to-find";
    host.sync(1, &[("GH_TOKEN", token)]).await;
    let out = host
        .exec(&format!("test ${{#GH_TOKEN}} = {}; {PRINT}", token.len()))
        .await;
    assert_eq!(out.code, Some(0), "{out:?}");
    let invented = "kleya-space-agent-1 <agent-1@demo.kleya.invalid>";
    assert_eq!(out.stdout.lines().next(), Some(invented));
    let hint = &out.stderr;
    assert!(
        hint.contains(invented) && hint.contains("author_template"),
        "{hint}"
    );
    assert_eq!(hint.lines().count(), 1, "{hint}");

    // The mount, too, but not in a way that could wait for the server on this thread.
    let home = host.home.path().to_path_buf();
    let found = tokio::task::spawn_blocking(move || files_with(&home, token)).await;
    assert_eq!(found.unwrap(), Vec::<std::path::PathBuf>::new());
    assert!(!log.contains(token) && !hint.contains(token));
    assert!(log.contains("demo"), "nothing was logged at all");
    host.end().await;
}

/// Signing keys have certificates that name the author, and live longer than an attachment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_author_is_also_that_of_new_signatures() {
    if !can_mount() {
        return;
    }
    let host = Host::start(None).await;
    let setup = format!(
        "cd '{}'
         git -C repo rev-parse --git-dir >/dev/null 2>&1 || git init --quiet repo
         git -C repo worktree add --quiet --orphan -b agent-1 ../ws/agent-1",
        host.mountpoint.display()
    );
    let out = host.exec(&setup).await;
    assert_eq!(out.code, Some(0), "{out:?}");
    let commit = format!(
        "cd '{}/ws/agent-1'; git commit --quiet --allow-empty -m x",
        host.mountpoint.display()
    );
    let signer = format!(
        "git -C '{}/ws/agent-1' log -1 --format='%G? %GS'",
        host.mountpoint.display()
    );
    let chosen = AuthorIdentity::new("A B", "a@example.com").unwrap();
    for (attach, name, email) in [
        (None, "kleya-space-agent-1", "agent-1@demo.kleya.invalid"),
        (Some(chosen), "A B", "a@example.com"),
    ] {
        if attach.is_some() {
            host.attach(attach).await;
        }
        let made = host.exec(&commit).await;
        assert_eq!(made.code, Some(0), "{made:?}");
        let committed = Instant::now();
        let mut seen = host.exec(&signer).await;
        while seen.stdout.trim() != format!("G {email}") && committed.elapsed() < OLD_SIGNERS_MAX {
            assert_eq!(seen.stdout.trim(), "U", "{seen:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            seen = host.exec(&signer).await;
        }
        assert_eq!(seen.stdout.trim(), format!("G {email}"), "{seen:?}");
        let verified = ended(host.kleya(&["space", "verify-commit", "demo", "agent-1"])).await;
        let author = format!("author={name} <{email}>");
        assert!(verified.stdout.contains(&author), "{verified:?}");
        assert_eq!(verified.code, Some(0), "{verified:?}");
    }
    // Both keys stay valid for the commits that they have signed.
    let log = format!(
        "git -C '{}/ws/agent-1' log --format=%G?",
        host.mountpoint.display()
    );
    assert_eq!(host.exec(&log).await.stdout, "G\nG\n");
    host.end().await;
}

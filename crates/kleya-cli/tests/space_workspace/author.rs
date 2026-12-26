//! Who commits in `kleya space exec` are made by.

use crate::{
    host::{files_with, Host, Log},
    nfs_client::kernel::can_mount,
};
use space_core::model::AuthorIdentity;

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
        // Not one of the four, and could make Git run something.
        ("GIT_SSH_COMMAND", "false"),
    ];
    let mut generation = 0;
    for (synced, expected) in [
        (&preset[..0], "Agent agent-1 <agent-1@example.com>"),
        (&preset[..2], "A B <agent-1@example.com>"),
        (&preset[2..4], "Agent agent-1 <a@b.c>"),
        (&preset, "A B <a@b.c>"),
    ] {
        generation += 1;
        host.sync(generation, synced).await;
        let script = format!("{PRINT}\ntest -z \"${{GIT_SSH_COMMAND+set}}\"");
        let out = host.exec(&script).await;
        assert_eq!(out.code, Some(0), "{out:?}");
        let lines: Vec<&str> = out.stdout.lines().collect();
        assert_eq!(lines, [expected; 3], "{out:?}");
        assert_eq!(out.stderr, "");
    }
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

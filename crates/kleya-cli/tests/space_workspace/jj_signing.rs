//! Commits that `jj` signs in `kleya space exec`, and the settings that it has there.

use crate::{
    host::{ended, Host, Out},
    nfs_client::kernel::can_mount,
};
use space_core::model::AuthorIdentity;
use std::{fs, os::unix::fs::PermissionsExt as _, path::Path};

/// A workspace of `jj` with a Git worktree, and the remote `origin` in the home directory.
const REPOSITORY: &str = "cd ../..
    git -C repo rev-parse --git-dir >/dev/null 2>&1 || git init --quiet repo
    git -C repo worktree add --quiet --orphan -b agent-1 ../ws/agent-1
    cd ws/agent-1
    jj git init --quiet --colocate 2>/dev/null
    git init --quiet --bare \"$HOME/origin.git\"
    jj git remote add origin \"$HOME/origin.git\"
    echo one > one; jj commit --quiet -m one
    jj bookmark create --quiet feat -r @-";
/// Prints what `jj` knows of the signature of a revision.
const SIGNATURE: &str = "signature() { jj log --no-graph -r \"$1\" -T \\
    'if(signature, signature.status() ++ \" \" ++ signature.display(), \"unsigned\") ++ \"\\n\"'; }";
/// What `kleya space exec` prints for a `JJ_CONFIG`, one path in each line.
const PATHS: &str = "echo \"${JJ_CONFIG-unset}\" | tr : '\\n'";

async fn host() -> Host {
    let author = AuthorIdentity::new("Agent {workspace}", "{workspace}@example.com").unwrap();
    Host::start(Some(author)).await
}

fn lines(out: &Out) -> Vec<&str> {
    assert_eq!(out.code, Some(0), "{out:?}");
    out.stdout.lines().collect()
}

async fn verify(host: &Host, revision: &str) -> Out {
    ended(host.kleya(&["space", "verify-commit", "demo", revision])).await
}

/// Commits are unsigned until the push, which signs those of the workspace's author. `path` comes
/// first in the `PATH`.
async fn signs_at_the_push(path: Option<&Path>) {
    let host = host().await;
    // Older ones make no repository beside a Git worktree.
    let repository = match path {
        Some(_) => REPOSITORY.replace("--colocate", "--git-repo ../../repo/.git"),
        None => REPOSITORY.to_owned(),
    };
    let script = format!(
        "{repository}
         {SIGNATURE}
         signature feat
         echo two > two; jj commit --quiet -m two
         jj metaedit --quiet --author 'Someone Else <else@example.com>' @-
         jj bookmark create --quiet other -r @-
         jj git push --quiet --bookmark feat --bookmark other
         jj git export --quiet
         signature feat; signature other
         git verify-commit feat 2>&1 | grep -c 'Good \"git\" signature'
         [ \"$(git rev-parse feat)\" = \"$(git -C \"$HOME/origin.git\" rev-parse feat)\" ]
         echo three > three; jj commit --quiet -m three
         signature @-
         jj sign --quiet -r @-
         signature @-
         jj bookmark create --quiet inside -r @-
         jj git export --quiet"
    );
    let mut command = host.exec_with(&["--no-host-files"], &script);
    if let Some(path) = path {
        let others = std::env::var_os("PATH").unwrap();
        let all = std::iter::once(path.to_owned()).chain(std::env::split_paths(&others));
        command.env("PATH", std::env::join_paths(all).unwrap());
    }
    let made = ended(command).await;
    let good = "good agent-1@example.com";
    let expected = ["unsigned", good, "unsigned", "1", "unsigned", good];
    assert_eq!(lines(&made), expected, "{made:?}");
    assert!(!made.stderr.contains("Deprecated"), "{made:?}");
    for signed in ["feat", "inside"] {
        let checked = verify(&host, signed).await;
        assert!(lines(&checked)[0].starts_with("verified=true "));
    }
    let refused = verify(&host, "other").await;
    assert_eq!(refused.code, Some(1), "{refused:?}");
    let told = "verified=false reason=the commit is not signed\n";
    assert_eq!(refused.stdout, told, "{refused:?}");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jj_signs_commits_when_it_pushes_them() {
    if can_mount() {
        signs_at_the_push(None).await;
    }
}

/// Set `KLEYA_TEST_OLD_JJ` to a directory with `jj` 0.39.0, which knows only the older setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the oldest supported jj, which CI does not install"]
async fn the_oldest_supported_jj_signs_at_the_push_too() {
    let dir = std::env::var_os("KLEYA_TEST_OLD_JJ").expect("KLEYA_TEST_OLD_JJ is not set");
    let dir = Path::new(&dir);
    let printed = std::process::Command::new(dir.join("jj"))
        .arg("--version")
        .output();
    let printed = printed.unwrap().stdout;
    assert!(printed.starts_with(b"jj 0.39.0"), "{printed:?}");
    assert!(can_mount());
    signs_at_the_push(Some(dir)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_signature_nothing_is_pushed_and_the_rest_works() {
    if !can_mount() {
        return;
    }
    let host = host().await;
    // The daemon holds no such workspace, and so refuses to sign.
    let made = host
        .exec(&format!(
            "{REPOSITORY}
             export KLEYA_SPACE_WS=agent-9
             echo two > two; jj status >/dev/null; jj commit --quiet -m two; jj log >/dev/null
             code=0; jj git push --bookmark feat || code=$?
             echo $code; git -C \"$HOME/origin.git\" for-each-ref
             export KLEYA_SPACE_WS=agent-1
             jj git push --quiet --bookmark feat
             git -C \"$HOME/origin.git\" for-each-ref --format='%(refname)'"
        ))
        .await;
    assert_eq!(lines(&made), ["255", "refs/heads/feat"], "{made:?}");
    assert!(made.stderr.contains("agent-9"), "{made:?}");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_settings_of_the_user_stay() {
    if !can_mount() {
        return;
    }
    let host = host().await;
    let own = host.home.path().join("run/jj/demo/agent-1/revset");
    let own = own.to_str().unwrap();

    // Without a file of the user, `jj` cannot write one, and says where it has tried.
    let made = host
        .exec(&format!(
            "{PATHS}; jj config set --user ui.color never 2>&1 || true"
        ))
        .await;
    let printed = lines(&made);
    let user = Path::new(printed[0]);
    assert!(!user.exists(), "{made:?}");
    assert_eq!(printed[1], own);
    assert!(made.stdout.contains("Permission denied"), "{made:?}");
    let permissions = fs::metadata(own).unwrap().permissions();
    assert_eq!(permissions.mode() & 0o777, 0o500);

    // With one it goes there, and `conf.d` counts too.
    let dir = user.parent().unwrap();
    fs::create_dir_all(dir.join("conf.d")).unwrap();
    let settings = "[aliases]\nmine = [\"config\", \"get\"]\n[signing]\nbehavior = \"own\"\n";
    fs::write(user, settings).unwrap();
    fs::write(dir.join("conf.d/more.toml"), "[own]\nmore = \"yes\"\n").unwrap();
    let reads =
        "jj mine own.more; jj mine signing.behavior; jj mine git.abandon-unreachable-commits";
    let made = host
        .exec(&format!(
            "jj config set --user own.added 1; {PATHS}; {reads}"
        ))
        .await;
    let conf_d = dir.join("conf.d");
    let expected = [
        user.to_str().unwrap(),
        conf_d.to_str().unwrap(),
        own,
        "yes",
        "drop",
        "false",
    ];
    assert_eq!(lines(&made), expected, "{made:?}");
    assert!(fs::read_to_string(user).unwrap().contains("added = 1"));

    // A `JJ_CONFIG` of the caller stays whole, and one of an outer `exec` is not doubled.
    let chosen = dir.join("conf.d/more.toml");
    let chosen = chosen.to_str().unwrap();
    let inner = format!(
        "'{}' space exec demo --ws agent-1 -- sh -c 'echo \"$JJ_CONFIG\"'",
        env!("CARGO_BIN_EXE_kleya")
    );
    let mut command = host.exec_with(&["--no-host-files"], &format!("{PATHS}; {inner}"));
    command.env("JJ_CONFIG", chosen);
    let made = ended(command).await;
    let both = format!("{chosen}:{own}");
    assert_eq!(lines(&made), [chosen, own, &both], "{made:?}");

    // An empty one says that `jj` is to read no settings, and an inner `exec` keeps to that.
    let mut command = host.exec_with(&["--no-host-files"], &format!("{PATHS}; {inner}"));
    command.env("JJ_CONFIG", "");
    let made = ended(command).await;
    assert_eq!(lines(&made), [own, own], "{made:?}");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_jj_that_can_be_asked_the_variable_stays() {
    if !can_mount() {
        return;
    }
    let host = host().await;
    let show = "echo \"${JJ_CONFIG-unset}\"";
    for (set, printed) in [(None, "unset\n"), (Some("/a:/b"), "/a:/b\n")] {
        let mut command = host.exec_with(&["--no-host-files"], show);
        command.env("PATH", host.home.path().join("nothing"));
        if let Some(set) = set {
            command.env("JJ_CONFIG", set);
        }
        let made = ended(command).await;
        assert_eq!((made.code, made.stdout.as_str()), (Some(0), printed));
        assert!(!made.stderr.contains("jj"), "{made:?}");
    }
    // One that is there and cannot be run is no missing one.
    let bin = host.home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("jj"), "").unwrap();
    let mut command = host.exec_with(&["--no-host-files"], show);
    command.env("PATH", &bin);
    let made = ended(command).await;
    assert_eq!(lines(&made), ["unset"]);
    assert!(made.stderr.contains("Permission denied"), "{made:?}");

    // One that does not answer holds the program up for a limited time only.
    fs::write(bin.join("jj"), "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
    fs::set_permissions(bin.join("jj"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = host.exec_with(&["--no-host-files"], show);
    command.env("PATH", &bin);
    let began = std::time::Instant::now();
    let made = ended(command).await;
    assert_eq!(lines(&made), ["unset"]);
    assert!(made.stderr.contains("has not answered"), "{made:?}");
    assert!(began.elapsed().as_secs() < 30, "{:?}", began.elapsed());

    // A user who has broken the settings is told, and the program starts all the same.
    let asked = host.exec(PATHS).await;
    let user = Path::new(lines(&asked)[0]);
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    fs::write(user, "= broken").unwrap();
    let made = host.exec(show).await;
    assert_eq!(lines(&made), ["unset"]);
    assert!(made.stderr.contains("does not sign commits"), "{made:?}");
    host.end().await;
}

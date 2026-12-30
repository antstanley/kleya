//! `--copy`: a Space that a host has as a local copy, with real daemons and real files.

use super::{
    on_node::{space_options, Kleyad, Node},
    Bench, Out, Signal,
};
use kleya_daemon::core_session::DaemonCoreHandler;
use space_daemon::{
    bus::KleyadSockets,
    run::{start, RunningDaemon},
};
use std::{
    fs,
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// A directory on a real disk. It is deleted with what is left of a copy in it.
struct DiskDir(tempfile::TempDir);

impl DiskDir {
    fn new() -> Self {
        Self(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap())
    }

    fn copy(&self) -> PathBuf {
        self.0.path().join("work")
    }
}

impl Drop for DiskDir {
    fn drop(&mut self) {
        let mut chmod = Command::new("chmod");
        drop(chmod.args(["-R", "u+rwx"]).arg(self.0.path()).status());
    }
}

/// The machine of the owner, with its daemons.
struct Owner {
    bench: Bench,
    dir: DiskDir,
    space: Option<RunningDaemon>,
    cancel: CancellationToken,
}

impl Owner {
    async fn new() -> Self {
        let (bench, dir, cancel) = (Bench::new().await, DiskDir::new(), CancellationToken::new());
        let state = bench.machine.path("kleyad");
        let kleyad = Kleyad::new(&state).await;
        let run = bench.machine.path("run");
        kleyad.serve(&run, DaemonCoreHandler::new(state), &cancel);
        let mut owner = Self {
            bench,
            dir,
            space: None,
            cancel,
        };
        owner.serve();
        owner
    }

    fn serve(&mut self) {
        let run = self.bench.machine.path("run");
        let mut options = space_options(&self.bench, &self.bench.machine.path(""));
        options.sockets = KleyadSockets::in_run_dir(&run);
        // Where `kleya` looks for it, whose home is that of the machine.
        options.state_dir = self.bench.machine.path(".config/kleya/spaces");
        options.run_dir = run;
        options.flushes_in_background = true;
        self.space = Some(start(options, CancellationToken::new()).unwrap());
    }

    /// Wait for the daemon that an unmount has ended.
    async fn wait_for_its_end(&mut self) {
        self.space.take().unwrap().wait().await.unwrap();
    }

    async fn run(&self, args: &[&str]) -> Out {
        self.bench.machine.run(args).await
    }

    async fn mount(&self) -> Out {
        let path = self.dir.copy().display().to_string();
        let copy = ["mount", "alpha", "--copy", "--ws", "main"];
        let args = [&copy[..], &["--mountpoint", &path]].concat();
        self.run(&args).await
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.copy().join("ws/main").join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    /// Have the configuration name another place for the local store.
    fn choose_store_dir(&self) -> PathBuf {
        let dir = self.dir.0.path().join("stores");
        fs::create_dir(&dir).unwrap();
        let config = self.bench.machine.path("config.toml");
        let text = fs::read_to_string(&config).unwrap();
        let line = format!("[spaces]\nstore_dir = \"{}\"\n", dir.display());
        fs::write(config, format!("{text}\n{line}")).unwrap();
        dir
    }

    async fn status(&self) -> serde_json::Value {
        let out = self.run(&["status", "alpha", "--json"]).await.exits(0);
        serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["data"].take()
    }

    async fn end(mut self) {
        if let Some(space) = self.space.take() {
            space.shutdown().await.unwrap();
        }
        self.cancel.cancel();
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_is_made_used_and_ended_by_the_commands_for_a_mount() {
    let mut owner = Owner::new().await;
    let path = owner.dir.copy();
    let shown = path.display().to_string();
    let out = owner.mount().await.exits(0);
    assert_eq!(out.stdout, format!("copied space 'alpha' to {shown}\n"));
    let said = format!("space 'alpha': copied to {shown}, ");
    assert!(out.stderr.contains(&said), "{out:?}");
    assert!(out.stderr.contains("not encrypted"), "{out:?}");

    owner.write("notes", b"mine");
    let socket = path.join("ws/main/socket");
    drop(UnixListener::bind(&socket).unwrap());
    let out = owner.run(&["ws", "flush", "alpha", "main"]).await.exits(0);
    assert!(
        out.stderr
            .contains("'ws/main/socket' is not stored: no-content"),
        "{out:?}"
    );
    let status = owner.status().await;
    assert_eq!(status["mounted"], false);
    assert_eq!(status["copy"]["state"], "ready");
    assert_eq!(status["copy"]["path"], shown.as_str());
    let out = owner.run(&["status", "alpha"]).await.exits(0);
    let line = format!("copy path={shown} state=ready copying=- failed=- files=");
    assert!(out.stdout.contains(&line), "{out:?}");
    let line = "copy-problem reason=no-content path=ws/main/socket";
    assert!(out.stdout.contains(line), "{out:?}");

    // A program runs in the copy.
    let script = "pwd -P; cat notes; echo more > made";
    let args = [
        "exec", "alpha", "--ws", "main", "--", "/bin/sh", "-c", script,
    ];
    let out = owner.run(&args).await.exits(0);
    let root = path.canonicalize().unwrap().join("ws/main");
    assert_eq!(out.stdout, format!("{}\nmine", root.display()));

    // Its grant names one workspace, and further ones need a new grant.
    let out = owner.run(&["ws", "attach", "alpha", "other"]).await;
    assert_ne!(out.code, Some(0), "{out:?}");

    let file = path.join("ws/main/notes").display().to_string();
    for args in [
        &["artifact", "publish", "alpha", &file][..],
        &["artifact", "get", "alpha", "x", "/dev/null"],
        &["scratch", "path", "alpha"],
    ] {
        let out = owner.run(args).await.exits(2);
        assert!(out.stderr.contains("has a local copy"), "{out:?}");
    }
    owner.run(&["artifact", "list", "alpha"]).await.exits(0);
    owner.run(&["ws", "list", "alpha"]).await.exits(0);

    fs::remove_file(&socket).unwrap();
    owner.run(&["unmount", "alpha"]).await.exits(0);
    assert!(!path.exists());
    owner.wait_for_its_end().await;
    owner.serve();
    owner.mount().await.exits(0);
    let made = fs::read(path.join("ws/main/made")).unwrap();
    assert_eq!(made, b"more\n");
    owner.end().await;
}

/// A grant that ends would leave the files to themselves, so a line in the configuration does not
/// keep it from being renewed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_goes_on_with_its_store_until_that_is_moved_as_printed() {
    let mut owner = Owner::new().await;
    owner.mount().await.exits(0);
    owner.write("notes", b"mine");
    let stores = owner.choose_store_dir();
    let out = owner.mount().await.exits(0);
    let renewed = "The local copy goes on with it, and only its grant is renewed.";
    assert!(out.stderr.contains(renewed), "{out:?}");
    assert_eq!(owner.status().await["copy"]["state"], "ready");

    let out = owner.run(&["store", "move", "alpha"]).await.exits(2);
    let path = owner.dir.copy().display().to_string();
    let again = format!(
        "\n  kleya space mount alpha --copy --ws main --mountpoint '{path}' --lease-mode strict"
    );
    assert!(out.stderr.contains(&again), "{out:?}");
    owner.run(&["unmount", "alpha", "--offline"]).await.exits(0);
    owner.wait_for_its_end().await;
    owner.serve();
    let out = owner.mount().await.exits(2);
    assert!(out.stderr.contains("to move it there:"), "{out:?}");
    assert!(!owner.dir.copy().exists());
    owner.run(&["store", "move", "alpha"]).await.exits(0);
    assert!(stores.join("alpha/store/store.json").exists());
    owner.mount().await.exits(0);
    let notes = fs::read(owner.dir.copy().join("ws/main/notes")).unwrap();
    assert_eq!(notes, b"mine");
    owner.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_reach_the_bucket_without_a_command() {
    let owner = Owner::new().await;
    owner.mount().await.exits(0);
    let before = owner.bench.stored_lease("main").await.unwrap();
    owner.write("notes", b"mine");
    let is_stored = async {
        loop {
            let now = owner.bench.stored_lease("main").await.unwrap();
            if now.root_snapshot != before.root_snapshot {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), is_stored)
        .await
        .unwrap();
    owner.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_cannot_be_stored_fails_the_flush_and_the_unmount() {
    let mut owner = Owner::new().await;
    owner.mount().await.exits(0);
    let secret = owner.write("secret", b"mine");
    set_mode(&secret, 0);
    for args in [&["ws", "flush", "alpha", "main"][..], &["unmount", "alpha"]] {
        let out = owner.run(args).await.exits(74);
        assert!(out.stderr.contains("ws/main/secret"), "{out:?}");
    }
    let out = owner.run(&["unmount", "alpha", "--force"]).await.exits(74);
    let kept = ".kleya/ended/ws/main/secret";
    assert!(out.stderr.contains(kept), "{out:?}");
    assert_eq!(owner.status().await["copy"]["state"], "kept");
    let out = owner.run(&["mount", "alpha"]).await;
    assert_ne!(out.code, Some(0), "{out:?}");

    let discard = ["unmount", "alpha", "--discard"];
    let out = owner
        .bench
        .machine
        .run_with(&discard, "n\n")
        .await
        .exits(10);
    assert!(out.stderr.contains("files of the local copy at"), "{out:?}");
    assert!(owner.dir.copy().join(kept).exists());
    let discard = [&discard[..], &["--yes"]].concat();
    owner.run(&discard).await.exits(0);
    assert!(!owner.dir.copy().exists());
    owner.wait_for_its_end().await;
    owner.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_ended_daemon_has_left_is_shown_without_one() {
    let mut owner = Owner::new().await;
    owner.mount().await.exits(0);
    set_mode(&owner.write("secret", b"mine"), 0);
    // The daemon ends, and cannot store this file.
    owner.space.take().unwrap().shutdown().await.unwrap();
    let status = owner.status().await;
    assert_eq!(status["daemon_running"], false);
    assert_eq!(status["copy"]["state"], "left");
    assert_eq!(status["store_flushed"], false);
    owner.serve();
    // It leaves the files, says so, and names the commands that work.
    let out = owner.run(&["unmount", "alpha", "--force"]).await.exits(0);
    let said = format!("local copy at '{}' are left", owner.dir.copy().display());
    assert!(out.stderr.contains(&said), "{out:?}");
    assert!(out.stderr.contains("unmount alpha --discard"), "{out:?}");
    assert!(
        out.stderr
            .contains("attach the Space as a local copy again"),
        "{out:?}"
    );
    assert!(!out.stderr.contains("mount the Space again"), "{out:?}");
    assert!(owner.dir.copy().exists());
    // The next daemon keeps them beside a new copy, and says where.
    owner.space.take().unwrap().shutdown().await.unwrap();
    owner.serve();
    owner.mount().await.exits(0);
    let status = owner.status().await;
    let kept = status["copy"]["problems"][0]["path"].as_str().unwrap();
    assert!(kept.starts_with(".kleya/ended/kept-"), "{status}");
    let kept = owner.dir.copy().join(kept);
    set_mode(&kept, 0o600);
    assert_eq!(fs::read(&kept).unwrap(), b"mine");
    owner.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_ends_only_the_wait_for_the_files() {
    let owner = Owner::new().await;
    // Nothing is copied in while the daemon is told to do that by nobody.
    let path = owner.dir.copy().display().to_string();
    let args = ["mount", "alpha", "--copy", "--ws", "main"];
    let args = [&args[..], &["--mountpoint", &path]].concat();
    let child = owner.bench.machine.command(&args).spawn().unwrap();
    let group = child.id().unwrap();
    let waits = async {
        while !owner.dir.copy().join(".kleya").exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        super::kill_group(group, Signal::INT);
    };
    let (out, ()) = tokio::join!(super::bench::finish(child), waits);
    // It may have been there already.
    assert!(matches!(out.code, Some(130 | 0)), "{out:?}");
    if out.code == Some(130) {
        // The daemon makes the directory before it answers the attach.
        let says = ["is still being attached", "is still being copied in"];
        let is_told = says.iter().any(|text| out.stderr.contains(text));
        assert!(is_told, "{out:?}");
        assert_eq!(out.stdout, "");
    }
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = owner.status().await;
        if status["copy"]["state"] == "ready" {
            break;
        }
        // The state says why the files are not there.
        let is_late = tokio::time::Instant::now() >= until;
        assert!(!is_late, "{status:#}\nafter the interrupt: {out:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    owner.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_is_refused_without_a_workspace_and_for_the_whole_space() {
    let bench = Bench::new().await;
    let attach = ["attach", "alpha", "--node", "studio", "--copy"];
    for args in [
        &["mount", "alpha", "--copy"][..],
        &[&attach[..], &["--shared-write"]].concat(),
        &[&attach[..], &["--ws", "main", "--no-mount"]].concat(),
    ] {
        let out = bench.machine.run(args).await.exits(2);
        assert_eq!(out.stdout, "", "{args:?}");
    }
    let out = bench.machine.run(&["mount", "--help"]).await.exits(0);
    assert!(!out.stdout.contains("--copy"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_gets_a_copy_and_the_command_ends_when_it_is_there() {
    let bench = Bench::new().await;
    let dir = DiskDir::new();
    let node = Node::start_with(&bench, |options| options.flushes_in_background = true).await;
    let machine = &bench.machine;
    node.enroll(machine).await;
    let path = dir.copy().display().to_string();
    let attach = ["space", "attach", "alpha", "--node", "studio", "--copy"];
    let names = ["--ws", "agent-1", "--ws", "agent-2", "--mountpoint", &path];
    let attach = [&attach[..], &names].concat();
    let out = node.kleya(machine, &attach).await.exits(0);
    assert_eq!(out.stdout, "attached space 'alpha' to node 'studio'\n");
    assert!(out.stderr.contains("copied to"), "{out:?}");
    assert!(dir.copy().join("ws/agent-1").is_dir());

    // Commands on the Node use it, and a further workspace of the grant joins it.
    let on_node = |args: &[&str]| {
        let mut command = machine.kleya(&[&["space"], args].concat());
        command.env("KLEYA_RUNTIME_DIR", node.tmp.path().join("run"));
        super::bench::finish(command.spawn().unwrap())
    };
    let out = on_node(&["ws", "attach", "alpha", "agent-2"])
        .await
        .exits(0);
    assert!(out.stderr.contains("copied to"), "{out:?}");
    fs::write(dir.copy().join("ws/agent-2/made"), b"here").unwrap();
    on_node(&["ws", "release", "alpha", "agent-2"])
        .await
        .exits(0);
    assert!(!dir.copy().join("ws/agent-2").exists());
    let lease = bench.stored_lease("agent-2").await.unwrap();
    assert_eq!(lease.holder, None);

    // Without --copy, the Space does not turn into a mount.
    let attach = [
        "space", "attach", "alpha", "--node", "studio", "--ws", "agent-1",
    ];
    let out = node.kleya(machine, &attach).await.exits(2);
    assert!(out.stderr.contains("already a local copy"), "{out:?}");
    node.end().await;
}

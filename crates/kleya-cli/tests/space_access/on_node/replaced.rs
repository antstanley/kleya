//! A Node that is lost while it holds a workspace is replaced with nobody at the terminal: the
//! commands of `docs/credentials.md`, with `kleya launch` reduced to its first contact.

use super::{super::place::NoMounts, stored::Setting, stored::MARKER, *};

/// How long the programs of the lost Node have to end.
const END: Duration = Duration::from_secs(10);

/// Start a Node that holds `agent-1`, and end it without giving it time to do anything.
async fn lose_a_node(bench: &Arc<Bench>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let on = Arc::clone(bench);
    let node = runtime.spawn(async move {
        let node = Node::start_expecting(&on, Enrollment::Secret, |_| {}).await;
        node.launched(&on.machine).await;
        let attach = ["space", "attach", "alpha", "--node", "studio"];
        let attach = [&attach[..], &["--ws", "agent-1", "--no-mount"]].concat();
        node.kleya(&on.machine, &attach).await.exits(0);
        node
    });
    let node = node.await.unwrap();
    assert!(is_held(bench).await);
    let ended = tokio::task::spawn_blocking(move || runtime.shutdown_timeout(END));
    ended.await.unwrap();
    drop(node);
    assert!(is_held(bench).await, "a lost Node releases nothing");
}

async fn is_held(bench: &Bench) -> bool {
    bench.stored_lease("agent-1").await.is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_node_is_replaced_with_nobody_there() {
    if !can_mount() {
        return;
    }
    let bench = Arc::new(Bench::new().await);
    lose_a_node(&bench).await;

    // The machine of the owner, where the Space is mounted, and the next Node before its launch.
    let node = Node::start_expecting(&bench, Enrollment::Secret, |_| {}).await;
    let _guard = MountGuard::new(&node.mountpoint());
    let run_dir = bench.machine.path("run");
    let options = DaemonOptions {
        sockets: KleyadSockets::in_run_dir(&run_dir),
        run_dir,
        state_dir: bench.machine.path(".config/kleya/spaces"),
        home_dir: None,
        os_mounts: Arc::new(NoMounts),
        ..space_options(&bench, node.tmp.path())
    };
    let owner = start(options, CancellationToken::new()).unwrap();
    let place = bench.machine.path("mnt").display().to_string();
    let mount = ["mount", "alpha", "--ws", "main", "--mountpoint", &place];
    bench.machine.run(&mount).await.exits(0);

    let bench = Arc::into_inner(bench).unwrap();
    let setting = Setting { bench, node };
    setting.store("npm", "NPM_TOKEN", MARKER).await;
    let mut approve = setting.on_terminal(&["creds", "approve", "npm"]);
    approve.wait_for("(60 s, then no) ").await;
    approve.enter("y\n");
    assert_eq!(approve.end().await.0, 0);

    // From here on, no command has a terminal.
    let ws = ["space", "ws", "attach", "alpha", "agent-1"];
    let held = setting.kleya(&ws).await.exits(2);
    assert!(held.stderr.contains("pass --takeover"), "{held:?}");
    let takeover = [&ws[..], &["--takeover"]].concat();
    setting.kleya(&takeover).await.exits(0);
    let release = ["space", "ws", "release", "alpha", "agent-1"];
    setting.kleya(&release).await.exits(0);
    setting.node.launched(&setting.bench.machine).await;
    let script = "pwd -P; echo \"<$NPM_TOKEN>\"";
    let run = ["--preset", "npm", "--", "/bin/sh", "-c", script];
    let harness = [&HARNESS[..], &run].concat();
    let out = setting.kleya(&harness).await.exits(0);
    let root = setting.node.mountpoint().join("ws/agent-1");
    let expected = format!("{}\n<{MARKER}>\n", root.display());
    assert_eq!(out.stdout, expected);
    assert!(out.stderr.contains("without asking: approved until "));

    // Once the approval has ended, the same command starts nothing.
    let end = ["creds", "approve", "--end"];
    setting.kleya(&end).await.exits(0);
    let out = setting.kleya(&harness).await.exits(10);
    assert_eq!(out.stdout, "", "{out:?}");
    owner.shutdown().await.unwrap();
    setting.node.end().await;
}

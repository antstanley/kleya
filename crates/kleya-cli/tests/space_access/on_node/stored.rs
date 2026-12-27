//! A stored secret on its way from the terminal of the operator into the memory of a Node, with
//! `kleya creds` and `kleya space creds sync`. A value must be nowhere else.

use super::{
    super::on_terminal::{OnTerminal, PATIENCE},
    *,
};
use std::time::Instant;

/// No scanner takes it for a real token, and nothing else here contains it.
pub(super) const MARKER: &str = "Marker_value.0815";
const SYNC: [&str; 5] = ["space", "creds", "sync", "alpha", "--preset"];
const TO_NODE: [&str; 2] = ["--node", "studio"];
const QUESTION: &str = "UTC? [y/N] ";

/// What every part of this process has logged, at every level.
#[derive(Clone, Default)]
pub(super) struct Log(pub(super) Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// Files below `dir` that contain `text`.
pub(super) fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let (path, kind) = (entry.path(), entry.file_type().unwrap());
        if kind.is_dir() {
            found.extend(files_with(&path, text));
        } else if kind.is_file() && holds(&fs::read(&path).unwrap(), text) {
            found.push(path);
        }
    }
    found
}

/// A Node with the Space attached, and the machine of its owner with a stored secret.
pub(super) struct Setting {
    pub(super) bench: Bench,
    pub(super) node: Node,
}

impl Setting {
    pub(super) async fn new() -> Self {
        Self::enrolled(Enrollment::Fingerprint).await
    }

    /// The same with a Node that was enrolled by hand, or by itself after its launch.
    pub(super) async fn enrolled(enrollment: Enrollment) -> Self {
        let bench = Bench::new().await;
        let node = Node::start_expecting(&bench, enrollment, |_| {}).await;
        match enrollment {
            Enrollment::Fingerprint => node.enroll(&bench.machine).await,
            Enrollment::Secret => node.launched(&bench.machine).await,
        }
        let attach = ["space", "attach", "alpha", "--node", "studio"];
        let attach = [&attach[..], &["--ws", "agent-1", "--no-mount"]].concat();
        node.kleya(&bench.machine, &attach).await.exits(0);
        let setting = Self { bench, node };
        setting.store("npm", "NPM_TOKEN", MARKER).await;
        setting
    }

    pub(super) fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = self.node.command(&self.bench.machine, args);
        command.env_remove("KLEYA_SESSION_PROVIDER");
        command
    }

    pub(super) async fn kleya(&self, args: &[&str]) -> Out {
        super::super::bench::finish(self.command(args).spawn().unwrap()).await
    }

    pub(super) fn on_terminal(&self, args: &[&str]) -> OnTerminal {
        OnTerminal::start(self.command(args).into_std(), "")
    }

    /// Store a secret through a pipe.
    pub(super) async fn store(&self, name: &str, variable: &str, value: &str) {
        let (from, mut to) = std::io::pipe().unwrap();
        std::io::Write::write_all(&mut to, value.as_bytes()).unwrap();
        drop(to);
        let mut command = self.command(&["creds", "store", name, "--variable", variable]);
        command.stdin(Stdio::from(from));
        let out = super::super::bench::finish(command.spawn().unwrap()).await;
        let out = out.exits(0);
        assert!(out
            .stdout
            .starts_with(&format!("stored {name} as {variable} (")));
        assert!(!format!("{out:?}").contains(MARKER));
    }

    /// The value of a variable that a program in the Space on the Node would get.
    pub(super) async fn on_node(&self, variable: &str) -> Option<String> {
        let ask = SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: space_core::model::WorkspaceName::new("agent-1").unwrap(),
            sign_program: "/bin/false".into(),
            host_files: false,
        };
        let answer = ipc_request(self.node.space.control_socket(), &ask).await;
        let SpaceIpcResponse::ExecEnv { env, .. } = answer.unwrap() else {
            panic!("no environment");
        };
        env.get(variable).cloned()
    }

    pub(super) fn list(&self) -> PathBuf {
        let home = self.bench.machine.path(".config/kleya/creds");
        home.join("deliveries.jsonl")
    }

    pub(super) async fn status(&self, code: i32) -> serde_json::Value {
        let out = self.kleya(&["creds", "status", "--json"]).await.exits(code);
        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        json["data"].clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_secret_reaches_the_memory_of_the_node_and_nothing_else() {
    let log = Log::default();
    let writer = log.clone();
    // Fails if another test of this process was first, and then this one looks at files alone.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .try_init();
    let setting = Setting::new().await;
    let args = [&["-vv"], &SYNC[..], &["npm=NODE_AUTH_TOKEN"], &TO_NODE].concat();
    let mut sync = setting.on_terminal(&args);
    sync.wait_for(QUESTION).await;
    let shown = sync.screen();
    assert!(shown.contains("Programs on the Node can read and keep these secrets"));
    assert!(shown.contains("  npm  NODE_AUTH_TOKEN  "), "{shown}");
    let question = "Send them to node 'studio' (studio) for programs in space 'alpha', until ";
    assert!(shown.contains(question), "{shown}");
    assert!(!setting.list().exists() && setting.on_node("NODE_AUTH_TOKEN").await.is_none());
    #[cfg(target_os = "linux")]
    {
        let of = |what: &str| fs::read(format!("/proc/{}/{what}", sync.child.id()));
        assert!(!holds(&of("cmdline").unwrap(), MARKER));
        let limits = String::from_utf8(of("limits").unwrap()).unwrap();
        let core = limits.lines().find(|line| line.contains("core file size"));
        let core: Vec<_> = core.unwrap().split_whitespace().skip(4).collect();
        // The kernel gives a dump to a program such as systemd-coredump even if the limit is 0.
        assert_eq!(core, ["1", "1", "bytes"]);
    }
    sync.enter("y\n");
    let (code, stdout, screen) = sync.end().await;
    assert_eq!(code, 0, "{screen}");
    assert_eq!(stdout, "installed credentials for space 'alpha'\n");
    let got = setting.on_node("NODE_AUTH_TOKEN").await;
    assert_eq!(got.as_deref(), Some(MARKER));
    assert_eq!(setting.on_node("NPM_TOKEN").await, None);

    let status = setting.status(0).await;
    let sent = &status["deliveries"][0];
    assert_eq!(status["complete"], true);
    assert_eq!(status["secrets"][0]["approval"], serde_json::Value::Null);
    assert_eq!(sent["fingerprint"], status["secrets"][0]["fingerprint"]);
    for (field, value) in [
        ("node", "studio"),
        ("host_id", "studio"),
        ("name", "npm"),
        ("variable", "NODE_AUTH_TOKEN"),
    ] {
        assert_eq!(sent[field], value, "{sent}");
    }
    let times = (sent["copy_until"].as_u64(), sent["time"].as_u64());
    let life = times.0.unwrap() - times.1.unwrap();
    assert!((86_000..=86_400).contains(&life), "{life}");

    let text = setting.kleya(&["creds", "status"]).await.exits(0);
    let store = setting
        .bench
        .machine
        .path(".config/kleya/creds/secrets/npm.json");
    assert!(!screen.contains(MARKER) && !format!("{text:?}{status}").contains(MARKER));
    assert_eq!(
        files_with(&setting.bench.machine.path("."), MARKER),
        [store]
    );
    assert_eq!(files_with(setting.node.tmp.path(), MARKER).len(), 0);
    assert!(!holds(&log.0.lock().unwrap(), MARKER));
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_consent_nothing_is_sent_or_listed() {
    let setting = Setting::new().await;
    let args = [&SYNC[..], &["npm"], &TO_NODE].concat();
    let out = setting.kleya(&args).await.exits(10);
    let why = "was not sent to node 'studio' (studio): the Node was enrolled by hand";
    assert!(out.stderr.contains(why), "{out:?}");

    for answer in ["n\n", "\n"] {
        let mut sync = setting.on_terminal(&args);
        sync.wait_for(QUESTION).await;
        sync.enter(answer);
        assert_eq!(sync.end().await.0, 10);
    }
    let sync = setting.on_terminal(&args);
    sync.wait_for(QUESTION).await;
    sync.interrupt();
    assert_eq!(sync.end().await.0, 10);

    // Refused before anything is asked, also beside another preset.
    for (more, words) in [
        (&["--persist-s3"][..], "never goes to the bucket"),
        (
            &["--preset", "git", "--persist-s3"],
            "never goes to the bucket",
        ),
        (&["--ttl-hours", "0"], "1 to 168 hours"),
        (&["--ttl-hours", "169"], "1 to 168 hours"),
        (
            &["--preset", "docs"],
            "kleya creds store docs --variable DOCS_TOKEN",
        ),
        (&["--preset", "npm"], "both set NPM_TOKEN"),
    ] {
        let sync = setting.on_terminal(&[&args[..], more].concat());
        let (code, _, screen) = sync.end().await;
        assert_eq!(code, 2, "{more:?}: {screen}");
        assert!(screen.contains(words), "{more:?}: {screen}");
        assert!(!screen.contains("[y/N]"), "{screen}");
    }
    let bucket = setting.bench.disk.get("grants/current.sealed").await;
    assert!(bucket.unwrap().is_none());
    assert!(!setting.list().exists());
    assert_eq!(setting.on_node("NPM_TOKEN").await, None);
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_that_was_asked_about_gets_the_secret_or_nobody() {
    let setting = Setting::new().await;
    let args = [&SYNC[..], &["npm"], &TO_NODE].concat();
    let bindings = setting.bench.machine.bindings();
    let asked = bindings.read_by_id("studio").unwrap().unwrap();
    let mut again = asked.clone();
    again.nonce = kleya_core::Blake3Digest::new("7".repeat(64)).unwrap();
    let mut elsewhere = asked.clone();
    elsewhere.node_endpoint = Some(asked.controller.clone());
    let mut revoked = asked.clone();
    revoked.state = HostBindingState::Revoked;
    for changed in [Some(again), Some(elsewhere), None, Some(revoked)] {
        let mut sync = setting.on_terminal(&args);
        sync.wait_for(QUESTION).await;
        bindings.remove("studio").unwrap();
        if let Some(changed) = &changed {
            bindings.save(changed, None).unwrap();
        }
        sync.enter("y\n");
        let (code, _, screen) = sync.end().await;
        assert_eq!(code, 2, "{changed:?}: {screen}");
        assert!(screen.contains("nothing was sent"), "{screen}");
        assert!(!setting.list().exists());
        assert_eq!(setting.on_node("NPM_TOKEN").await, None);
        bindings.remove("studio").unwrap();
        bindings.save(&asked, None).unwrap();
    }

    // Another machine gets the name while the question waits.
    bindings.save(&asked, Some("dev")).unwrap();
    let mut other = asked.clone();
    other.host_id = "other".into();
    let args = [&SYNC[..], &["npm", "--node", "dev"]].concat();
    let mut sync = setting.on_terminal(&args);
    sync.wait_for("node 'dev' (studio)").await;
    sync.wait_for(QUESTION).await;
    bindings.save(&other, Some("dev")).unwrap();
    sync.enter("y\n");
    let (code, _, screen) = sync.end().await;
    assert_eq!(code, 0, "{screen}");
    assert_eq!(setting.on_node("NPM_TOKEN").await.as_deref(), Some(MARKER));
    let status = setting.status(0).await;
    assert_eq!(status["deliveries"][0]["host_id"], "studio");
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delivery_that_cannot_be_listed_does_not_happen() {
    let setting = Setting::new().await;
    let args = [&SYNC[..], &["npm"], &TO_NODE].concat();
    let list = setting.list();
    fs::write(&list, "").unwrap();
    fs::set_permissions(&list, fs::Permissions::from_mode(0o644)).unwrap();
    let mut sync = setting.on_terminal(&args);
    sync.wait_for(QUESTION).await;
    sync.enter("y\n");
    let (code, _, screen) = sync.end().await;
    assert_eq!(code, 2, "{screen}");
    assert_eq!(setting.on_node("NPM_TOKEN").await, None);

    // The command that it prints helps, as it is.
    let command = screen.split("run: ").nth(1).unwrap().trim();
    assert!(command.starts_with("mv -n "), "{command}");
    let mut shell = std::process::Command::new("sh");
    shell
        .args(["-c", command])
        .env("HOME", setting.bench.machine.path("."));
    assert!(shell.status().unwrap().success());
    let mut sync = setting.on_terminal(&args);
    sync.wait_for(QUESTION).await;
    sync.enter("y\n");
    assert_eq!(sync.end().await.0, 0);
    let status = setting.status(2).await;
    assert_eq!(status["complete"], false);
    assert_eq!(status["deliveries"].as_array().unwrap().len(), 1);

    // A failure after the entry keeps it.
    let mut unreachable = setting.command(&args);
    unreachable.env("KLEYA_PEER_DIRECT_ADDRS", "127.0.0.1:9");
    setting.node.space.shutdown().await.unwrap();
    let mut sync = OnTerminal::start(unreachable.into_std(), "");
    sync.wait_for(QUESTION).await;
    let before = fs::read(&list).unwrap();
    sync.enter("y\n");
    let (code, _, screen) = sync.end().await;
    assert_ne!(code, 0, "{screen}");
    assert!(fs::read(&list).unwrap().len() > before.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_revocations_name_what_the_node_got() {
    let setting = Setting::new().await;
    let args = [&SYNC[..], &["npm"], &TO_NODE].concat();
    let mut sync = setting.on_terminal(&args);
    sync.wait_for(QUESTION).await;
    sync.enter("y\n");
    assert_eq!(sync.end().await.0, 0);
    // The secret does not have to be stored any more.
    setting.kleya(&["creds", "remove", "npm"]).await.exits(0);
    let line = fs::read_to_string(setting.list()).unwrap();
    assert!(!line.contains(MARKER));

    let revoke = ["space", "revoke", "alpha", "--node", "studio", "--yes"];
    let out = setting.kleya(&revoke).await;
    let named = "node 'studio' got stored secrets and can use each until its issuer ends it: npm \
                 (NPM_TOKEN, ";
    assert!(out.stderr.contains(named), "{out:?}");
    assert!(!out.stderr.contains("not complete"), "{out:?}");

    fs::write(setting.list(), format!("{line}half a li")).unwrap();
    let out = setting.kleya(&["node", "revoke", "studio"]).await;
    assert!(out.stderr.contains(named), "{out:?}");
    assert!(
        out.stderr.contains("lines that cannot be read: 3"),
        "{out:?}"
    );
    assert!(out
        .stderr
        .contains("the list of deliveries is not complete"));
    setting.node.end().await;
}

/// Longest time from an interrupt to the end of the command, on a machine with much to do.
pub(super) const INTERRUPT_MAX: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_ends_the_wait_for_a_provider_and_its_programs() {
    let setting = Setting::new().await;
    let program = setting.node.tmp.path().join("provider");
    let begun = setting.node.tmp.path().join("begun");
    let args = [&SYNC[..], &["docs"], &TO_NODE].concat();
    for silent_at in ["describe", "issue"] {
        // The program that it waits for has to end as well.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = {silent_at} ]; then\n  sleep 60 & echo $! > '{0}.new'\n  \
             mv '{0}.new' '{0}'\n  wait\nfi\necho '{{\"identity\":\"alice\",\"verified\":true}}'\n",
            begun.display()
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = setting.command(&args);
        command.env("KLEYA_SESSION_PROVIDER", &program);
        let mut sync = OnTerminal::start(command.into_std(), "");
        if silent_at == "issue" {
            sync.wait_for("[y/N] ").await;
            sync.enter("y\n");
        }
        wait_until(|| begun.exists()).await;
        let interrupted = Instant::now();
        sync.interrupt();
        let (code, stdout, screen) = sync.end().await;
        assert_eq!((code, stdout.as_str()), (10, ""), "{silent_at}: {screen}");
        assert!(!screen.contains("--yes"), "it has no such option: {screen}");
        assert!(interrupted.elapsed() < INTERRUPT_MAX, "{screen}");
        let sleeper = fs::read_to_string(&begun).unwrap();
        let sleeper = Path::new("/proc").join(sleeper.trim()).join("cmdline");
        // Empty for one that has ended and that nobody has asked about yet.
        wait_until(|| fs::read(&sleeper).unwrap_or_default().is_empty()).await;
        fs::remove_file(&begun).unwrap();
    }
    assert!(!setting.list().exists());
    setting.node.end().await;
}

pub(super) async fn wait_until(is_so: impl Fn() -> bool) {
    let begun = Instant::now();
    while !is_so() {
        assert!(begun.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_ends_the_wait_for_the_local_daemon() {
    let setting = Setting::new().await;
    // It takes the request and says nothing.
    let caps = setting.bench.machine.path("run/caps/spaces");
    fs::create_dir_all(&caps).unwrap();
    for dir in [caps.parent().unwrap(), &caps] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = caps.join("alpha.sock");
    let daemon = tokio::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let send = [&SYNC[..], &["npm"]].concat();
    for args in [&send[..], &["space", "creds", "revoke", "alpha"]] {
        let is_sync = args.contains(&"sync");
        let mut command = setting.on_terminal(args);
        if is_sync {
            command.wait_for(QUESTION).await;
            command.enter("y\n");
        }
        let accepted = tokio::time::timeout(PATIENCE, daemon.accept()).await;
        let (mut stream, _) = accepted.unwrap().unwrap();
        let mut byte = [0];
        let read = tokio::io::AsyncReadExt::read_exact(&mut stream, &mut byte);
        read.await.unwrap();
        let interrupted = Instant::now();
        command.interrupt();
        let (code, stdout, screen) = command.end().await;
        assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
        assert!(!screen.contains("--yes"), "it has no such option: {screen}");
        assert!(interrupted.elapsed() < INTERRUPT_MAX, "{screen}");
        let advice = "this machine can have got the credentials. To wipe them there: kleya space \
                      creds revoke alpha";
        assert_eq!(screen.contains(advice), is_sync, "{screen}");
    }
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_ends_the_wait_for_the_root_key() {
    let setting = Setting::new().await;
    let machine = &setting.bench.machine;
    let path = machine.path("spaces/alpha.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["key_store"] = "op".into();
    config["key_selector"] = "op://vault/item/field".into();
    fs::write(&path, config.to_string()).unwrap();
    // 1Password waits for its user.
    let (tools, begun) = (machine.path("tools"), machine.path("begun"));
    fs::create_dir(&tools).unwrap();
    let script = format!("#!/bin/sh\n: > '{}'\nexec sleep 20\n", begun.display());
    fs::write(tools.join("op"), script).unwrap();
    fs::set_permissions(tools.join("op"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = setting.command(&[&SYNC[..], &["npm"], &TO_NODE].concat());
    let others = std::env::var("PATH").unwrap();
    command.env("PATH", format!("{}:{others}", tools.display()));
    let sync = OnTerminal::start(command.into_std(), "");
    wait_until(|| begun.exists()).await;
    let interrupted = Instant::now();
    sync.interrupt();
    let (code, stdout, screen) = sync.end().await;
    assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
    assert!(!screen.contains("--yes"), "it has no such option: {screen}");
    assert!(interrupted.elapsed() < INTERRUPT_MAX, "{screen}");
    assert!(!setting.list().exists());
    setting.node.end().await;
}

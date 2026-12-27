//! `kleyad supervise` without root: the binary runs shell scripts as its units.
//!
//! What needs root, a process namespace or a container is in `tests/container/`.
#![allow(missing_docs, clippy::unwrap_used)] // The helpers of the tests unwrap as the tests do.

use kleya_core::CapabilityName;
use kleya_daemon::units::{SupervisedUnitController, UnitController as _};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::{fs::PermissionsExt as _, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(30);

/// A supervisor with its files in a directory of its own.
struct Host {
    dir: tempfile::TempDir,
    units: Vec<Value>,
    supervisor: Option<Child>,
}

impl Host {
    fn new() -> Self {
        // The path of a socket is short.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            units: Vec::new(),
            supervisor: None,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Add a unit that runs `script` in the directory of the host. `$1` is the instance.
    fn unit(&mut self, name: &str, script: &str, stop_seconds: u64) -> &mut Value {
        let script = format!("cd {}\n{script}", self.dir.path().display());
        self.units.push(json!({
            "name": name, "argv": ["/bin/sh", "-c", script, "sh"], "restart": "on-failure",
            "stop_seconds": stop_seconds, "output": "log",
        }));
        self.units.last_mut().unwrap()
    }

    fn hook(&self, name: &str, script: &str) -> String {
        let path = self.path(name);
        let text = format!("#!/bin/sh\ncd {}\n{script}\n", self.dir.path().display());
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    fn write_config(&self) {
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid());
        let user = user.unwrap().unwrap().name;
        let config = json!({"version": 1, "user": user, "units": self.units});
        fs::write(self.path("supervise.json"), config.to_string()).unwrap();
        let mode = fs::Permissions::from_mode(0o644);
        fs::set_permissions(self.path("supervise.json"), mode).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleyad"));
        command.arg("supervise");
        for (flag, name) in [
            ("--config", "supervise.json"),
            ("--socket-dir", "socket"),
            ("--run-dir", "run"),
            ("--log-dir", "log"),
        ] {
            command.arg(flag).arg(self.path(name));
        }
        // A variable that no unit may see.
        command
            .env("KLEYA_TEST_MARK", "mark")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        command
    }

    fn start(&mut self) {
        self.write_config();
        let log = fs::File::create(self.path("container.log")).unwrap();
        let mut command = self.command();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        self.supervisor = Some(command.spawn().unwrap());
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Wait until `done`, and show what the supervisor said if that does not come.
    fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let begun = Instant::now();
        while !done(self) {
            let said = self.read("container.log");
            assert!(begun.elapsed() < PATIENCE, "{what}\n{said}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn until_text(&self, file: &str, text: &str) {
        let what = format!("no {text:?} in {file}");
        self.until(&what, |host| host.read(file).contains(text));
    }

    /// Send a signal and wait for the end. Returns whether that was in order, and how long it took.
    fn stop(&mut self, signal: Signal) -> (bool, Duration) {
        let begun = Instant::now();
        let mut supervisor = self.supervisor.take().unwrap();
        let pid = Pid::from_raw(supervisor.id().try_into().unwrap()).unwrap();
        kill_process(pid, signal).unwrap();
        let status = supervisor.wait().unwrap();
        (status.success(), begun.elapsed())
    }

    fn send(&self, line: &[u8]) -> String {
        let mut stream = UnixStream::connect(self.path("socket/supervise.sock")).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        // The supervisor may close the connection before it has read everything.
        let _ = stream.write_all(line);
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    fn ask(&self, action: &str, unit: &str, instance: Option<&str>) -> String {
        let mut request = json!({"version": 1, "action": action, "unit": unit});
        if let Some(instance) = instance {
            request["instance"] = json!(instance);
        }
        let reply: Value =
            serde_json::from_str(&self.send(format!("{request}\n").as_bytes())).unwrap();
        reply["state"].as_str().unwrap().to_owned()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.supervisor.is_some() {
            self.stop(Signal::TERM);
        }
    }
}

/// A daemon that notes its start and its end in the file `order`.
fn daemon(name: &str) -> String {
    format!(
        "trap 'echo end-{name} >>order; exit 0' TERM; echo start-{name} >>order\n\
         while :; do sleep 0.05; done"
    )
}

#[test]
fn units_start_in_order_and_stop_in_the_opposite_one() {
    let mut host = Host::new();
    for name in ["kleyad", "kleya-noded", "kleya-attest"] {
        host.unit(name, &daemon(name), 10);
        // The next one starts when this process exists, and not when its script has run.
        let pause = "sleep 0.3";
        let hook = host.hook("pause", pause);
        host.units.last_mut().unwrap()["pre_start"] = json!(hook);
    }
    for (signal, round) in [(Signal::TERM, 1), (Signal::HUP, 2)] {
        host.start();
        host.until("three starts", |h| {
            h.read("order").matches("start").count() == 3 * round
        });
        let (in_order, took) = host.stop(signal);
        assert!(in_order && took < Duration::from_secs(5), "{took:?}");
    }
    let once = "start-kleyad\nstart-kleya-noded\nstart-kleya-attest\n\
                end-kleya-attest\nend-kleya-noded\nend-kleyad\n";
    assert_eq!(host.read("order"), once.repeat(2));
    let said = host.read("container.log");
    for part in [
        "supervises 3 units",
        "stopping all units",
        "all units have ended",
    ] {
        assert!(said.contains(part), "{said}");
    }
}

#[test]
fn units_get_a_small_environment_and_their_output_a_file() {
    let mut host = Host::new();
    host.unit("kleyad", "env; pwd; echo wrong >&2; exec sleep 60", 1)["environment"] =
        json!({"MALLOC_ARENA_MAX": "4"});
    host.unit("kleya-attest", "echo to-the-container; exec sleep 60", 1)["output"] =
        json!("inherit");
    host.start();
    host.until_text("log/kleyad.log", "wrong");
    host.until_text("container.log", "to-the-container");
    let log = host.read("log/kleyad.log");
    for part in [
        "HOME=/",
        "USER=",
        "PATH=/usr/local/sbin:",
        "MALLOC_ARENA_MAX=4\n",
    ] {
        assert!(log.contains(part), "{log}");
    }
    assert!(!log.contains("KLEYA_TEST_MARK"), "{log}");
    assert!(!host.read("container.log").contains("wrong"));
    assert!(!host.path("log/kleya-attest.log").exists());
    let mode = |name: &str| fs::metadata(host.path(name)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("log/kleyad.log"), 0o640);
    assert_eq!(mode("socket/supervise.sock"), 0o600);
    assert_eq!((mode("run"), mode("socket")), (0o700, 0o755));
}

#[test]
fn a_unit_that_fails_starts_again_and_the_container_hears_of_it() {
    let mut host = Host::new();
    host.unit(
        "kleyad",
        "echo x >>starts; [ -e good ] || exit 3; exec sleep 60",
        1,
    );
    host.unit("kleya-noded", "echo x >>once; kill -9 $$", 1)["restart"] = json!("never");
    host.unit("kleya-attest", "echo x >>clean; exit 0", 1);
    host.start();
    host.until_text(
        "container.log",
        "kleyad has failed after 0 s: it ended with exit status: 3",
    );
    host.until_text(
        "container.log",
        "kleya-noded has failed after 0 s: it ended with signal: 9",
    );
    host.until_text("container.log", "kleya-attest has ended and stays so");
    let failed = Instant::now();
    assert_eq!(host.ask("state", "kleyad", None), "waiting");
    assert_eq!(host.ask("state", "kleya-noded", None), "stopped");
    fs::write(host.path("good"), "").unwrap();
    host.until("a second start", |h| h.read("starts").lines().count() == 2);
    let paused = failed.elapsed();
    assert!(
        paused > Duration::from_secs(4) && paused < Duration::from_secs(7),
        "{paused:?}"
    );
    assert_eq!(host.ask("state", "kleyad", None), "running");
    assert_eq!(
        (host.read("once"), host.read("clean")),
        ("x\n".into(), "x\n".into())
    );
    host.until_text(
        "log/kleyad.log",
        "exit status: 3 after 0 s; it starts again in 5 s",
    );
    let said = host.read("container.log");
    assert!(
        said.contains("in a row: 1; it starts again in 5 s; its log is /"),
        "{said}"
    );
}

#[test]
fn a_unit_that_does_not_stop_is_killed_with_what_it_has_started() {
    let mut host = Host::new();
    let stubborn = "trap '' TERM; sleep 61 & echo $! >child; echo $$ >own; wait; sleep 60";
    host.unit("kleyad", stubborn, 2);
    host.unit(
        "kleya-attest",
        "trap 'echo asked >>order' TERM; echo >up; sleep 60; sleep 60",
        0,
    );
    host.start();
    host.until("both", |h| {
        !h.read("own").is_empty() && h.path("up").exists()
    });
    let (in_order, took) = host.stop(Signal::INT);
    assert!(in_order);
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(4),
        "{took:?}"
    );
    assert_eq!(host.read("order"), "");
    for process in ["own", "child"] {
        let id = host.read(process).trim().to_owned();
        let gone = || {
            let shown = Command::new("ps")
                .args(["-o", "stat=", "-p", &id])
                .output()
                .unwrap();
            let state = String::from_utf8(shown.stdout).unwrap();
            state.is_empty() || state.starts_with('Z')
        };
        host.until("the end of the group", |_| gone());
    }
    assert!(host
        .read("container.log")
        .contains("kleyad is killed: it did not stop within 2 s"));
}

/// As for a Space that stores its last edits, while `kleyad` keeps the connection to its peers.
#[test]
fn instances_stop_together_after_the_programs_and_before_kleyad() {
    let mut host = Host::new();
    host.unit("kleyad", &daemon("kleyad"), 10);
    let space = "trap 'sleep 2; echo stored-$1 >>order; exit 0' TERM; echo up >>spaces\n\
                 while :; do sleep 0.05; done";
    let space = host.unit("kleya-spaced", space, 90);
    space["argv"].as_array_mut().unwrap().push(json!("%i"));
    host.unit("kleya-noded", &daemon("noded"), 10);
    host.start();
    host.until("the start", |h| {
        h.read("order").matches("start").count() == 2
    });
    assert_eq!(host.ask("state", "kleya-spaced", Some("a")), "stopped");
    for name in ["a", "b", "c"] {
        assert_eq!(host.ask("restart", "kleya-spaced", Some(name)), "running");
        assert_eq!(host.ask("state", "kleya-spaced", Some(name)), "running");
    }
    host.until("three Spaces", |h| h.read("spaces").lines().count() == 3);
    // Each needs its own name, and nothing else has one.
    assert_eq!(host.ask("restart", "kleya-spaced", None), "unknown-unit");
    assert_eq!(
        host.ask("restart", "kleya-noded", Some("a")),
        "unknown-unit"
    );
    let (in_order, took) = host.stop(Signal::TERM);
    assert!(in_order && took < Duration::from_secs(5), "{took:?}");
    let order = host.read("order");
    let mut ends: Vec<_> = order.lines().skip(2).collect();
    ends[1..4].sort_unstable();
    assert_eq!(
        ends,
        [
            "end-noded",
            "stored-a",
            "stored-b",
            "stored-c",
            "end-kleyad"
        ]
    );
    assert!(host.path("log/kleya-spaced@a.log").exists());
}

#[test]
fn hooks_run_around_a_unit_and_decide_whether_it_has_failed() {
    let mut host = Host::new();
    let before = host.hook("before", "echo before >>order; [ ! -e refuse ]");
    let after = host.hook(
        "after",
        "echo after >>order; [ ! -e pending ] || { rm pending; exit 1; }",
    );
    let unit = host.unit(
        "kleyad",
        "echo run >>order; [ -e pending ] || exec sleep 60",
        1,
    );
    unit["pre_start"] = json!(before);
    unit["post_stop"] = json!(after);
    fs::write(host.path("pending"), "").unwrap();
    host.start();
    // It ended with status 0, but the hook says that this was a failure.
    host.until("two starts", |h| {
        h.read("order").matches("run").count() == 2
    });
    assert_eq!(host.read("order"), "before\nrun\nafter\nbefore\nrun\n");
    assert!(host
        .read("container.log")
        .contains("/after ended with exit status: 1"));
    fs::write(host.path("refuse"), "").unwrap();
    assert_eq!(host.ask("restart", "kleyad", None), "failed");
    assert_eq!(host.ask("state", "kleyad", None), "waiting");
    fs::remove_file(host.path("refuse")).unwrap();
    assert_eq!(host.ask("restart", "kleyad", None), "running");
}

#[test]
fn a_request_that_is_not_valid_closes_its_connection_and_nothing_else() {
    let mut host = Host::new();
    host.unit("kleyad", "echo x >>starts; exec sleep 60", 1);
    host.start();
    host.until("the start", |h| !h.read("starts").is_empty());
    let valid = r#"{"version":1,"action":"state","unit":"kleyad"}"#;
    let of_length = |length: usize| format!("{valid}{}\n", " ".repeat(length - valid.len() - 1));
    for (length, answered) in [
        (1_023, true),
        (1_024, true),
        (1_025, false),
        (100_000, false),
    ] {
        let reply = host.send(of_length(length).as_bytes());
        assert_eq!(!reply.is_empty(), answered, "{length}");
    }
    for line in [
        "\n",
        "restart kleyad\n",
        "{\"version\":1,\"action\":\"stop\",\"unit\":\"kleyad\"}\n",
        "{\"version\":1,\"action\":\"restart\",\"unit\":\"sshd\"}\n",
        "{\"version\":1,\"action\":\"restart\",\"unit\":\"kleyad\",\"argv\":[\"/bin/sh\"]}\n",
    ] {
        assert_eq!(host.send(line.as_bytes()), "", "{line}");
    }
    assert_eq!(host.ask("restart", "kleya-other", None), "unknown-unit");
    // One that says nothing is closed after five seconds, and holds nobody up meanwhile.
    let begun = Instant::now();
    let mut silent = UnixStream::connect(host.path("socket/supervise.sock")).unwrap();
    assert_eq!(host.ask("state", "kleyad", None), "running");
    assert!(begun.elapsed() < Duration::from_secs(4));
    let _ = silent.read_to_end(&mut Vec::new());
    let closed = begun.elapsed();
    assert!(
        closed > Duration::from_secs(4) && closed < Duration::from_secs(8),
        "{closed:?}"
    );
    assert_eq!(host.read("starts"), "x\n");
}

#[tokio::test]
async fn kleyad_controls_the_units_through_the_socket() {
    let mut host = Host::new();
    host.unit("kleya-noded", "echo x >>starts; exec sleep 60", 1);
    let space = "[ $1 != broken ] || exec /no/such/program; exec sleep 60";
    let space = host.unit("kleya-spaced", space, 1);
    space["argv"].as_array_mut().unwrap().push(json!("%i"));
    host.start();
    host.until("the start", |h| !h.read("starts").is_empty());
    let units = SupervisedUnitController {
        socket: host.path("socket/supervise.sock"),
    };
    let nodes = CapabilityName::new("nodes").unwrap();
    let spaces = CapabilityName::new("spaces").unwrap();
    units.enable(&nodes, "default").await.unwrap();
    assert_eq!(host.read("starts"), "x\n", "what runs is left alone");
    units.restart(&nodes, "default").await.unwrap();
    host.until("a restart", |h| h.read("starts") == "x\nx\n");
    assert!(units.is_running(&nodes, "default").await.unwrap());
    assert!(!units.is_running(&spaces, "work").await.unwrap());
    units.enable(&spaces, "work").await.unwrap();
    assert!(units.is_running(&spaces, "work").await.unwrap());

    let refused = units
        .disable(&nodes, "default")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("cannot stop kleya-noded: this Node has no systemd"),
        "{refused}"
    );
    let other = CapabilityName::new("other").unwrap();
    let unknown = units
        .restart(&other, "default")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        unknown.contains("there is no unit kleya-otherd on that host"),
        "{unknown}"
    );
    host.stop(Signal::TERM);
    let gone = units
        .is_running(&nodes, "default")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        gone.contains("kleyad supervise gives no answer about kleya-noded"),
        "{gone}"
    );
}

#[tokio::test]
async fn a_program_that_cannot_be_started_is_a_failed_restart() {
    let mut host = Host::new();
    host.unit("kleya-noded", "", 1)["argv"] = json!([host.dir.path().join("absent")]);
    host.start();
    host.until_text("container.log", "absent cannot be started in ");
    let units = SupervisedUnitController {
        socket: host.path("socket/supervise.sock"),
    };
    let nodes = CapabilityName::new("nodes").unwrap();
    let failed = units
        .restart(&nodes, "default")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        failed.contains("/var/log/kleya/kleya-noded.log, says why"),
        "{failed}"
    );
    assert!(!units.is_running(&nodes, "default").await.unwrap());
    // A pushed binary puts the program in its place.
    host.hook("absent", "exec sleep 60");
    units.restart(&nodes, "default").await.unwrap();
}

#[test]
fn a_configuration_that_cannot_be_trusted_starts_nothing() {
    let mut host = Host::new();
    host.unit("kleyad", "echo x >>starts", 1);
    let refused = |host: &Host| {
        let ended = host.command().output().unwrap();
        assert!(!ended.status.success() && !host.path("starts").exists());
        String::from_utf8(ended.stderr).unwrap()
    };
    host.write_config();
    let set = |name: &Path, mode| {
        fs::set_permissions(name, fs::Permissions::from_mode(mode)).unwrap();
    };
    set(&host.path("supervise.json"), 0o666);
    assert!(refused(&host).contains("supervise.json must belong to"));
    set(&host.path("supervise.json"), 0o644);
    set(host.dir.path(), 0o777);
    assert!(refused(&host).contains("must belong to"));
    set(host.dir.path(), 0o755);
    let text = host
        .read("supervise.json")
        .replace("\"stop_seconds\":1", "\"stop_seconds\":91");
    fs::write(host.path("supervise.json"), text).unwrap();
    assert!(refused(&host).contains("stop_seconds of kleyad is more than 90"));
    let text = host.read("supervise.json");
    let config: Value = serde_json::from_str(&text).unwrap();
    let root = text.replace(config["user"].as_str().unwrap(), "root");
    fs::write(host.path("supervise.json"), root.replace(":91", ":1")).unwrap();
    assert!(refused(&host).contains("the units would run as root"));
}

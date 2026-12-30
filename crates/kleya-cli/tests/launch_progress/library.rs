//! `--library`, `--no-library` and `default_library` with a scripted Node.

use super::*;
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::{fs::Permissions, os::unix::fs::PermissionsExt as _, process::Command};

const STAGE: &str = "attaching the Library 'team'";
const LEFT_OUT: &str =
    "the Node does not have the Library 'team'. Once it is paired and ready, run:";
const GO_ON: &str =
    "the Node keeps running, and nothing after this step was done. To go on, run again:";

/// Write the Library `team` below `home`.
pub fn write_library(home: &std::path::Path, manifest: &str) {
    let root = home.join(".config/kleya/libraries/team");
    fs::create_dir_all(&root).unwrap();
    let text = format!("version = 1\nname = \"team\"\nharnesses = [\"codex\"]\n{manifest}");
    fs::write(root.join("library.toml"), text).unwrap();
    for (path, mode) in [("", 0o700), ("library.toml", 0o600)] {
        fs::set_permissions(root.join(path), Permissions::from_mode(mode)).unwrap();
    }
}

pub const SERVER: &str =
    "[mcp.local]\ncommand = \"serve\"\nenv = { A_KEY = { credential = \"docs\" } }\n";

fn report(digest: Option<&Blake3Digest>, outcome: &str) -> serde_json::Value {
    json!({
        "name": digest.map(|_| "team"), "digest": digest, "outcome": outcome, "stale": false,
        "items": [], "items_total": 0, "missing_commands": [], "credentials_needed": [],
        "credentials_expire": null, "loose_files": [],
    })
}

fn frame(report: serde_json::Value) -> NodeFrame {
    let report = serde_json::from_value(report).unwrap();
    NodeFrame::Library { report }
}

pub fn takes_it(digest: &Blake3Digest) -> NodeFrame {
    frame(report(Some(digest), "changed"))
}

pub fn refuses_it(_: &Blake3Digest) -> NodeFrame {
    let mut report = report(None, "refused");
    let item = ".codex/config.toml#mcp_servers.local";
    report["items"] = json!([{"item": item, "state": "conflict", "cause": "exists"}]);
    report["items_total"] = 3.into();
    frame(report)
}

/// An operator with the Library `team`, a job, machine settings, and the scripted Node.
struct Desk {
    host: Host,
    script: Arc<Mutex<Script>>,
    job: String,
    machine: String,
    _serving: AbortOnDrop,
}

struct Ended {
    code: Option<i32>,
    stdout: String,
    lines: Vec<String>,
}

impl Ended {
    fn has(&self, line: &str) -> bool {
        self.lines.iter().any(|shown| shown == line)
    }

    fn contains(&self, text: &str) -> bool {
        self.lines.iter().any(|line| line.contains(text))
    }
}

impl Desk {
    fn new(library_says: fn(&Blake3Digest) -> NodeFrame) -> Self {
        let mut script = Script::new([NodeFrame::ready()]);
        (script.configures, script.library_says) = (true, Some(library_says));
        let host = Host::new();
        provide_new_node(&host, "");
        write_library(host.tmp.path(), SERVER);
        let write = |name: &str, text: &str| {
            let path = host.tmp.path().join(name);
            fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let script = Arc::new(Mutex::new(script));
        // Once for all launches of a test: a listener that ends removes the socket at its path,
        // also if that is already the one of its successor.
        let stdout = host.tmp.path().join("stdout");
        let serving = serve(&host, Arc::clone(&script), stdout);
        Self {
            job: write("job.json", r#"{"version":1,"commands":[["true"]]}"#),
            machine: write("machine.json", r#"{"version":1,"env":{"A":"b"}}"#),
            host,
            script,
            _serving: AbortOnDrop(tokio::spawn(serving)),
        }
    }

    fn with_default(self) -> Self {
        let path = self.config();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("default_library = \"team\"\n{text}")).unwrap();
        self
    }

    fn config(&self) -> PathBuf {
        self.host.tmp.path().join("config.toml")
    }

    /// The line that says why the default is used.
    fn announced(&self) -> String {
        format!(
            "using the Library 'team', which is default_library in {}; --no-library leaves it out",
            self.config().display()
        )
    }

    /// The line with this command. Without the configuration, it would look for another `kleyad`,
    /// and for other settings of the provider and sources of `--preset`.
    fn command(&self, command: &str) -> String {
        format!("  kleya --config {} {command}", self.config().display())
    }

    fn attach(&self) -> String {
        self.command("library attach team --node new")
    }

    /// Check that `run` ended with this hint, and with these commands and nothing else.
    #[track_caller]
    fn assert_left_out(run: &Ended, commands: &[String]) {
        let at = run.lines.iter().position(|line| line == LEFT_OUT);
        let at = at.unwrap_or_else(|| panic!("{:?}", run.lines));
        let named: Vec<_> = run.lines[at + 1..]
            .iter()
            .take_while(|line| line.starts_with("  "))
            .collect();
        assert_eq!(named, commands.iter().collect::<Vec<_>>());
        assert_eq!(run.lines.iter().filter(|line| *line == LEFT_OUT).count(), 1);
    }

    fn provider_called(&self) -> bool {
        self.host.tmp.path().join("called").exists()
    }

    fn state(&self) -> Option<HostBindingState> {
        let store = BindingStore::open_at(self.host.tmp.path().join("bindings")).unwrap();
        store.resolve("new").unwrap().map(|binding| binding.state)
    }

    fn kinds(&self) -> Vec<String> {
        let requests = &self.script.lock().unwrap().requests;
        let kind = |request: &NodeRequest| {
            let request = serde_json::to_value(request).unwrap();
            request["kind"].as_str().unwrap().to_owned()
        };
        requests.iter().map(kind).collect()
    }

    /// Launch the Node `new`. Interrupt the command as soon as `is_time` says so.
    async fn launch_until(&self, flags: &[&str], is_time: impl Fn(&Self, &str) -> bool) -> Ended {
        let file = |name: &str| self.host.tmp.path().join(name);
        let (stdout, stderr) = (file("stdout"), file("stderr"));
        let args = [&["--provider", "mock", "launch", "--name", "new"], flags].concat();
        let mut command: Command = self.host.command(&args);
        command.stdout(fs::File::create(&stdout).unwrap());
        command.stderr(fs::File::create(&stderr).unwrap());
        let mut child = command.spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
        let (began, mut is_told) = (Instant::now(), false);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            let shown = fs::read_to_string(&stderr).unwrap();
            if !is_told && is_time(self, &shown) {
                kill(pid, Signal::SIGINT).unwrap();
                is_told = true;
            }
            if began.elapsed() > SOON {
                child.kill().unwrap();
                panic!("the launch does not end: {shown}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let shown = fs::read_to_string(&stderr).unwrap();
        assert_safe(&shown);
        Ended {
            code: status.code(),
            stdout: fs::read_to_string(&stdout).unwrap(),
            lines: stages(&shown),
        }
    }

    async fn launch(&self, flags: &[&str]) -> Ended {
        self.launch_until(flags, |_, _| false).await
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_comes_after_the_machine_settings_and_before_the_job() {
    let desk = Desk::new(|digest| {
        let mut report = report(Some(digest), "changed");
        report["missing_commands"] = json!(["local"]);
        report["credentials_needed"] = json!(["KLEYA_MCP_LOCAL__A_KEY"]);
        frame(report)
    });
    let work = ["--machine", &desk.machine, "--remote-job", &desk.job];
    let run = desk
        .launch(&[&["--library", "team"], &work[..]].concat())
        .await;
    // What the servers lack is a warning. stdout is what scripts expect.
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    let connect = format!("connect with:{}\n", &desk.command("connect new")[1..]);
    assert_eq!(run.stdout, format!("{READY}{connect}"));
    assert_eq!(desk.kinds(), ["configure", "library-attach", "apply"]);
    let sync = format!(
        "servers of node 'new' start without 1 credential; to send them, run: {}",
        desk.command("library creds sync team --node new")
            .trim_start()
    );
    let expected = [
        LAUNCHED,
        RUNNING,
        PAIRED,
        "applying machine settings",
        STAGE,
        "the command of the server 'local' is not on the Node, so no harness can start it",
        &sync,
        "running the job",
    ];
    assert_eq!(run.lines, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_default_library_is_named_with_its_reason_and_can_be_left_out() {
    let desk = Desk::new(takes_it).with_default();
    let run = desk.launch(&[]).await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    assert_eq!(run.lines[0], desk.announced());
    assert!(run.has(STAGE) && !run.has(LEFT_OUT), "{:?}", run.lines);
    assert_eq!(desk.kinds(), ["library-attach"]);

    let desk = Desk::new(takes_it).with_default();
    let run = desk.launch(&["--no-library"]).await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    assert!(!run.contains("Library"), "{:?}", run.lines);
    assert_eq!(desk.kinds(), [""; 0]);

    // The one that is named replaces it, also one with the same name at another path.
    let desk = Desk::new(takes_it).with_default();
    let own = desk.host.tmp.path().join("own one");
    let libraries = desk.host.tmp.path().join(".config/kleya/libraries");
    fs::rename(libraries.join("team"), &own).unwrap();
    let run = desk.launch(&["--library", own.to_str().unwrap()]).await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    assert!(!run.contains("default_library"), "{:?}", run.lines);
    assert_eq!(desk.kinds(), ["library-attach"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_launched_with_a_library_that_cannot_be_attached() {
    let moved = r#"{"version":1,"env":{"CODEX_HOME":"/x"}}"#;
    for dry_run in [&[][..], &["--dry-run"]] {
        for is_default in [false, true] {
            let desk = || {
                let desk = Desk::new(takes_it);
                if is_default {
                    desk.with_default()
                } else {
                    desk
                }
            };
            let named = if is_default {
                &[][..]
            } else {
                &["--library", "team"]
            };
            let flags = [named, dry_run].concat();

            let absent = desk();
            let libraries = absent.host.tmp.path().join(".config/kleya/libraries");
            fs::remove_dir_all(libraries).unwrap();
            let invalid = desk();
            write_library(invalid.host.tmp.path(), "[mcp.local]\ncommand = \"npx\"\n");
            let conflicting = desk();
            fs::write(&conflicting.machine, moved).unwrap();
            let with_machine = ["--machine", &conflicting.machine];
            for (desk, more, reason) in [
                (&absent, &[][..], "there is no Library at"),
                (&invalid, &[], "local"),
                (
                    &conflicting,
                    &with_machine,
                    "exclude each other: CODEX_HOME.",
                ),
            ] {
                let run = desk.launch(&[&flags[..], more].concat()).await;
                assert_eq!(run.code, Some(2), "{:?}", run.lines);
                assert!(run.contains(reason), "{:?}", run.lines);
                assert_eq!(run.has(&desk.announced()), is_default, "{:?}", run.lines);
                // The error itself says what somebody can do who has forgotten the setting.
                let error = run.lines.last().unwrap();
                assert_eq!(
                    error.contains("--no-library"),
                    is_default || !more.is_empty()
                );
                let place = format!("default_library in {}", desk.config().display());
                assert_eq!(
                    error.contains(&place),
                    is_default && more.is_empty(),
                    "{error}"
                );
                assert!(!desk.provider_called() && desk.state().is_none());
                assert!(!run.contains("does not have"), "{:?}", run.lines);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_checks_the_library_and_promises_nothing() {
    let desk = Desk::new(takes_it).with_default();
    let summary = json!({"kind": "launched", "id": 0, "dry_run_summary": "a plan", "node": null});
    let nodes = json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []});
    let settles = crate::settles("secret");
    let script = format!("read -r _; echo '{nodes}'\n{settles}read -r _; echo '{summary}'");
    write_exec(&desk.host.bin_dir.join("kleya-node-mock"), &script);
    let run = desk.launch(&["--dry-run"]).await;
    assert_eq!((run.code, run.stdout.as_str()), (Some(0), "a plan\n"));
    let expected = [desk.announced(), "the Library 'team' is valid".into()];
    assert_eq!(run.lines, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_gets_the_library_that_was_checked_although_it_changes_meanwhile() {
    let desk = Desk::new(takes_it);
    let manifest = desk
        .host
        .tmp
        .path()
        .join(".config/kleya/libraries/team/library.toml");
    // The provider is called when the Library has been read.
    let provider = desk.host.bin_dir.join("kleya-node-mock");
    let script = fs::read_to_string(&provider).unwrap();
    let edit = format!("echo broken > '{}'\n", manifest.display());
    write_exec(&provider, &format!("{edit}{script}"));
    let run = desk.launch(&["--library", "team"]).await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    assert_eq!(fs::read_to_string(manifest).unwrap(), "broken\n");
    let received = desk.script.lock().unwrap().received.concat();
    assert!(String::from_utf8_lossy(&received).contains("serve"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_refuses_the_library_stays_and_the_rest_is_named() {
    let failed: fn(&Blake3Digest) -> _ = |_| NodeFrame::Failed {
        reason: "no space left".into(),
    };
    let lies: fn(&Blake3Digest) -> _ = |_| frame(report(None, "changed"));
    for (says, code, reason) in [
        (
            refuses_it as fn(&Blake3Digest) -> _,
            2,
            "refused the Library 'team'",
        ),
        (failed, 74, "no space left"),
        (lies, 74, "does not fit the request"),
    ] {
        let desk = Desk::new(says).with_default();
        let run = desk.launch(&["--remote-job", &desk.job]).await;
        assert_eq!(run.code, Some(code), "{:?}", run.lines);
        // The Node is ready, and the job was not started without the Library.
        assert_eq!(run.stdout, READY);
        assert_eq!(desk.state(), Some(HostBindingState::Paired));
        assert_eq!(desk.kinds(), ["library-attach"]);
        let at = run.lines.iter().position(|line| line == GO_ON);
        let at = at.unwrap_or_else(|| panic!("{:?}", run.lines));
        let job = desk.command(&format!("node apply new {}", desk.job));
        assert_eq!(run.lines[at + 1..at + 3], [desk.attach(), job]);
        assert!(run.lines[at + 3].contains(reason), "{:?}", run.lines);
        assert_eq!((run.lines.len(), run.has(LEFT_OUT)), (at + 4, false));
        if code == 2 {
            let row = "  conflict: .codex/config.toml#mcp_servers.local: exists already and was \
                       not written by Kleya";
            assert!(run.has(row) && run.has("  2 more items"), "{:?}", run.lines);
            assert!(
                run.has("nothing was changed on node 'new'"),
                "{:?}",
                run.lines
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_does_not_wait_names_the_command() {
    for flags in [
        &["--no-wait-bootstrap"][..],
        &["--enrollment", "fingerprint"],
    ] {
        let desk = Desk::new(takes_it).with_default();
        provide_new_node(&desk.host, "");
        let run = desk.launch(flags).await;
        assert_eq!(run.code, Some(0), "{:?}", run.lines);
        assert!(run.stdout.starts_with("running: "), "{}", run.stdout);
        let why = format!(
            "this launch does not attach the Library 'team', which is default_library in {}, \
             because it does not wait for its Node",
            desk.config().display()
        );
        assert_eq!(run.lines[0], why);
        Desk::assert_left_out(&run, &[desk.attach()]);
        assert_eq!(desk.kinds(), [""; 0]);
    }
    // Who names a Library wants it attached.
    let desk = Desk::new(takes_it);
    let run = desk
        .launch(&["--library", "team", "--no-wait-bootstrap"])
        .await;
    assert_eq!(run.code, Some(2), "{:?}", run.lines);
    assert!(run.contains("--no-wait-bootstrap cannot be combined"));
    let run = desk.launch(&["--library", "team", "--no-library"]).await;
    assert_eq!(run.code, Some(2), "{:?}", run.lines);
    assert!(!desk.provider_called());
    provide_new_node(&desk.host, "");
    let run = desk
        .launch(&["--library", "team", "--enrollment", "fingerprint"])
        .await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    Desk::assert_left_out(&run, &[desk.attach()]);
}

/// The name belongs to the Node of another launch, which would get the Library.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_lost_its_name_is_named_by_its_id() {
    let desk = Desk::new(takes_it);
    lose_the_name(&desk.host);
    let flags = ["--library", "team", "--enrollment", "fingerprint"];
    let run = desk.launch(&flags).await;
    assert_eq!(run.code, Some(0), "{:?}", run.lines);
    let by_id = desk.command("library attach team --node new-1");
    Desk::assert_left_out(&run, &[by_id]);
    assert!(!run.contains("--node new "), "{:?}", run.lines);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_default_library_that_is_not_attached_cannot_stop_a_launch() {
    for flags in [
        &["--no-wait-bootstrap"][..],
        &["--enrollment", "fingerprint"],
    ] {
        for is_there in [true, false] {
            let desk = Desk::new(takes_it).with_default();
            provide_new_node(&desk.host, "");
            if is_there {
                write_library(desk.host.tmp.path(), "[mcp.local]\ncommand = \"npx\"\n");
            } else {
                let libraries = desk.host.tmp.path().join(".config/kleya/libraries");
                fs::remove_dir_all(libraries).unwrap();
            }
            let run = desk.launch(flags).await;
            assert_eq!(run.code, Some(0), "{:?}", run.lines);
            assert_eq!(desk.state(), Some(HostBindingState::Pending));
            Desk::assert_left_out(&run, &[desk.attach()]);
        }
    }
}

/// A Node that is not paired yet is paired by the command that is named, with the region and
/// profile of the launch.
#[tokio::test(flavor = "multi_thread")]
async fn the_commands_have_the_options_of_the_launch() {
    for (says, code, last) in [
        (None, 130, false),
        (Some(refuses_it as fn(&_) -> _), 2, true),
    ] {
        let desk = Desk::new(takes_it);
        let libraries = desk.host.tmp.path().join(".config/kleya/libraries");
        let own = desk.host.tmp.path().join("it's my own");
        fs::rename(libraries.join("team"), &own).unwrap();
        let options = ["--region", "eu-west-1", "--profile", "my lab"];
        let flags = [&options[..], &["--library", own.to_str().unwrap()]].concat();
        desk.script.lock().unwrap().library_says = says;
        let is_attaching = |desk: &Desk, _: &str| !last && !desk.kinds().is_empty();
        let run = desk.launch_until(&flags, is_attaching).await;
        assert_eq!(run.code, Some(code), "{:?}", run.lines);
        let expected = format!(
            "  kleya --config {} --profile 'my lab' --region eu-west-1 library attach \
             '{}/it'\\''s my own' --node new",
            desk.config().display(),
            desk.host.tmp.path().display()
        );
        assert!(run.has(GO_ON) && run.has(&expected), "{:?}", run.lines);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_ends_before_the_library_names_all_that_is_left() {
    // The settings are not applied, or the Node never gets ready.
    for is_ready in [true, false] {
        let desk = Desk::new(takes_it);
        {
            let mut script = desk.script.lock().unwrap();
            script.configures = false;
            if !is_ready {
                let refusal = NodeFrame::not_ready("cloud-init failed".into(), true);
                script.readiness = [refusal].into();
            }
        }
        let work = ["--machine", &desk.machine, "--remote-job", &desk.job];
        let flags = [&["--library", "team"], &work[..]].concat();
        let run = desk.launch(&flags).await;
        let expected = if is_ready { 74 } else { 8 };
        assert_eq!(run.code, Some(expected), "{:?}", run.lines);
        assert!(!run.has(STAGE), "{:?}", run.lines);
        // The Library alone would leave the Node without its settings and its job.
        let left = [
            desk.command(&format!("node configure new {}", desk.machine)),
            desk.attach(),
            desk.command(&format!("node apply new {}", desk.job)),
        ];
        Desk::assert_left_out(&run, &left);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_names_what_the_node_does_not_have() {
    // While the Node boots.
    let desk = Desk::new(takes_it);
    let busy = NodeFrame::not_ready("cloud-init is running".into(), false);
    desk.script.lock().unwrap().readiness = [busy].into();
    let flags = ["--library", "team"];
    let is_waiting = |_: &Desk, shown: &str| shown.contains("cloud-init is running");
    let run = desk.launch_until(&flags, is_waiting).await;
    assert_eq!((run.code, run.stdout.as_str()), (Some(130), ""));
    Desk::assert_left_out(&run, &[desk.attach()]);
    assert_eq!(desk.state(), Some(HostBindingState::Paired));

    // While the Node writes the Library, which it then completes on its own.
    let desk = Desk::new(takes_it);
    desk.script.lock().unwrap().library_says = None;
    let flags = ["--library", "team", "--remote-job", &desk.job];
    let is_attaching = |desk: &Desk, _: &str| !desk.kinds().is_empty();
    let run = desk.launch_until(&flags, is_attaching).await;
    assert_eq!((run.code, run.stdout.as_str()), (Some(130), READY));
    assert!(run.has(GO_ON) && run.has(&desk.attach()), "{:?}", run.lines);
    assert!(!run.has(LEFT_OUT), "{:?}", run.lines);
    assert_eq!(desk.kinds(), ["library-attach"]);
}

//! Credentials for the servers of a Library, from the control socket of the binary `kleya-noded`
//! to the programs that get them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod support;

use node_core::{
    library::{
        assemble, limits::LIBRARY_CONTROL_BYTES_MAX, Library, LibraryReport, LibrarySources,
    },
    NodeControlReply, NodeFrame, NodeRequest, Payload, TerminalSize,
};
use std::{
    fs,
    path::Path,
    process::Stdio,
    time::{SystemTime, UNIX_EPOCH},
};
use support::{noded, op_id_of, run_request, task_request, terminal_request, wait_for, Host};

const MARKER: &str = "marker-value-0815";
const DOCS: &str = "KLEYA_MCP_DOCS__AUTHORIZATION";
const ISSUES: &str = "KLEYA_MCP_ISSUES__ISSUES_TOKEN";
const SHOW: &str = "echo \"<$KLEYA_MCP_ISSUES__ISSUES_TOKEN>\"";
const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };
const DETACH: NodeRequest = NodeRequest::LibraryDetach {
    dry_run: false,
    force: false,
};

struct Noded {
    host: Host,
    daemon: tokio::process::Child,
}

fn spawn(host: &Host) -> tokio::process::Child {
    let mut log = fs::File::options();
    let log = log.create(true).append(true);
    let log = log.open(host.path("log")).unwrap();
    tokio::process::Command::new(noded())
        .args(host.serve_arguments())
        .env("RUST_LOG", "trace")
        .stdin(Stdio::null())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

impl Noded {
    async fn start() -> Self {
        let host = Host::start().await;
        let daemon = spawn(&host);
        host.wait_until_registered(true).await;
        Self { host, daemon }
    }

    async fn stop(&mut self) {
        self.daemon.start_kill().unwrap();
        self.daemon.wait().await.unwrap();
        self.host.wait_until_registered(false).await;
    }

    async fn attach(&self, library: &Library) -> LibraryReport {
        let request = NodeRequest::LibraryAttach {
            bundle: library.payload(),
            dry_run: false,
            force: false,
        };
        self.host.library(request, Some(library.bundle())).await
    }

    async fn deliver(&self, library: &Library) {
        let request = request(library, u64::MAX, &[(ISSUES, MARKER)]);
        assert_eq!(self.host.control(&request).await, NodeControlReply::Ok);
    }

    async fn refusal(&self, request: &[u8]) -> String {
        let reply = self.host.control(request).await;
        let NodeControlReply::Invalid { reason } = reply else {
            panic!("not refused");
        };
        assert!(!reason.contains("marker"), "{reason}");
        reason
    }

    /// What a harness sees.
    async fn shown(&self) -> String {
        let ended = self.host.begin(harness(&["/bin/sh", "-c", SHOW])).await;
        let ended = ended.ended().await;
        assert_eq!(ended.frame, NodeFrame::finished(0));
        ended.stdout.trim().to_owned()
    }

    async fn status(&self) -> LibraryReport {
        self.host.library(NodeRequest::LibraryStatus, None).await
    }
}

fn harness(argv: &[&str]) -> NodeRequest {
    let mut request = run_request(argv);
    if let NodeRequest::Run { library_env, .. } = &mut request {
        *library_env = true;
    }
    request
}

fn library(name: &str) -> Library {
    let manifest = serde_json::json!({
        "version": 1, "name": name, "harnesses": ["codex"],
        "mcp": {
            "docs": {"url": "https://example.com/docs", "bearer": {"credential": "docs"}},
            "issues": {"command": "sh", "env": {"ISSUES_TOKEN": {"credential": "github"}}},
        },
    });
    let manifest = serde_json::from_value(manifest).unwrap();
    assemble(&manifest, LibrarySources::default()).unwrap().0
}

fn request(library: &Library, expires: u64, values: &[(&str, &str)]) -> Vec<u8> {
    let values: std::collections::BTreeMap<_, _> = values.iter().copied().collect();
    let packet = serde_json::json!({"expires": expires, "values": values});
    let request = serde_json::json!({
        "kind": "library-credentials", "library": library.digest(), "packet": packet,
    });
    serde_json::to_vec(&request).unwrap()
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_secs()
}

/// Every file below `directory` that has the marker.
fn files_with_marker(directory: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found.extend(files_with_marker(&entry.path()));
        } else if kind.is_file() {
            let bytes = fs::read(entry.path()).unwrap();
            if String::from_utf8_lossy(&bytes).contains(MARKER) {
                found.push(entry.path().display().to_string());
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_and_a_shell_have_the_credentials_and_others_have_not() {
    let mut noded = Noded::start().await;
    let library = library("team");
    let report = noded.attach(&library).await;
    assert_eq!(report.credentials_needed.len(), 2);
    assert_eq!(noded.shown().await, "<>");
    noded.deliver(&library).await;

    // As often as anybody asks, with and without a terminal.
    for _ in 0..2 {
        assert_eq!(noded.shown().await, format!("<{MARKER}>"));
    }
    let mut on_terminal = terminal_request(&["/bin/sh", "-c", SHOW], SIZE);
    let without = noded.host.begin(on_terminal.clone()).await.ended().await;
    assert_eq!(without.stdout.trim(), "<>");
    if let NodeRequest::Run { library_env, .. } = &mut on_terminal {
        *library_env = true;
    }
    let with = noded.host.begin(on_terminal).await.ended().await;
    assert_eq!(with.stdout.trim(), format!("<{MARKER}>"));

    // Otherwise zsh asks a new user how it is to be set up.
    fs::write(noded.host.path("home/.zshrc"), "").unwrap();
    let shell = NodeRequest::Shell {
        size: SIZE,
        term: None,
        memory: None,
        credentials: None,
    };
    let mut login = noded.host.begin(shell).await;
    let lines = format!("printenv {ISSUES}; exit\n");
    login.input.write_all(lines.as_bytes()).await.unwrap();
    assert!(login.ended().await.stdout.contains(MARKER));

    let adapter = serde_json::json!({"name": "t", "launch": ["/bin/sh", "-c"], "result": "line"});
    let machine = serde_json::json!({"version": 1, "terminal": adapter}).to_string();
    let configured = noded.host.configure(&machine).await;
    assert_eq!(configured, NodeFrame::finished(0));
    let reference = format!("<{MARKER}>");
    let opened = noded.host.terminal(&[SHOW]).await;
    assert_eq!(opened, NodeFrame::Created { reference });

    // The program and the daemon that starts it have it in no argument.
    let arguments = "ps -ww -o args= -p $$ -p $PPID";
    let listed = noded.host.begin(harness(&["/bin/sh", "-c", arguments]));
    let listed = listed.await.ended().await.stdout;
    assert!(
        listed.contains("noded") && !listed.contains(MARKER),
        "{listed}"
    );

    // Neither a command nor a job.
    let command = noded.host.run(&["/bin/sh", "-c", SHOW]).await;
    assert_eq!(command.stdout, "<>\n");
    let job = serde_json::json!({"version": 1, "commands": [["/bin/sh", "-c", SHOW]]}).to_string();
    let request = NodeRequest::Apply {
        document: Payload::from_bytes(job.as_bytes()).unwrap(),
        script: None,
        memory: None,
        credentials: None,
    };
    assert_eq!(noded.host.job(request, &job, None).await.1, "<>\n");

    let status = serde_json::to_string(&noded.status().await).unwrap();
    assert!(
        status.contains(DOCS) && !status.contains("marker"),
        "{status}"
    );
    noded.stop().await;
    let log = fs::read_to_string(noded.host.path("log")).unwrap();
    assert!(log.contains("registered with kleyad"), "{log}");
    let found = files_with_marker(noded.host.path("log").parent().unwrap());
    assert_eq!(found, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_end_with_their_library_a_revocation_and_the_daemon() {
    let mut noded = Noded::start().await;
    let (one, two) = (library("one"), library("two"));
    noded.attach(&one).await;
    let revoke = br#"{"kind":"library-credentials-revoke"}"#;
    // There is nothing to wipe yet, which is no error.
    assert_eq!(noded.host.control(revoke).await, NodeControlReply::Ok);
    noded.deliver(&one).await;
    assert_eq!(noded.host.control(revoke).await, NodeControlReply::Ok);
    assert_eq!(noded.shown().await, "<>");

    noded.deliver(&one).await;
    // The same Library again changes nothing.
    assert_eq!(noded.attach(&one).await.credentials_expire, Some(u64::MAX));
    assert_eq!(noded.shown().await, format!("<{MARKER}>"));
    let other = noded.attach(&two).await;
    assert_eq!(other.credentials_expire, None);
    assert_eq!(noded.attach(&one).await.credentials_expire, None);
    assert_eq!(noded.shown().await, "<>");

    noded.deliver(&one).await;
    noded.host.library(DETACH, None).await;
    noded.attach(&one).await;
    assert_eq!(noded.shown().await, "<>");

    noded.deliver(&one).await;
    noded.stop().await;
    noded.daemon = spawn(&noded.host);
    noded.host.wait_until_registered(true).await;
    assert_eq!(noded.shown().await, "<>");
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_end_at_their_time() {
    let noded = Noded::start().await;
    let library = library("team");
    noded.attach(&library).await;
    noded.deliver(&library).await;
    let expires = now() + 3;
    let short = request(&library, expires, &[(DOCS, &format!("Bearer {MARKER}"))]);
    assert_eq!(noded.host.control(&short).await, NodeControlReply::Ok);
    // The new packet has replaced the first one as a whole.
    let status = noded.status().await;
    assert_eq!(status.credentials_expire, Some(expires));
    assert_eq!(status.credentials_needed[0].as_str(), ISSUES);
    assert_eq!(noded.shown().await, "<>");
    wait_for("the end", || now() > expires).await;
    let status = noded.status().await;
    assert_eq!(status.credentials_expire, None);
    assert_eq!(status.credentials_needed.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_packet_that_does_not_fit_is_refused_and_the_earlier_one_stays() {
    let noded = Noded::start().await;
    let (one, two) = (library("one"), library("two"));
    let good = [(ISSUES, MARKER)];
    let another = "another Library is attached, or none";
    let refused = noded.refusal(&request(&one, u64::MAX, &good)).await;
    assert_eq!(refused, another);
    noded.attach(&one).await;
    noded.deliver(&one).await;
    let refused = noded.refusal(&request(&two, u64::MAX, &good)).await;
    assert_eq!(refused, another);
    for (values, expected) in [
        (vec![], "no credential"),
        (vec![(DOCS, "Bearer marker$")], "in a header"),
        (vec![(DOCS, MARKER)], "does not begin with"),
        (vec![(ISSUES, "marker\n")], "control character"),
        (vec![("KLEYA_MCP_X__Y", MARKER)], "no server of the Library"),
        (vec![("PATH", MARKER)], "not a request of this revision"),
        (vec![(MARKER, MARKER)], "not a request of this revision"),
    ] {
        let refused = noded.refusal(&request(&one, u64::MAX, &values)).await;
        assert!(refused.contains(expected), "{refused}");
    }
    let ended = noded.refusal(&request(&one, now(), &good)).await;
    assert!(ended.contains("have ended"), "{ended}");
    assert_eq!(noded.shown().await, format!("<{MARKER}>"));

    // Contents that somebody has changed do not say what the servers read.
    let contents = noded.host.path("state/library");
    assert!(contents.is_dir());
    fs::rename(&contents, noded.host.path("state/moved")).unwrap();
    let refused = noded.refusal(&request(&one, u64::MAX, &good)).await;
    assert!(refused.contains("damaged"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_taken_up_to_its_limit() {
    let noded = Noded::start().await;
    let library = library("team");
    noded.attach(&library).await;
    let around = request(&library, u64::MAX, &[(ISSUES, "")]).len();
    for (size, is_taken) in [
        (LIBRARY_CONTROL_BYTES_MAX - 1, true),
        (LIBRARY_CONTROL_BYTES_MAX, true),
        (LIBRARY_CONTROL_BYTES_MAX + 1, false),
    ] {
        let value = "x".repeat(size - around);
        let request = request(&library, u64::MAX, &[(ISSUES, &value)]);
        assert_eq!(request.len(), size);
        if is_taken {
            assert_eq!(noded.host.control(&request).await, NodeControlReply::Ok);
        } else {
            assert!(noded.refusal(&request).await.contains("too large"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_of_a_harness_has_the_credentials_and_leaves_them_in_no_file() {
    let noded = Noded::start().await;
    let library = library("team");
    noded.attach(&library).await;
    noded.deliver(&library).await;
    // The length says that the value is there, and the program waits while the files are read.
    let script = "echo \"${#KLEYA_MCP_ISSUES__ISSUES_TOKEN}\"; read line; exec sleep 300";
    for (harness, shown) in [(true, format!("{}\n", MARKER.len())), (false, "0\n".into())] {
        let id = noded.host.next_task();
        let mut request = task_request(&["/bin/sh", "-c", script], b"\n");
        let NodeRequest::TaskStart { library_env, .. } = &mut request else {
            unreachable!("it starts a task");
        };
        *library_env = harness;
        let started = noded.host.ask_tasks(op_id_of(&id), request, b"\n").await;
        assert_eq!(started.last, NodeFrame::finished(0));
        let dir = noded.host.path("state/tasks").join(id.as_str());
        let output = || fs::read_to_string(dir.join("stdout.0")).unwrap_or_default();
        wait_for("the output", || output().ends_with('\n')).await;
        assert_eq!(output(), shown);
        for place in [dir, noded.host.path("run/tasks").join(id.as_str())] {
            for entry in fs::read_dir(place).unwrap().flatten() {
                // A socket cannot be read.
                let text = fs::read(entry.path()).unwrap_or_default();
                let text = String::from_utf8_lossy(&text).into_owned();
                assert!(!text.contains(MARKER), "{}", entry.path().display());
            }
        }
        noded.host.stop_task(&id).await;
    }
    let log = fs::read_to_string(noded.host.path("log")).unwrap();
    assert!(!log.contains(MARKER));
}

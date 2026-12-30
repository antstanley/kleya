//! Secrets of one run, from the control socket of the binary `kleya-noded` to the program.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod support;

use kleya_core::limits::{RUN_CREDENTIALS_BYTES_MAX, RUN_CREDENTIALS_MAX};
use node_core::{
    NodeControlReply, NodeFrame, NodeRequest, Payload, RunCredentialsId, TerminalSize,
};
use std::{fs, process::Stdio};
use support::{noded, run_request, terminal_request, Host};

const MARKER: &str = "marker-value-0815";
const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };
const SHOW: &str = "echo \"<$NPM_TOKEN>\"";

struct Noded {
    host: Host,
    daemon: tokio::process::Child,
}

impl Noded {
    async fn start() -> Self {
        let host = Host::start().await;
        let log = fs::File::create(host.path("log")).unwrap();
        let daemon = tokio::process::Command::new(noded())
            .args(host.serve_arguments())
            .env("RUST_LOG", "trace")
            .stdin(Stdio::null())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        host.wait_until_registered(true).await;
        Self { host, daemon }
    }

    async fn deliver(&self, number: usize, values: &[(&str, &str)]) -> RunCredentialsId {
        let reply = self.host.control(&packet(number, values)).await;
        assert_eq!(reply, NodeControlReply::Ok);
        id(number)
    }

    /// Deliver the marker, and start `request` with it.
    async fn show(&self, number: usize, mut request: NodeRequest) -> support::Ended {
        let sent = self.deliver(number, &[("NPM_TOKEN", MARKER)]).await;
        name_credentials(&mut request, sent);
        self.host.begin(request).await.ended().await
    }
}

fn id(number: usize) -> RunCredentialsId {
    RunCredentialsId::new(format!("{number:064x}")).unwrap()
}

fn packet(number: usize, values: &[(&str, &str)]) -> Vec<u8> {
    let values: std::collections::BTreeMap<_, _> = values.iter().copied().collect();
    let packet = serde_json::json!({"generation": 1, "expires": u64::MAX, "values": values});
    let request = serde_json::json!({
        "kind": "run-credentials", "id": id(number).as_str(), "packet": packet,
    });
    serde_json::to_vec(&request).unwrap()
}

fn name_credentials(request: &mut NodeRequest, id: RunCredentialsId) {
    let (NodeRequest::Run { credentials, .. }
    | NodeRequest::Shell { credentials, .. }
    | NodeRequest::Terminal { credentials, .. }
    | NodeRequest::Apply { credentials, .. }) = request
    else {
        panic!("it starts no program");
    };
    *credentials = Some(id);
}

fn assert_gone(frame: &NodeFrame) {
    let NodeFrame::Failed { reason } = frame else {
        panic!("expected a failure, got {frame:?}");
    };
    assert_eq!(reason, "credentials of this run are gone");
}

fn apply(job: &str, script: Option<&str>, credentials: Option<RunCredentialsId>) -> NodeRequest {
    let payload = |text: &str| Payload::from_bytes(text.as_bytes()).unwrap();
    NodeRequest::Apply {
        document: payload(job),
        script: script.map(payload),
        memory: None,
        credentials,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_has_its_secret_and_the_next_one_has_not() {
    let mut noded = Noded::start().await;
    let shell = ["/bin/sh", "-c", SHOW];
    for (number, request) in [run_request(&shell), terminal_request(&shell, SIZE)]
        .into_iter()
        .enumerate()
    {
        let ended = noded.show(number, request.clone()).await;
        assert_eq!(ended.stdout.trim(), format!("<{MARKER}>"));
        assert_eq!(ended.frame, NodeFrame::finished(0));
        // The same secret again, and then none.
        let mut second = request.clone();
        name_credentials(&mut second, id(number));
        let refused = noded.host.begin(second).await.ended().await;
        assert_gone(&refused.frame);
        assert_eq!(refused.stdout, "");
        let without = noded.host.begin(request).await.ended().await;
        assert_eq!(without.stdout.trim(), "<>");
    }

    let sent = noded.deliver(7, &[("NPM_TOKEN", MARKER)]).await;
    let shell = |credentials| NodeRequest::Shell {
        size: SIZE,
        term: None,
        memory: None,
        credentials,
    };
    // Otherwise zsh asks a new user how it is to be set up.
    fs::write(noded.host.path("home/.zshrc"), "").unwrap();
    let mut login = noded.host.begin(shell(Some(sent.clone()))).await;
    let lines = b"printenv NPM_TOKEN; exit\n";
    login.input.write_all(lines).await.unwrap();
    let ended = login.ended().await;
    assert!(ended.stdout.contains(MARKER), "{}", ended.stdout);
    let refused = noded.host.begin(shell(Some(sent))).await.ended().await;
    assert_gone(&refused.frame);

    // Nothing stays in a file, in the log or in the environment of the daemon.
    noded.daemon.start_kill().unwrap();
    noded.daemon.wait().await.unwrap();
    let log = fs::read_to_string(noded.host.path("log")).unwrap();
    assert!(log.contains("registered with kleyad"), "{log}");
    assert!(!log.contains("marker"), "{log}");
    for entry in fs::read_dir(noded.host.path("state")).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("marker"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_script_and_every_step_of_a_job_have_the_secret() {
    let noded = Noded::start().await;
    let steps = [["/bin/sh", "-c", SHOW]; 2];
    let env = serde_json::json!({"NPM_TOKEN": "from-the-job", "KEPT": "yes"});
    let job = serde_json::json!({"version": 1, "commands": steps, "env": env, "script": "a"});
    let job = job.to_string();
    let sent = noded.deliver(1, &[("NPM_TOKEN", MARKER)]).await;
    let request = || apply(&job, Some(SHOW), Some(sent.clone()));
    let (last, shown) = noded.host.job(request(), &job, Some(SHOW)).await;
    assert_eq!(last, NodeFrame::finished(0));
    assert_eq!(shown, format!("<{MARKER}>\n").repeat(3));
    let (last, shown) = noded.host.job(request(), &job, Some(SHOW)).await;
    assert_gone(&last);
    assert_eq!(shown, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_adapter_has_the_secret() {
    let noded = Noded::start().await;
    let adapter = serde_json::json!({"name": "t", "launch": ["/bin/sh", "-c"], "result": "line"});
    let machine = serde_json::json!({"version": 1, "terminal": adapter}).to_string();
    let configured = noded.host.configure(&machine).await;
    assert_eq!(configured, NodeFrame::finished(0));
    let sent = noded.deliver(1, &[("NPM_TOKEN", MARKER)]).await;
    let first = noded.host.terminal_with(&[SHOW], Some(sent.clone())).await;
    let reference = format!("<{MARKER}>");
    assert_eq!(first, NodeFrame::Created { reference });
    assert_gone(&noded.host.terminal_with(&[SHOW], Some(sent)).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_wins_over_the_machine_settings_and_is_the_only_login() {
    let noded = Noded::start().await;
    let env = serde_json::json!({
        "NPM_TOKEN": "from-the-machine", "OPENAI_API_KEY": "other-login", "EDITOR": "vi",
    });
    let machine = serde_json::json!({"version": 1, "env": env}).to_string();
    let configured = noded.host.configure(&machine).await;
    assert_eq!(configured, NodeFrame::finished(0));
    let show = "echo \"$NPM_TOKEN,$OPENAI_API_KEY,$CODEX_API_KEY,$EDITOR\"";
    let ended = noded.show(1, run_request(&["/bin/sh", "-c", show])).await;
    assert_eq!(ended.stdout, format!("{MARKER},other-login,,vi\n"));

    let sent = noded.deliver(2, &[("CODEX_API_KEY", MARKER)]).await;
    let mut request = run_request(&["/bin/sh", "-c", show]);
    name_credentials(&mut request, sent);
    let ended = noded.host.begin(request).await.ended().await;
    assert_eq!(ended.stdout, format!("from-the-machine,,{MARKER},vi\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_packet_is_refused_as_a_whole_and_not_quoted() {
    let noded = Noded::start().await;
    let refused = async |payload: &[u8], expected: &str| {
        let reply = noded.host.control(payload).await;
        let NodeControlReply::Invalid { reason } = reply else {
            panic!("not refused: {expected}");
        };
        assert!(reason.contains(expected), "{reason}");
        assert!(!reason.contains("marker"), "{reason}");
    };
    let good = ("NPM_TOKEN", MARKER);
    for variable in ["PATH", "LD_PRELOAD", "KLEYA_RUNTIME_DIR", MARKER] {
        let payload = packet(1, &[good, (variable, MARKER)]);
        refused(&payload, "a variable that a secret may not have").await;
    }
    let long = "x".repeat(RUN_CREDENTIALS_BYTES_MAX);
    refused(&packet(1, &[good, ("BIG_KEY", &long)]), "too large").await;
    let text = String::from_utf8(packet(1, &[good])).unwrap();
    let ended = text.replace(&u64::MAX.to_string(), "1");
    refused(ended.as_bytes(), "has ended").await;
    let unknown = text.replace("generation", MARKER);
    refused(unknown.as_bytes(), "not a request of this revision").await;
    refused(br#"{"ping":true}"#, "not a request of this revision").await;

    // None of those has taken the ID or one of the places.
    for number in 1..=RUN_CREDENTIALS_MAX {
        noded.deliver(number, &[good]).await;
    }
    refused(&packet(1, &[good]), "in use").await;
    refused(&packet(99, &[good]), "too many runs").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_operation_does_not_use_up_a_secret() {
    let noded = Noded::start().await;
    let shell = ["/bin/sh", "-c", SHOW];
    assert_eq!(noded.host.run(&shell).await.stdout, "<>\n");
    let sent = noded.deliver(1, &[("NPM_TOKEN", MARKER)]).await;
    let mut request = run_request(&shell);
    name_credentials(&mut request, sent);
    assert!(noded.host.repeat(request.clone()).await.is_err());
    let ended = noded.host.begin(request).await.ended().await;
    assert_eq!(ended.stdout, format!("<{MARKER}>\n"));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_program_cannot_read_the_memory_of_the_daemon() {
    let noded = Noded::start().await;
    if noded.host.sh("id -u").await.stdout.trim() == "0" {
        return; // Root may read everything.
    }
    let daemon = noded.daemon.id().unwrap();
    for file in ["mem", "maps", "environ"] {
        let ended = noded.host.sh(&format!(": </proc/{daemon}/{file}")).await;
        assert_ne!(ended.frame, NodeFrame::finished(0), "{file}");
        assert!(ended.stderr.contains("Permission denied"), "{file}");
    }
    // A program itself is as usual, so that a debugger works.
    let own = noded.host.sh(": </proc/$$/mem").await;
    assert_eq!(own.frame, NodeFrame::finished(0));
}

/// Prints how often the bytes in `$2` are in the memory of the process `$1` that it can write to.
#[cfg(target_os = "linux")]
const COUNT: &str = "
import sys
pid, marker = sys.argv[1], bytes.fromhex(sys.argv[2])
found = 0
with open(f'/proc/{pid}/maps') as maps, open(f'/proc/{pid}/mem', 'rb', 0) as mem:
    for line in maps:
        place, access = line.split()[:2]
        if not access.startswith('rw'):
            continue
        begin, end = (int(at, 16) for at in place.split('-'))
        try:
            mem.seek(begin)
            left, content = end - begin, b''
            while left > 0 and (part := mem.read(min(left, 1 << 20))):
                left, content = left - len(part), content + part
            found += content.count(marker)
        except (OSError, ValueError, OverflowError):
            pass
print(found)
";

/// How often the marker is in the memory of `daemon`, which only root may read.
#[cfg(target_os = "linux")]
fn copies_in(daemon: u32) -> usize {
    use std::fmt::Write as _;
    let mut marker = String::new();
    MARKER
        .bytes()
        .for_each(|byte| write!(marker, "{byte:02x}").unwrap());
    let counted = std::process::Command::new("sudo")
        .args(["-n", "python3", "-c", COUNT, &daemon.to_string(), &marker])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&counted.stderr);
    assert!(counted.status.success(), "{said}");
    let found = String::from_utf8(counted.stdout).unwrap();
    found.trim().parse().unwrap()
}

/// The value has characters that the parser of JSON unescapes in a buffer of its own, and the
/// standard library copies it for the program.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn no_copy_of_a_secret_stays_in_the_memory_of_the_daemon() {
    let sudo = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status();
    if !sudo.is_ok_and(|status| status.success()) {
        let on_ci = std::env::var_os("CI").is_some();
        assert!(!on_ci, "CI lacks passwordless sudo");
        return;
    }
    let noded = Noded::start().await;
    let daemon = noded.daemon.id().unwrap();
    assert_eq!(copies_in(daemon), 0);
    let value = format!("a \"quoted\" \\ {MARKER}");
    let show = ["/bin/sh", "-c", "printf %s \"$NPM_TOKEN\""];
    let requests = [run_request(&show), terminal_request(&show, SIZE)];
    for (number, mut request) in requests.into_iter().enumerate() {
        let sent = noded.deliver(number, &[("NPM_TOKEN", &value)]).await;
        // It waits for its program, so the look at the memory finds what is there.
        assert_ne!(copies_in(daemon), 0);
        name_credentials(&mut request, sent);
        let ended = noded.host.begin(request).await.ended().await;
        assert_eq!(ended.stdout, value);
        support::wait_for("the end of all copies", || copies_in(daemon) == 0).await;
    }
}

//! What `kleya launch` prints while it waits for its Node, and commands on a Node that does not
//! answer, with a scripted provider, `kleyad` and `kleya-noded`.

use super::{
    display_text::{assert_safe, Host},
    node_answers, own_host_info, write_exec, UPDATED_NODE,
};
use kleya_cli::{bindings::BindingStore, bus::LOCAL_REVISION};
use kleya_core::{Blake3Digest, IrohEndpointId, PluginName};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CoreFrame,
    HostBindingState, PrivateUnixListener, StreamClaimToken, StreamDirection, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME,
};
use node_core::NodeFrame;
use serde_json::json;
use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

const TOKEN: [u8; 32] = [7; 32];
const OTHER: &str = "0123456789ab";
/// Far below the budget of a launch, and enough for a busy host.
const SOON: Duration = Duration::from_secs(60);

fn hex(digit: &str) -> String {
    digit.repeat(64)
}

/// A Node that a launch gets, as its `kleyad` and `kleya-noded` answer.
struct Script {
    /// Attempts to pair that fail, with their reasons.
    unreachable: VecDeque<&'static str>,
    kleyad: &'static str,
    noded: &'static str,
    /// Answers to `Check`. The last one is repeated.
    readiness: VecDeque<NodeFrame>,
}

impl Script {
    fn new(readiness: impl IntoIterator<Item = NodeFrame>) -> Self {
        Self {
            unreachable: VecDeque::new(),
            kleyad: LOCAL_REVISION,
            noded: LOCAL_REVISION,
            readiness: readiness.into_iter().collect(),
        }
    }

    fn answer(&mut self, request: BusRequest) -> BusResponse {
        let digest = |digit| Blake3Digest::new(hex(digit)).unwrap();
        match request {
            BusRequest::HostInfo => own_host_info(LOCAL_REVISION),
            BusRequest::RemoteCoreRequest {
                mut binding, frame, ..
            } => {
                assert_eq!(
                    (binding.host_id.as_str(), frame),
                    ("new-1", CoreFrame::Park)
                );
                if let Some(reason) = self.unreachable.pop_front() {
                    return BusResponse::Error {
                        code: BusErrorCode::NoAnswer,
                        reason: reason.into(),
                    };
                }
                binding.node_endpoint = Some(IrohEndpointId::new(hex("b")).unwrap());
                (binding.node_pqc, binding.pairing_key) = (Some(digest("2")), Some(digest("3")));
                binding.state = HostBindingState::Paired;
                BusResponse::RemoteCoreReply {
                    frame: CoreFrame::Parked,
                    node_revision: self.kleyad.into(),
                    binding: Some(binding),
                }
            }
            BusRequest::DialPeer { peer, .. } => BusResponse::SessionOpened {
                session_id: "session-1".into(),
                peer,
                channel_binding: digest("6"),
                verified_peer_pqc: Some(digest("2")),
            },
            BusRequest::OpenStream { session_id, .. } => BusResponse::StreamReady {
                session_id,
                stream_id: 0,
                direction: StreamDirection::Bi,
                role: None,
                claim_token: StreamClaimToken::from_bytes(&TOKEN),
            },
            BusRequest::CloseSession { .. } => BusResponse::Ok,
            other => panic!("unexpected request {other:?}"),
        }
    }

    fn next_readiness(&mut self) -> NodeFrame {
        if self.readiness.len() > 1 {
            return self.readiness.pop_front().unwrap();
        }
        self.readiness[0].clone()
    }
}

/// Be `kleya-noded` on a claimed stream until it has answered `Check`. `stdout` has the output of
/// the launch, which must be empty as long as no answer was that the Node is ready.
async fn answer_check(mut stream: UnixStream, script: &Mutex<Script>, stdout: &PathBuf) {
    let mut token = [0; 32];
    stream.read_exact(&mut token).await.unwrap();
    assert_eq!(token, TOKEN);
    stream.write_all(&[0]).await.unwrap();
    let revision = script.lock().unwrap().noded;
    let length = u8::try_from(revision.len()).unwrap();
    stream.write_all(&[length]).await.unwrap();
    stream.write_all(revision.as_bytes()).await.unwrap();
    let mut peer = vec![0; usize::from(stream.read_u8().await.unwrap())];
    if stream.read_exact(&mut peer).await.is_err() {
        assert_ne!(revision, LOCAL_REVISION);
        return;
    }
    let asked: NodeFrame = read_frame(&mut stream).await.unwrap();
    assert!(matches!(asked, NodeFrame::Check));
    let (answer, was_ready) = {
        let mut script = script.lock().unwrap();
        let only_one_left = script.readiness.len() == 1;
        (script.next_readiness(), only_one_left)
    };
    if !was_ready {
        assert_eq!(fs::read_to_string(stdout).unwrap(), "");
    }
    write_frame(&mut stream, &answer).await.unwrap();
}

async fn answer_client(
    mut stream: UnixStream,
    streams: Arc<PrivateUnixListener>,
    script: Arc<Mutex<Script>>,
    stdout: PathBuf,
) {
    let _hello: BusHello = read_frame(&mut stream).await.unwrap();
    let mut checks = tokio::task::JoinSet::new();
    while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
        let answer = script.lock().unwrap().answer(request);
        write_frame(&mut stream, &answer).await.unwrap();
        if matches!(answer, BusResponse::StreamReady { .. }) {
            let claimed = streams.accept().await;
            let (script, stdout) = (Arc::clone(&script), stdout.clone());
            // `kleya` can close the session before it closes the stream. If this fails, the
            // launch loses the answer, and says so.
            checks.spawn(async move { answer_check(claimed, &script, &stdout).await });
        }
    }
    while let Some(ended) = checks.join_next().await {
        ended.unwrap();
    }
}

/// Exit code, stdout, stderr and the state of the binding afterwards.
struct Launched {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    state: HostBindingState,
}

/// Run `kleya launch <flags>`, which gets the Node `new` of `script`.
async fn launch(script: Script, flags: &[&str]) -> Launched {
    let host = Host::new();
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": "new-1", "name": "new",
        "state": "running", "managed": true,
    });
    let preflight = json!({"kind": "preflight", "id": 0, "scope": "lab", "delivery_key": "key"});
    let launched = json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node});
    let running = json!({"kind": "node", "id": 0, "node": node});
    let mut answers = vec![launched, running];
    if !flags.contains(&"fingerprint") {
        answers.insert(0, preflight);
    }
    let answers = answers.iter().map(|a| format!("read -r _; echo '{a}'\n"));
    write_exec(
        &host.bin_dir.join("kleya-node-mock"),
        &answers.collect::<String>(),
    );
    let bind = |name| PrivateUnixListener::bind(host.run_dir.join(name)).unwrap();
    let listener = bind(KLEYAD_SOCKET_NAME);
    let streams = Arc::new(bind(KLEYAD_STREAMS_SOCKET_NAME));
    let script = Arc::new(Mutex::new(script));

    let stdout = host.tmp.path().join("stdout");
    let args = [&["--provider", "mock", "launch"], flags].concat();
    let mut command = host.command(&args);
    command.stdout(fs::File::create(&stdout).unwrap());
    command.stderr(Stdio::piped());
    let child = tokio::process::Command::from(command).spawn().unwrap();
    let kleyad = async {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                stream = listener.accept() => {
                    let (streams, script) = (Arc::clone(&streams), Arc::clone(&script));
                    clients.spawn(answer_client(stream, streams, script, stdout.clone()));
                }
                Some(ended) = clients.join_next() => ended.unwrap(),
            }
        }
    };
    let done = tokio::select! {
        done = tokio::time::timeout(SOON, child.wait_with_output()) => done.unwrap().unwrap(),
        () = kleyad => unreachable!(),
    };
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let binding = store.resolve("new").unwrap().unwrap();
    let stderr = String::from_utf8(done.stderr).unwrap();
    assert_safe(&stderr);
    Launched {
        code: done.status.code(),
        stdout: fs::read_to_string(&stdout).unwrap(),
        stderr,
        state: binding.state,
    }
}

/// The lines without their times.
fn stages(stderr: &str) -> Vec<String> {
    let mut stages = Vec::new();
    for line in stderr.lines() {
        let timed = line.split_once(": ").and_then(|(stage, rest)| {
            let (time, what) = rest.split_once(" s; ")?;
            time.starts_with("0 min ")
                .then(|| format!("{stage}: {what}"))
        });
        stages.push(timed.unwrap_or_else(|| line.to_owned()));
    }
    stages
}

const LAUNCHED: &str = "launched: id=new-1 name=new provider=mock scope=lab";
const RUNNING: &str = "running: waiting for the Node to connect, for at most 15 min";
const PAIRED: &str = "paired: waiting until the Node is ready";
const READY: &str = "ready: id=new-1 name=new\n";
const CONNECT: &str = "connect with: kleya connect new\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_says_what_it_waits_for_and_ready_only_when_the_node_is() {
    let busy = |reason: &str| NodeFrame::not_ready(reason.to_owned(), false);
    let mut script = Script::new([
        busy("cloud-init is running: stage 'init'"),
        busy("cloud-init is running: stage 'init'"),
        busy("cloud-init is running: stage '\u{202e}final'"),
        NodeFrame::ready(),
    ]);
    script.unreachable = ["no connection yet", "no connection yet"].into();
    let run = launch(script, &[]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, format!("{READY}{CONNECT}"));
    let expected = [
        LAUNCHED,
        RUNNING,
        "waiting: no connection yet",
        PAIRED,
        "waiting: cloud-init is running: stage 'init'",
        "waiting: cloud-init is running: stage '\\u202efinal'",
    ];
    assert_eq!(stages(&run.stderr), expected);
    assert_eq!(run.state, HostBindingState::Paired);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_bootstrap_ends_a_launch_at_once_with_what_can_be_done() {
    let reason = "cloud-init failed in stage 'modules-final': no space left";
    let run = launch(
        Script::new([NodeFrame::not_ready(reason.to_owned(), true)]),
        &[],
    )
    .await;
    assert_eq!(run.code, Some(8), "{}", run.stderr);
    assert_eq!(run.stdout, "");
    assert_eq!(run.state, HostBindingState::Paired);
    let lines = stages(&run.stderr);
    assert_eq!(lines[..3], [LAUNCHED, RUNNING, PAIRED]);
    let error = format!("the Node is not ready: {reason}");
    assert!(lines[3].contains(&error), "{}", lines[3]);
    assert_eq!(
        lines[4..],
        [
            "see its log with: kleya node exec new --ignore-readiness -- \
             sudo tail -n 50 /var/log/cloud-init-output.log",
            "end it with: kleya terminate new",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_does_not_wait_says_only_that_the_node_runs() {
    let running = "running: id=new-1 name=new\n";
    for (flags, stdout, hints) in [
        (
            &["--no-wait-bootstrap"][..],
            format!("{running}{CONNECT}"),
            0,
        ),
        (&["--enrollment", "fingerprint"], running.to_owned(), 2),
    ] {
        let run = launch(Script::new([]), flags).await;
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(run.stdout, stdout);
        assert_eq!(run.stderr.lines().count(), 1 + hints, "{}", run.stderr);
        assert_eq!(run.state, HostBindingState::Pending);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_ends_at_once_if_its_node_has_another_version() {
    for daemon in ["kleyad", "kleya-noded"] {
        let mut script = Script::new([NodeFrame::ready()]);
        if daemon == "kleyad" {
            script.kleyad = OTHER;
        } else {
            script.noded = OTHER;
        }
        let run = launch(script, &[]).await;
        assert_eq!((run.code, run.stdout.as_str()), (Some(74), ""));
        assert_eq!(run.state, HostBindingState::Paired);
        let named = format!("{daemon} on new-1 runs revision {OTHER}");
        for part in [&named, LOCAL_REVISION, "kleya node update new-1"] {
            assert!(run.stderr.contains(part), "{}", run.stderr);
        }
        assert!(!run.stderr.contains("see its log"), "{}", run.stderr);
        let last = run.stderr.lines().last();
        assert_eq!(last, Some("end it with: kleya terminate new"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ready_node_is_reported_although_its_setup_fails() {
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(&file, r#"{"version":1,"env":{"A":"b"}}"#).unwrap();
    let flags = ["--machine", file.path().to_str().unwrap()];
    // This `kleya-noded` closes the stream when it is to do more than to answer `Check`.
    let run = launch(Script::new([NodeFrame::ready()]), &flags).await;
    assert_eq!(run.code, Some(74), "{}", run.stderr);
    assert_eq!(run.stdout, READY);
    assert_eq!(stages(&run.stderr)[3], "applying machine settings");
}

/// Run `kleya list` with paired Nodes `lost-1` to `lost-<lost>`, `here-1`, which the provider
/// lists, `ended` and `new`, which are revoked and pending, and one of another provider.
fn list_with(lost: usize, flags: &[&str]) -> (String, String) {
    let host = Host::new();
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let manual = store.resolve(UPDATED_NODE).unwrap().unwrap();
    let save = |host_id: String, state, name: Option<&str>| {
        let mut binding = manual.clone();
        binding.provider = PluginName::new("mock").unwrap();
        binding.scope = "1234/west".into();
        binding.nonce = Blake3Digest::from_bytes(blake3::hash(host_id.as_bytes()).as_bytes());
        (binding.host_id, binding.state) = (host_id, state);
        if state == HostBindingState::Pending {
            (binding.node_endpoint, binding.node_pqc) = (None, None);
            binding.pairing_key = None;
        }
        store.save(&binding, name).unwrap();
    };
    for number in 1..=lost {
        let name = format!("lost-{number}");
        save(
            format!("i-{number:02}"),
            HostBindingState::Paired,
            Some(&name),
        );
    }
    save("here-1".into(), HostBindingState::Paired, None);
    save("ended".into(), HostBindingState::Revoked, None);
    save("new".into(), HostBindingState::Pending, None);
    let node = json!({
        "provider": "mock", "scope": "1234/east", "node_id": "here-1", "name": "here",
        "state": "running", "managed": true,
    });
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": [node]}).to_string());
    let args = [&["--provider", "mock", "list"], flags].concat();
    let out = host.command(&args).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(out.stdout), text(out.stderr))
}

#[test]
fn a_list_names_paired_nodes_that_the_provider_does_not_show() {
    let (complete, nothing) = list_with(0, &[]);
    assert_eq!(nothing, "");
    assert!(complete.starts_with("here-1\t"), "{complete}");
    let names = |count: usize| {
        let names: Vec<_> = (1..=count)
            .map(|n| format!("lost-{n} (1234/west)"))
            .collect();
        names.join(", ")
    };
    for (lost, shown, others) in [
        (1, 1, ""),
        (9, 9, ""),
        (10, 10, ""),
        (11, 10, " and 1 more"),
    ] {
        let (list, hint) = list_with(lost, &[]);
        assert_eq!(list, complete);
        let expected = format!(
            "paired, but not in this answer: {}{others}. They are in another region or account, \
             or were ended without kleya. 'kleya node revoke NAME' forgets one that is gone\n",
            names(shown)
        );
        assert_eq!(hint, expected);
    }
    let (document, hint) = list_with(1, &["--json"]);
    assert_eq!(document, list_with(0, &["--json"]).0);
    assert!(
        hint.starts_with("paired, but not in this answer: lost-1 "),
        "{hint}"
    );
}

#[test]
fn a_store_that_cannot_be_read_does_not_break_a_list() {
    let host = Host::new();
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": []}).to_string());
    let bindings = host.tmp.path().join("bindings");
    fs::remove_dir_all(&bindings).unwrap();
    fs::write(&bindings, "a file").unwrap();
    let args = ["--provider", "mock", "list"];
    let out = host.command(&args).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!((out.stdout.len(), out.stderr.len()), (0, 0), "{out:?}");
}

/// Run `kleya cap list` for a paired Node whose `kleyad` gives `answer` after `delay`.
async fn list_after(delay: u64, answer: BusResponse) -> (Option<i32>, String, Duration) {
    let host = Host::new();
    let listener = PrivateUnixListener::bind(host.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    let kleyad = tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let _request: BusRequest = read_frame(&mut stream).await.unwrap();
        tokio::time::sleep(Duration::from_secs(delay)).await;
        write_frame(&mut stream, &answer).await.unwrap();
    });
    let mut command = host.command(&["cap", "list", "--node", UPDATED_NODE]);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let started = Instant::now();
    let child = tokio::process::Command::from(command).spawn().unwrap();
    let done = child.wait_with_output().await.unwrap();
    kleyad.await.unwrap();
    let stderr = String::from_utf8(done.stderr).unwrap();
    (done.status.code(), stderr, started.elapsed())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_answers_late_or_never_is_named() {
    let listed = || {
        let capabilities = Vec::new();
        node_answers(CoreFrame::Capabilities { capabilities }, LOCAL_REVISION)
    };
    let silent = BusResponse::Error {
        code: BusErrorCode::NoAnswer,
        reason: "no connection".into(),
    };
    let (soon, late, never) = tokio::join!(
        list_after(1, listed()),
        list_after(5, listed()),
        list_after(4, silent),
    );
    let hint = format!("waiting for Node '{UPDATED_NODE}' to answer");
    assert_eq!((soon.0, soon.1.as_str()), (Some(0), ""));
    assert_eq!((late.0, late.1), (Some(0), format!("{hint}\n")));
    let (code, stderr, waited) = never;
    assert_eq!(code, Some(74), "{stderr}");
    assert!(stderr.starts_with(&hint), "{stderr}");
    let text = "It may be starting, stopped or without a network. 'kleya list' shows its state";
    let within = (4..=waited.as_secs())
        .map(|s| format!("Node '{UPDATED_NODE}' did not answer within {s} s. {text}"))
        .any(|expected| stderr.contains(&expected));
    assert!(within, "{stderr}");
}

//! What `kleya launch` prints while it waits for its Node, and commands on a Node that does not
//! answer, with a scripted provider, `kleyad` and `kleya-noded`.

use super::{
    display_text::{assert_safe, Host},
    node_answers, own_host_info, write_exec, UPDATED_NODE,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_cli::{bindings::BindingStore, bus::LOCAL_REVISION};
use kleya_core::{Blake3Digest, IrohEndpointId, PluginName};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CoreFrame,
    HostBinding, HostBindingState, PrivateUnixListener, StreamClaimToken, StreamDirection,
    KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use node_core::{NodeFrame, NodeRequest};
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

mod library;
mod lost;
// Not on macOS, where a secret would go to the Keychain of whoever runs the tests.
#[cfg(not(target_os = "macos"))]
mod secrets;

const TOKEN: [u8; 32] = [7; 32];
const OTHER: &str = "0123456789ab";
/// Far below the budget of a launch, and enough for a busy host.
const SOON: Duration = Duration::from_secs(60);

fn hex(digit: &str) -> String {
    digit.repeat(64)
}

/// A Node that a launch gets, as its `kleyad` and `kleya-noded` answer.
struct Script {
    /// Attempts to pair that fail, and why.
    unreachable: VecDeque<(BusErrorCode, &'static str)>,
    /// Revisions of the `kleyad` of this host, and of the two daemons on the Node.
    local: &'static str,
    kleyad: &'static str,
    noded: &'static str,
    /// Whether each request started by `kleya` ignores that the Node is not ready.
    started: Vec<bool>,
    /// Answers to `Check`. The last one is repeated. Without any, the stream is closed.
    readiness: VecDeque<NodeFrame>,
    /// Programs that `kleya` has started.
    requests: Vec<NodeRequest>,
    /// What the control socket of `kleya-noded` was asked, and what it says to that.
    control: Vec<serde_json::Value>,
    control_says: fn(&serde_json::Value) -> Option<serde_json::Value>,
    /// Whether machine settings are applied. Otherwise the stream is closed.
    configures: bool,
    /// What the Node says to a Library with this digest. `None` if it says nothing.
    library_says: Option<fn(&Blake3Digest) -> NodeFrame>,
    /// Everything that came on streams of its own.
    received: Vec<Vec<u8>>,
}

impl Script {
    fn new(readiness: impl IntoIterator<Item = NodeFrame>) -> Self {
        Self {
            unreachable: VecDeque::new(),
            local: LOCAL_REVISION,
            kleyad: LOCAL_REVISION,
            noded: LOCAL_REVISION,
            started: Vec::new(),
            readiness: readiness.into_iter().collect(),
            requests: Vec::new(),
            control: Vec::new(),
            control_says: |_| panic!("nobody has secrets to send"),
            configures: false,
            library_says: Some(|_| panic!("nobody has a Library to attach")),
            received: Vec::new(),
        }
    }

    /// Be the control socket of `kleya-noded`. `None` if it says nothing.
    fn answer_control(&mut self, request: &BusRequest) -> Option<BusResponse> {
        let BusRequest::RemoteCoreRequest { frame, .. } = request else {
            return None;
        };
        let CoreFrame::CapabilityControl {
            capability,
            instance,
            payload_b64,
        } = frame
        else {
            return None;
        };
        assert_eq!(
            (capability.as_str(), instance.as_str()),
            ("nodes", "default")
        );
        let asked = serde_json::from_slice(&B64.decode(payload_b64).unwrap()).unwrap();
        let reply = (self.control_says)(&asked);
        self.control.push(asked);
        reply.map(|reply| BusResponse::RemoteCoreReply {
            frame: CoreFrame::CapabilityControlReply {
                payload_b64: B64.encode(reply.to_string()),
            },
            node_revision: self.kleyad.into(),
            binding: None,
        })
    }

    fn answer(&mut self, request: BusRequest) -> BusResponse {
        let digest = |digit| Blake3Digest::new(hex(digit)).unwrap();
        match request {
            BusRequest::HostInfo => own_host_info(self.local),
            BusRequest::RemoteCoreRequest {
                mut binding,
                frame,
                options,
            } => {
                assert_eq!(
                    (binding.host_id.as_str(), frame),
                    ("new-1", CoreFrame::Park)
                );
                if let Some((code, reason)) = self.unreachable.pop_front() {
                    return BusResponse::Error {
                        code,
                        reason: reason.into(),
                    };
                }
                // Without this, `kleyad` refuses to pair with a Node of another revision.
                let pairs = binding.state == HostBindingState::Pending;
                assert_eq!(options.allow_revision_mismatch, pairs);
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
            BusRequest::OpenStream {
                session_id,
                direction,
                ..
            } => BusResponse::StreamReady {
                session_id,
                stream_id: 0,
                direction,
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
    if script.lock().unwrap().readiness.is_empty() {
        return;
    }
    let (answer, was_ready) = {
        let mut script = script.lock().unwrap();
        let only_one_left = script.readiness.len() == 1;
        (script.next_readiness(), only_one_left)
    };
    if !was_ready {
        assert_eq!(fs::read_to_string(stdout).unwrap(), "");
    }
    write_frame(&mut stream, &answer).await.unwrap();
    // The operation itself is not under test.
    if let Ok(NodeFrame::Start {
        ignore_readiness,
        request,
        ..
    }) = read_frame(&mut stream).await
    {
        let answer = answer_start(&request, script).await;
        let runs = matches!(request, NodeRequest::Run { .. } | NodeRequest::Shell { .. });
        {
            let mut script = script.lock().unwrap();
            script.started.push(ignore_readiness);
            script.requests.push(request);
        }
        match answer {
            Answer::Frame(frame) => drop(write_frame(&mut stream, &frame).await),
            Answer::Close => {}
            Answer::Silence => drop(stream.read_u8().await),
        }
        if runs {
            // A program goes on until `kleya` ends the session.
            let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
        }
    }
}

enum Answer {
    Frame(Box<NodeFrame>),
    Close,
    Silence,
}

/// What this Node says to `request`, once it has the whole Library that belongs to it.
async fn answer_start(request: &NodeRequest, script: &Mutex<Script>) -> Answer {
    match request {
        NodeRequest::Apply { .. } => Answer::Frame(Box::new(NodeFrame::finished(0))),
        NodeRequest::Configure { .. } if script.lock().unwrap().configures => {
            Answer::Frame(Box::new(NodeFrame::finished(0)))
        }
        NodeRequest::LibraryAttach { bundle, .. } => {
            let is_whole = |bytes: &Vec<u8>| {
                Blake3Digest::from_bytes(blake3::hash(bytes).as_bytes()) == bundle.blake3
            };
            while !script.lock().unwrap().received.iter().any(is_whole) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let says = script.lock().unwrap().library_says;
            says.map_or(Answer::Silence, |says| {
                Answer::Frame(Box::new(says(&bundle.blake3)))
            })
        }
        _ => Answer::Close,
    }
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
        let is_control = matches!(
            &request,
            BusRequest::RemoteCoreRequest {
                frame: CoreFrame::CapabilityControl { .. },
                ..
            }
        );
        let answer = if is_control {
            let Some(answer) = script.lock().unwrap().answer_control(&request) else {
                return std::future::pending().await;
            };
            answer
        } else {
            script.lock().unwrap().answer(request)
        };
        // `kleya` can end while it still has a request open, for example if its Node refuses it.
        if write_frame(&mut stream, &answer).await.is_err() {
            break;
        }
        let BusResponse::StreamReady { direction, .. } = answer else {
            continue;
        };
        let mut claimed = streams.accept().await;
        if direction == StreamDirection::Uni {
            let script = Arc::clone(&script);
            checks.spawn(async move {
                let _ = claimed.read_exact(&mut [0; 32]).await;
                let _ = claimed.write_all(&[0]).await;
                let mut bytes = Vec::new();
                if claimed.read_to_end(&mut bytes).await.is_ok() {
                    script.lock().unwrap().received.push(bytes);
                }
            });
            continue;
        }
        let (script, stdout) = (Arc::clone(&script), stdout.clone());
        // `kleya` can close the session before it closes the stream. If this fails, the
        // launch loses the answer, and says so.
        checks.spawn(async move { answer_check(claimed, &script, &stdout).await });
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
    /// `None` if no Node was launched.
    state: Option<HostBindingState>,
    /// [`Script::started`].
    started: Vec<bool>,
}

/// Run `kleya launch <flags>`, which gets the Node `new` of `script`.
async fn launch(script: Script, flags: &[&str]) -> Launched {
    launch_with(script, flags, &[]).await
}

/// Let the compute provider launch the Node `new`, and leave a file `called` when it is started, and
/// `launched` when it is to launch something.
/// The shell command `meanwhile` runs before a launch is answered.
fn provide_new_node(host: &Host, meanwhile: &str) {
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": "new-1", "name": "new",
        "state": "running", "managed": true, "backend": "metal", "node_kind": "bare-metal",
    });
    // Once there is a file `taken`, somebody else has launched a Node with that name.
    let mut other = node.clone();
    other["node_id"] = "other-1".into();
    let taken = json!({"kind": "nodes", "id": 0, "nodes": [other], "unread": []});
    let [info, secret] = super::settling("secret");
    let [_, fingerprint] = super::settling("fingerprint");
    let script = format!(
        r#"cd '{}'; : > called
while read -r line; do case "$line" in
*'"kind":"list"'*) [ ! -e taken ] || {{ echo '{taken}'; continue; }}; echo '{}' ;;
*'"kind":"describe-provider"'*) echo '{info}' ;;
*'"kind":"enrollment-preflight"'*'"enrollment":"fingerprint"'*) echo '{fingerprint}' ;;
*'"kind":"enrollment-preflight"'*) echo '{secret}' ;;
*'"kind":"launch"'*) : > launched; {meanwhile}
echo '{}' ;;
*) echo '{}' ;;
esac; done"#,
        host.tmp.path().display(),
        json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []}),
        json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node}),
        json!({"kind": "node", "id": 0, "node": node}),
    );
    write_exec(&host.bin_dir.join("kleya-node-mock"), &script);
}

/// Be the local `kleyad` and the Node behind it, for every client. Its sockets exist from now on.
fn serve(
    host: &Host,
    script: Arc<Mutex<Script>>,
    stdout: PathBuf,
) -> impl std::future::Future<Output = ()> {
    let bind = |name| PrivateUnixListener::bind(host.run_dir.join(name)).unwrap();
    let listener = bind(KLEYAD_SOCKET_NAME);
    let streams = Arc::new(bind(KLEYAD_STREAMS_SOCKET_NAME));
    async move {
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
    }
}

async fn launch_with(script: Script, flags: &[&str], env: &[(&str, &str)]) -> Launched {
    let host = Host::new();
    provide_new_node(&host, "");
    launch_on(&host, script, &[&["--name", "new"], flags].concat(), env).await
}

/// Run `kleya launch <flags>` on `host`, whose compute provider has a Node to give.
async fn launch_on(host: &Host, script: Script, flags: &[&str], env: &[(&str, &str)]) -> Launched {
    let script = Arc::new(Mutex::new(script));
    let stdout = host.tmp.path().join("stdout");
    let args = [&["--provider", "mock", "launch"], flags].concat();
    let mut command = host.command(&args);
    command.envs(env.iter().copied());
    command.stdout(fs::File::create(&stdout).unwrap());
    command.stderr(Stdio::piped());
    let kleyad = serve(host, Arc::clone(&script), stdout.clone());
    let child = tokio::process::Command::from(command).spawn().unwrap();
    let done = tokio::select! {
        done = tokio::time::timeout(SOON, child.wait_with_output()) => done.unwrap().unwrap(),
        () = kleyad => unreachable!(),
    };
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let binding = store.read_by_id("new-1").unwrap();
    let started = script.lock().unwrap().started.clone();
    let stderr = crate::own_config::without_config(&String::from_utf8(done.stderr).unwrap());
    assert_safe(&stderr);
    Launched {
        code: done.status.code(),
        stdout: crate::own_config::without_config(&fs::read_to_string(&stdout).unwrap()),
        stderr,
        state: binding.map(|binding| binding.state),
        started,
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
    script.unreachable = [(BusErrorCode::NoAnswer, "no connection yet"); 2].into();
    let run = launch(script, &[]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, format!("{READY}{CONNECT}"));
    let expected = [
        LAUNCHED,
        RUNNING,
        "waiting: the Node is still booting",
        PAIRED,
        "waiting: cloud-init is running: stage 'init'",
        "waiting: cloud-init is running: stage '\\u202efinal'",
    ];
    assert_eq!(stages(&run.stderr), expected);
    assert_eq!(run.state, Some(HostBindingState::Paired));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_boots_only_until_it_was_reached() {
    const BOOTING: &str = "waiting: the Node is still booting";
    let waits = |first| async move {
        let mut script = Script::new([NodeFrame::ready()]);
        script.unreachable = [first, (BusErrorCode::NoAnswer, "gone again")].into();
        let run = launch(script, &[]).await;
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        stages(&run.stderr)[2..4].to_vec()
    };
    // Only a Node that was reached can leave a request without its answer.
    let reached = waits((BusErrorCode::Stale, "no reply")).await;
    assert_eq!(reached, ["waiting: no reply", "waiting: gone again"]);
    let other = waits((BusErrorCode::Io, "disk full")).await;
    assert_eq!(other, ["waiting: disk full", BOOTING]);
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
    assert_eq!(run.state, Some(HostBindingState::Paired));
    let lines = stages(&run.stderr);
    assert_eq!(lines[..3], [LAUNCHED, RUNNING, PAIRED]);
    let error = format!("the Node is not ready: {reason}");
    assert!(lines[3].contains(&error), "{}", lines[3]);
    assert_eq!(
        lines[4..],
        [
            "see its log with: kleya node exec new --ignore-readiness -- \
             sudo tail -n 50 /var/log/cloud-init-output.log",
            "end it with: kleya terminate new --provider mock",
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
        assert_eq!(run.state, Some(HostBindingState::Pending));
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
        assert_eq!(run.state, Some(HostBindingState::Paired));
        let named = format!("{daemon} on new-1 runs revision {OTHER}");
        for part in [&named, LOCAL_REVISION, "kleya node update new-1"] {
            assert!(run.stderr.contains(part), "{}", run.stderr);
        }
        assert!(!run.stderr.contains("see its log"), "{}", run.stderr);
        let last = run.stderr.lines().last();
        assert_eq!(
            last,
            Some("end it with: kleya terminate new --provider mock")
        );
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

/// Let another launch on `host` give the name `new` to its Node, whose record is returned, while
/// the compute provider starts the next one.
fn lose_the_name(host: &Host) -> HostBinding {
    // The host comes with a paired Node, which becomes that of the other launch.
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let mut other = store.resolve(UPDATED_NODE).unwrap().unwrap();
    other.host_id = "new-0".into();
    let theirs = BindingStore::open_at(host.tmp.path().join("theirs")).unwrap();
    assert!(theirs.save(&other, Some("new")).unwrap());
    provide_new_node(host, "cp theirs/*.json bindings/");
    other
}

/// Another launch on this host has asked for the same name, and its Node was there first.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_while_the_node_starts_stays_with_the_other_node() {
    let host = Host::new();
    let other = lose_the_name(&host);
    let script = Script::new([NodeFrame::ready()]);
    let run = launch_on(&host, script, &["--name", "new"], &[]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let by_id = "ready: id=new-1 name=new-1\nconnect with: kleya connect new-1\n";
    assert_eq!(run.stdout, by_id);
    let told = "the name 'new' was taken on this host while the Node started: it is known here \
                only as new-1";
    assert_eq!(stages(&run.stderr)[1], told);
    assert_eq!(run.state, Some(HostBindingState::Paired));
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    assert_eq!(store.resolve("new").unwrap(), Some(other));
}

/// The operator types the name that they have given.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_known_by_the_name_that_was_asked_for() {
    let host = Host::new();
    provide_new_node(&host, "");
    let script = Script::new([NodeFrame::ready()]);
    let run = launch_on(&host, script, &["--name", "mine"], &[]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let mine = "ready: id=new-1 name=mine\nconnect with: kleya connect mine\n";
    assert_eq!(run.stdout, mine);
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    assert!(store.resolve("mine").unwrap().is_some());
    assert_eq!(store.resolve("new").unwrap(), None);
}

const ALLOWED: [(&str, &str); 1] = [("KLEYA_ALLOW_REVISION_MISMATCH", "1")];

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_goes_on_with_another_version_that_the_operator_allows() {
    // Up to v0.1.0-rc.8, a Node gives no reason. That is no refusal of the revision.
    let older = NodeFrame::Ready {
        ready: false,
        reason: None,
        is_final: None,
    };
    let mut script = Script::new([older, NodeFrame::ready()]);
    (script.kleyad, script.noded) = (OTHER, OTHER);
    let run = launch_with(script, &[], &ALLOWED).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, format!("{READY}{CONNECT}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_node_is_launched_that_the_local_kleyad_would_refuse() {
    let script = || {
        let mut script = Script::new([NodeFrame::ready()]);
        script.local = OTHER;
        script
    };
    let run = launch(script(), &[]).await;
    assert_eq!((run.code, run.stdout.as_str()), (Some(74), ""));
    assert_eq!(run.state, None, "{}", run.stderr);
    for part in [OTHER, LOCAL_REVISION, "kleya daemon stop"] {
        assert!(run.stderr.contains(part), "{}", run.stderr);
    }
    // A launch that opens no session does not need it.
    let run = launch(script(), &["--no-wait-bootstrap"]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_never_ignores_that_its_node_is_not_ready() {
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(&file, r#"{"version":1,"env":{"A":"b"}}"#).unwrap();
    let flags = ["--machine", file.path().to_str().unwrap()];
    let changed = NodeFrame::not_ready("use --ignore-readiness".into(), false);
    let run = launch(Script::new([NodeFrame::ready(), changed]), &flags).await;
    assert_eq!(run.code, Some(8), "{}", run.stderr);
    assert_eq!((run.stdout.as_str(), run.started.len()), (READY, 0));
    let run = launch(Script::new([NodeFrame::ready()]), &flags).await;
    assert_eq!(run.started, [false]);
}

/// Run `kleya node exec new <flags> -- true` on a Node that is paired and not ready.
async fn exec_unready(flags: &[&str]) -> (Option<i32>, String, Vec<bool>) {
    let host = Host::new();
    let bind = |name| PrivateUnixListener::bind(host.run_dir.join(name)).unwrap();
    let listener = bind(KLEYAD_SOCKET_NAME);
    let streams = Arc::new(bind(KLEYAD_STREAMS_SOCKET_NAME));
    rename_paired(&host);
    let reason = "SSH is not off: port 22 accepts connections".to_owned();
    let script = Script::new([NodeFrame::not_ready(reason, true)]);
    let script = Arc::new(Mutex::new(script));
    let args = [&["node", "exec", "new"], flags, &["--", "true"]].concat();
    let mut command = host.command(&args);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let stdout = host.tmp.path().join("stdout");
    fs::write(&stdout, "").unwrap();
    let mut child = tokio::process::Command::from(command).spawn().unwrap();
    let mut served = tokio::spawn(answer_client(
        listener.accept().await,
        streams,
        Arc::clone(&script),
        stdout,
    ));
    let ended = async {
        while script.lock().unwrap().started.is_empty() {
            tokio::select! {
                // Then its last request may still be on its way.
                _ = child.wait() => return (&mut served).await.unwrap(),
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        // It would wait for the output of a program that this Node does not run. Its `kleyad` ends
        // first: it would wait for ever for a stream that a killed command does not claim.
        served.abort();
        if let Err(err) = (&mut served).await {
            assert!(err.is_cancelled(), "{err}");
        }
        child.start_kill().unwrap();
    };
    tokio::time::timeout(SOON, ended).await.unwrap();
    let done = child.wait_with_output().await.unwrap();
    let started = script.lock().unwrap().started.clone();
    let stderr = crate::own_config::without_config(&String::from_utf8(done.stderr).unwrap());
    (done.status.code(), stderr, started)
}

/// Pair the Node `new`, whose requests [`Script`] answers.
fn rename_paired(host: &Host) {
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let mut binding = store.resolve(UPDATED_NODE).unwrap().unwrap();
    binding.host_id = "new-1".into();
    binding.nonce = Blake3Digest::new(hex("9")).unwrap();
    binding.node_pqc = Some(Blake3Digest::new(hex("2")).unwrap());
    store.save(&binding, Some("new")).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_runs_on_an_unready_node_only_if_the_owner_ignores_that() {
    let reason = "the Node is not ready: SSH is not off: port 22 accepts connections";
    let (code, stderr, started) = exec_unready(&[]).await;
    assert_eq!((code, started.len()), (Some(8), 0), "{stderr}");
    assert!(stderr.contains(reason), "{stderr}");
    let (_, stderr, started) = exec_unready(&["--ignore-readiness"]).await;
    assert_eq!(started, [true], "{stderr}");
    assert_eq!(stderr.lines().next(), Some(reason));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_a_command_whose_session_does_not_open() {
    let host = Host::new();
    rename_paired(&host);
    let listener = PrivateUnixListener::bind(host.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    let mut command = host.command(&["node", "exec", "new", "--", "true"]);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let child = tokio::process::Command::from(command).spawn().unwrap();
    let mut stream = listener.accept().await;
    let _hello: BusHello = read_frame(&mut stream).await.unwrap();
    let mut script = Script::new([]);
    let parked = script.answer(read_frame(&mut stream).await.unwrap());
    write_frame(&mut stream, &parked).await.unwrap();
    let dialed: BusRequest = read_frame(&mut stream).await.unwrap();
    assert!(matches!(dialed, BusRequest::DialPeer { .. }));
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    let limit = Duration::from_secs(20);
    let done = tokio::time::timeout(limit, child.wait_with_output()).await;
    let done = done
        .expect("the interrupt did not end the command")
        .unwrap();
    assert_eq!(done.status.code(), Some(130), "{done:?}");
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
        "state": "running", "managed": true, "backend": "metal", "node_kind": "bare-metal",
    });
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": [node], "unread": []}).to_string());
    let args = [&["--provider", "mock", "list"], flags].concat();
    let out = host.command(&args).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = |bytes| crate::own_config::without_config(&String::from_utf8(bytes).unwrap());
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
             or were ended without kleya. 'kleya terminate NAME --provider mock' with the \
             --region and --profile of its launch removes the record of one that is gone, and asks before it ends one \
             that is not\n",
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
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []}).to_string());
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
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let mut binding = store.resolve(UPDATED_NODE).unwrap().unwrap();
    binding.provider = PluginName::new("mock").unwrap();
    store.save(&binding, None).unwrap();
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
    let stderr = crate::own_config::without_config(&String::from_utf8(done.stderr).unwrap());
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
    let text = "It may be starting, stopped or without a network. \
                'kleya list --provider mock' shows its state";
    let within = (4..=waited.as_secs())
        .map(|s| format!("Node '{UPDATED_NODE}' did not answer within {s} s. {text}"))
        .any(|expected| stderr.contains(&expected));
    assert!(within, "{stderr}");
}

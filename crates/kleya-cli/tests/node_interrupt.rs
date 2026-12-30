//! Ctrl-C while a command waits for a Node, against a scripted local `kleyad` with a Node behind
//! it. The two fall silent at one step after another, so that each wait of a command is met.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use kleya_cli::{bindings::BindingStore, bus::LOCAL_REVISION};
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, IrohEndpointId, LibraryName, PluginName,
};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CoreFrame,
    HostBinding, HostBindingState, NodeKind, PrivateUnixListener, StreamClaimToken,
    StreamDirection, KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use nix::sys::termios::LocalFlags;
use node_core::{
    library::{LibraryOutcome, LibraryReport},
    MemoryShortage, NodeFrame, NodeRequest, ShortageScope, StreamRole, Sum, TaskId, TaskStatus,
};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use std::{
    fs,
    io::Read as _,
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::{
            fs::{OpenOptionsExt as _, PermissionsExt as _},
            net::UnixStream as ControlStream,
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, UnixStream},
    process::{Child, Command},
    sync::Notify,
};

#[path = "node_interrupt/refusal.rs"]
mod refusal;
#[path = "on_terminal/settings.rs"]
mod settings;
use settings::settings;

const NODE: &str = "box-1";
/// With binaries for every architecture, a launch does not look for the release of `kleya`.
const MOCK_ARTIFACTS: &str = "[providers.mock]\nartifacts = { arm64 = {}, x86_64 = {} }\n";
const SESSION: &str = "s1";
/// Less than the limits of 15 and 30 seconds after which a command gives up by itself, and far
/// more than an interrupted command needs, also on a slow machine.
const LIMIT: Duration = Duration::from_secs(10);
/// More than the buffers between `kleya` and a Node that reads nothing can take.
const UPLOAD_BYTES: usize = 8 << 20;
const REMOTE_BYTES: &[u8] = b"content of the remote file";

fn digest(c: char) -> Blake3Digest {
    Blake3Digest::new(c.to_string().repeat(64)).unwrap()
}

fn endpoint(c: char) -> IrohEndpointId {
    IrohEndpointId::new(c.to_string().repeat(64)).unwrap()
}

fn paired() -> HostBinding {
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("manual").unwrap(),
        scope: "lab".into(),
        host_id: NODE.into(),
        nonce: digest('1'),
        delivery_key: None,
        controller: endpoint('a'),
        node_endpoint: Some(endpoint('b')),
        node_pqc: Some(digest('2')),
        pairing_key: Some(digest('3')),
        enrollment: Enrollment::Fingerprint,
        state: HostBindingState::Paired,
        revoke_acknowledged: false,
    }
}

struct User(tempfile::TempDir);

impl User {
    fn new() -> Self {
        let user = Self(tempfile::tempdir_in("/tmp").unwrap());
        for dir in ["bin", "files"] {
            fs::create_dir(user.path(dir)).unwrap();
            fs::set_permissions(user.path(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = format!(
            "{MOCK_ARTIFACTS}[capabilities]\nbin_dir = \"{}\"\n",
            user.path("bin").display()
        );
        fs::write(user.path("config.toml"), config).unwrap();
        let store = BindingStore::open_at(user.path("bindings")).unwrap();
        store.save(&paired(), None).unwrap();
        fs::write(
            user.path("machine.json"),
            r#"{"version":1,"env":{"A":"b"}}"#,
        )
        .unwrap();
        fs::write(
            user.path("job.json"),
            r#"{"version":1,"commands":[["true"]]}"#,
        )
        .unwrap();
        fs::write(user.path("large"), vec![b'x'; UPLOAD_BYTES]).unwrap();
        user
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn kleya(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kleya"));
        cmd.current_dir(self.0.path())
            .env("HOME", self.0.path())
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_BINDINGS_DIR", self.path("bindings"))
            .env("KLEYA_NO_COMPRESSION", "1")
            .env("TERM", "xterm")
            .arg("--config")
            .arg(self.path("config.toml"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
}

/// The local `kleyad` with a Node behind it.
struct Fake {
    bus: PrivateUnixListener,
    streams: PrivateUnixListener,
    /// What the client waits for at this step never comes.
    silent_at: usize,
    steps: usize,
    silent: Arc<Notify>,
    tokens: u8,
    /// The end of what the client asked for.
    last: NodeFrame,
    /// The control stream of the last session, on which a test speaks for the Node.
    control: Arc<std::sync::Mutex<Option<ControlStream>>>,
}

/// The connections of one client. They stay open while the Node is silent.
struct Client {
    bus: UnixStream,
    control: UnixStream,
}

impl Fake {
    fn new(user: &User, silent_at: usize) -> Self {
        let bind = |name| PrivateUnixListener::bind(user.path("run").join(name)).unwrap();
        Self {
            bus: bind(KLEYAD_SOCKET_NAME),
            streams: bind(KLEYAD_STREAMS_SOCKET_NAME),
            silent_at,
            steps: 0,
            silent: Arc::new(Notify::new()),
            tokens: 0,
            last: NodeFrame::finished(0),
            control: Arc::default(),
        }
    }

    /// The client waits for what comes next.
    async fn step(&mut self) {
        if self.steps == self.silent_at {
            self.silent.notify_one();
            std::future::pending::<()>().await;
        }
        self.steps += 1;
    }

    async fn answer(&mut self, bus: &mut UnixStream, answer: BusResponse) {
        self.step().await;
        write_frame(bus, &answer).await.unwrap();
    }

    async fn say(&mut self, control: &mut UnixStream, frame: NodeFrame) {
        self.step().await;
        write_frame(control, &frame).await.unwrap();
    }

    /// Tell the client of a stream and let it claim it.
    async fn stream(&mut self, bus: &mut UnixStream, inbound: bool) -> UnixStream {
        self.tokens += 1;
        let ready = BusResponse::StreamReady {
            session_id: SESSION.into(),
            stream_id: u64::from(self.tokens) + if inbound { 1_000_000 } else { 0 },
            direction: StreamDirection::Uni,
            role: None,
            claim_token: StreamClaimToken::new(format!("{:064x}", self.tokens)).unwrap(),
        };
        self.answer(bus, ready).await;
        let mut stream = self.streams.accept().await;
        stream.read_exact(&mut [0; 32]).await.unwrap();
        self.step().await;
        stream.write_u8(0).await.unwrap();
        stream
    }

    async fn opened(&mut self, bus: &mut UnixStream) -> UnixStream {
        let request: BusRequest = read_frame(bus).await.unwrap();
        assert!(matches!(request, BusRequest::OpenStream { .. }));
        self.stream(bus, false).await
    }

    async fn sent_by_node(&mut self, bus: &mut UnixStream, role: StreamRole) -> UnixStream {
        let mut stream = self.stream(bus, true).await;
        self.step().await;
        stream.write_u8(role.as_u8()).await.unwrap();
        stream
    }

    async fn connect(&mut self) -> Client {
        self.connect_to(NodeFrame::ready()).await
    }

    /// Open a session with a Node that says `ready` when it is asked whether it is.
    async fn connect_to(&mut self, ready: NodeFrame) -> Client {
        let mut bus = self.bus.accept().await;
        let _hello: BusHello = read_frame(&mut bus).await.unwrap();
        let park: BusRequest = read_frame(&mut bus).await.unwrap();
        assert!(matches!(park, BusRequest::RemoteCoreRequest { .. }));
        let parked = BusResponse::RemoteCoreReply {
            frame: CoreFrame::Parked,
            node_revision: "rev".into(),
            binding: None,
        };
        self.answer(&mut bus, parked).await;
        let dial: BusRequest = read_frame(&mut bus).await.unwrap();
        assert!(matches!(dial, BusRequest::DialPeer { alpn, .. } if alpn == AlpnName::node_v1()));
        let opened = BusResponse::SessionOpened {
            session_id: SESSION.into(),
            peer: endpoint('b'),
            channel_binding: digest('4'),
            verified_peer_pqc: Some(digest('2')),
        };
        self.answer(&mut bus, opened).await;
        let mut control = self.opened(&mut bus).await;
        let shared = control.as_fd().try_clone_to_owned().unwrap();
        *self.control.lock().unwrap() = Some(shared.into());
        let mut revision = vec![0; usize::from(control.read_u8().await.unwrap())];
        self.step().await;
        let length = u8::try_from(LOCAL_REVISION.len()).unwrap();
        control.write_u8(length).await.unwrap();
        control.write_all(LOCAL_REVISION.as_bytes()).await.unwrap();
        control.read_exact(&mut revision).await.unwrap();
        assert_eq!(revision, LOCAL_REVISION.as_bytes());
        let check: NodeFrame = read_frame(&mut control).await.unwrap();
        assert_eq!(check, NodeFrame::Check);
        self.say(&mut control, ready).await;
        Client { bus, control }
    }

    /// Serve one command to its end.
    async fn serve(mut self) -> usize {
        let client = self.connect().await;
        self.work(client).await;
        self.steps
    }

    /// Serve the request of a session and its end.
    async fn work(&mut self, mut client: Client) {
        let start: NodeFrame = read_frame(&mut client.control).await.unwrap();
        let NodeFrame::Start { request, .. } = start else {
            panic!("no start: {start:?}");
        };
        match request {
            NodeRequest::Run { pty: None, .. } => self.run(&mut client, false).await,
            NodeRequest::Run { .. } | NodeRequest::Shell { .. } => {
                self.run(&mut client, true).await;
            }
            NodeRequest::Configure { .. } => {
                let mut document = self.opened(&mut client.bus).await;
                document.read_to_end(&mut Vec::new()).await.unwrap();
                self.finished(&mut client).await;
            }
            NodeRequest::LibraryAttach { bundle, .. } => {
                let mut stream = self.opened(&mut client.bus).await;
                stream.read_to_end(&mut Vec::new()).await.unwrap();
                self.report(&mut client, Some(&bundle.blake3)).await;
            }
            NodeRequest::LibraryDetach { .. } => self.report(&mut client, None).await,
            // Asks every Node at once, and begins with a connection of its own.
            NodeRequest::LibraryStatus => panic!("no command of this test asks for it"),
            NodeRequest::TaskLog { task, .. } => self.log(&mut client, task).await,
            NodeRequest::TaskStop { .. } | NodeRequest::TaskRemove { .. } => {
                self.finished(&mut client).await;
            }
            // See the tests of tasks.
            NodeRequest::TaskList {} | NodeRequest::TaskStart { .. } => {
                panic!("no command of this test asks for it")
            }
            NodeRequest::Apply { .. } => self.apply(&mut client).await,
            NodeRequest::Store { .. } => self.store(&mut client).await,
            NodeRequest::Fetch { .. } => self.fetch(&mut client).await,
            NodeRequest::Terminal { .. } => {
                let reference = "term-1".to_owned();
                self.say(&mut client.control, NodeFrame::Created { reference })
                    .await;
            }
        }
        self.close(client).await;
    }

    async fn close(&mut self, mut client: Client) {
        let close: BusRequest = read_frame(&mut client.bus).await.unwrap();
        assert!(matches!(close, BusRequest::CloseSession { .. }));
        self.answer(&mut client.bus, BusResponse::Ok).await;
    }

    /// Serve `kleya launch --machine`: its Node connects at the second attempt, and is ready when
    /// it is asked again.
    async fn serve_launch(mut self) -> usize {
        let mut bus = self.bus.accept().await;
        let _hello: BusHello = read_frame(&mut bus).await.unwrap();
        let asked: BusRequest = read_frame(&mut bus).await.unwrap();
        assert_eq!(asked, BusRequest::HostInfo);
        self.answer(&mut bus, own_host_info()).await;
        for connects in [false, true] {
            if connects {
                // Until it is accepted, the client pauses or waits for this end.
                self.step().await;
            }
            let mut bus = self.bus.accept().await;
            let _hello: BusHello = read_frame(&mut bus).await.unwrap();
            let park: BusRequest = read_frame(&mut bus).await.unwrap();
            let BusRequest::RemoteCoreRequest { binding, .. } = park else {
                panic!("no request to the Node: {park:?}");
            };
            self.answer(&mut bus, enrolled(*binding, connects)).await;
        }
        let busy = NodeFrame::not_ready("cloud-init is running".into(), false);
        for ready in [busy, NodeFrame::ready()] {
            self.step().await;
            let client = self.connect_to(ready).await;
            self.close(client).await;
        }
        let client = self.connect().await;
        self.work(client).await;
        self.steps
    }

    async fn finished(&mut self, client: &mut Client) {
        let last = self.last.clone();
        self.say(&mut client.control, last).await;
    }

    /// Say that the Library with this digest is attached, or none.
    async fn report(&mut self, client: &mut Client, digest: Option<&Blake3Digest>) {
        let report = LibraryReport {
            name: digest.map(|_| LibraryName::new("team").unwrap()),
            digest: digest.cloned(),
            outcome: LibraryOutcome::Changed,
            stale: false,
            items: Vec::new(),
            items_total: 0,
            missing_commands: Vec::new(),
            credentials_needed: Vec::new(),
            credentials_expire: None,
            loose_files: Vec::new(),
        };
        self.say(&mut client.control, NodeFrame::Library { report })
            .await;
    }

    async fn run(&mut self, client: &mut Client, pty: bool) {
        let _input = self.opened(&mut client.bus).await;
        let output = self.sent_by_node(&mut client.bus, StreamRole::Output).await;
        let mut errors = None;
        if !pty {
            errors = Some(self.sent_by_node(&mut client.bus, StreamRole::Stderr).await);
        }
        self.finished(client).await;
        self.step().await;
        drop((output, errors));
    }

    async fn log(&mut self, client: &mut Client, task: TaskId) {
        let task = TaskStatus::unknown(task);
        let frame = NodeFrame::Task { task };
        self.say(&mut client.control, frame.clone()).await;
        let output = self.sent_by_node(&mut client.bus, StreamRole::Output).await;
        let errors = self.sent_by_node(&mut client.bus, StreamRole::Stderr).await;
        self.step().await;
        drop((output, errors));
        self.say(&mut client.control, frame).await;
        self.finished(client).await;
    }

    async fn apply(&mut self, client: &mut Client) {
        let mut job = self.opened(&mut client.bus).await;
        job.read_to_end(&mut Vec::new()).await.unwrap();
        self.say(&mut client.control, NodeFrame::Step { step: 1 })
            .await;
        let output = self.sent_by_node(&mut client.bus, StreamRole::Output).await;
        let errors = self.sent_by_node(&mut client.bus, StreamRole::Stderr).await;
        self.step().await;
        drop((output, errors));
        self.say(&mut client.control, NodeFrame::StepDone).await;
        let drained: NodeFrame = read_frame(&mut client.control).await.unwrap();
        assert_eq!(drained, NodeFrame::Drained);
        self.finished(client).await;
    }

    async fn store(&mut self, client: &mut Client) {
        let accepted = NodeFrame::File {
            size: 0,
            mode: 0o600,
            offset: 0,
        };
        self.say(&mut client.control, accepted).await;
        let mut content = self.opened(&mut client.bus).await;
        // Nobody reads, so the client cannot write on.
        self.step().await;
        let mut stored = Vec::new();
        content.read_to_end(&mut stored).await.unwrap();
        assert_eq!(stored.len(), UPLOAD_BYTES);
        let _sent: NodeFrame = read_frame(&mut client.control).await.unwrap();
        self.finished(client).await;
    }

    async fn fetch(&mut self, client: &mut Client) {
        let size = REMOTE_BYTES.len() as u64;
        let header = NodeFrame::File {
            size,
            mode: 0o600,
            offset: 0,
        };
        self.say(&mut client.control, header).await;
        let mut content = self.sent_by_node(&mut client.bus, StreamRole::Fetch).await;
        for part in REMOTE_BYTES.chunks(REMOTE_BYTES.len() / 2) {
            self.step().await;
            content.write_all(part).await.unwrap();
        }
        self.step().await;
        drop(content);
        let sum = Sum {
            size,
            blake3: blake3::hash(REMOTE_BYTES).to_hex().to_string(),
        };
        self.say(&mut client.control, NodeFrame::Sent { sum }).await;
        self.finished(client).await;
    }
}

fn own_host_info() -> BusResponse {
    BusResponse::HostInfo {
        endpoint_id: endpoint('a'),
        pqc_digest: digest('4'),
        fingerprint: digest('5'),
        revision: LOCAL_REVISION.to_owned(),
        relay_url: None,
        direct_addrs: Vec::new(),
    }
}

/// The answer about a new Node that has or has not connected.
fn enrolled(mut binding: HostBinding, connects: bool) -> BusResponse {
    if !connects {
        return BusResponse::Error {
            code: BusErrorCode::NoAnswer,
            reason: "no connection".into(),
        };
    }
    binding.node_endpoint = Some(endpoint('b'));
    (binding.node_pqc, binding.pairing_key) = (Some(digest('2')), Some(digest('3')));
    binding.state = HostBindingState::Paired;
    BusResponse::RemoteCoreReply {
        frame: CoreFrame::Parked,
        node_revision: LOCAL_REVISION.to_owned(),
        binding: Some(Box::new(binding)),
    }
}

/// Its sockets are removed when it ends, which must not happen to those of the next one.
async fn end_serving(serving: tokio::task::JoinHandle<usize>) {
    serving.abort();
    assert!(serving.await.unwrap_err().is_cancelled());
}

fn interrupt(child: &Child) {
    signal(child, Signal::INT);
}

fn signal(child: &Child, signal: Signal) {
    let pid = i32::try_from(child.id().unwrap()).unwrap();
    kill_process(Pid::from_raw(pid).unwrap(), signal).unwrap();
}

/// Run `kleya` with `args`, whose Node falls silent at the step `silent_at`, and interrupt it
/// there. Returns the number of steps if the command came to its end before.
async fn interrupt_at(user: &User, args: &[&str], silent_at: usize) -> Option<usize> {
    let fake = Fake::new(user, silent_at);
    let silent = Arc::clone(&fake.silent);
    let mut child = user.kleya(args).spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut serving = if args.contains(&"launch") {
        tokio::spawn(fake.serve_launch())
    } else {
        tokio::spawn(fake.serve())
    };
    let served = tokio::select! {
        () = silent.notified() => None,
        steps = &mut serving => Some(steps.unwrap()),
        () = tokio::time::sleep(LIMIT) => panic!("{args:?} does not reach step {silent_at}"),
    };
    if served.is_none() {
        interrupt(&child);
    }
    let status = tokio::time::timeout(LIMIT, child.wait()).await;
    let status = status.unwrap_or_else(|_| panic!("{args:?} goes on at step {silent_at}"));
    let mut said = String::new();
    stderr.read_to_string(&mut said).await.unwrap();
    let code = status.unwrap().code();
    if let Some(steps) = served {
        assert_eq!(code, Some(0), "{args:?}: {said}");
        assert_eq!(steps, silent_at);
        return served;
    }
    end_serving(serving).await;
    assert_eq!(code, Some(130), "{args:?} at step {silent_at}: {said}");
    let expected = match args[0] {
        // The Node may complete the change, which the command cannot know.
        "library" => "interrupted at node 'box-1', which may still complete the change",
        _ => "cancelled: box-1",
    };
    assert!(said.contains(expected), "{said}");
    None
}

/// [`interrupt_at`] each step at which the Node can fall silent. Returns the number of steps,
/// after which the command came to its end.
async fn interrupt_everywhere(user: &User, args: &[&str], left: impl Fn(usize)) -> usize {
    for silent_at in 0.. {
        if let Some(steps) = interrupt_at(user, args, silent_at).await {
            return steps;
        }
        left(silent_at);
    }
    unreachable!()
}

/// What the plugin answers before `kleya launch` starts anything.
fn settling() -> [Value; 2] {
    let backend = json!({
        "name": "metal", "node_kind": "bare-metal", "enrollment_modes": ["secret"],
        "markets": [], "spaces": "mount",
    });
    [
        json!({"kind": "provider-info", "id": 0, "info": {
            "provider": "mock", "protocol": "node-provider/v1", "version": "1",
            "backends": [backend],
        }}),
        json!({
            "kind": "preflight", "id": 0, "scope": "lab", "backend": "metal",
            "enrollment": "secret", "delivery_key": "key",
        }),
    ]
}

/// The plugin looks for the name, describes itself, or settles the launch, and nobody answers.
#[tokio::test]
async fn an_interrupt_ends_a_launch_that_waits_for_the_plugin_to_settle_it() {
    for answered in 0..3 {
        let user = User::new();
        // The name is free.
        fs::remove_dir_all(user.path("bindings")).unwrap();
        let nodes = json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []});
        let answers = [nodes].into_iter().chain(settling()).take(answered);
        let answers = answers.map(|answer| format!("read -r _; echo '{answer}'\n"));
        let script = format!(
            "#!/bin/sh\n{}read -r _; : > asked\nread -r line; echo \"$line\" > then\n",
            answers.collect::<String>()
        );
        let provider = user.path("bin/kleya-node-mock");
        fs::write(&provider, script).unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        let args = ["--provider", "mock", "launch", "--name", NODE];
        let child = user.kleya(&args).spawn().unwrap();
        let asked = async {
            while !user.path("asked").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(LIMIT, asked).await.unwrap();
        interrupt(&child);
        let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
        let ended = ended.expect("goes on").unwrap();
        let said = String::from_utf8(ended.stderr).unwrap();
        assert_eq!(ended.status.code(), Some(130), "{said}");
        assert!(said.contains("cancelled: box-1"), "{said}");
        // The plugin is told, and gets no request to launch.
        let then = fs::read_to_string(user.path("then")).unwrap();
        assert!(then.contains(r#""kind":"cancel""#), "{then}");
    }
}

/// The answer of `kleyad`, the last one before the launch, and the interrupt arrive together.
#[tokio::test]
async fn an_interrupt_just_before_the_launch_starts_nothing() {
    let user = User::new();
    fs::remove_dir_all(user.path("bindings")).unwrap();
    let nodes = json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []});
    let answers = [nodes].into_iter().chain(settling());
    let answers = answers.map(|answer| format!("read -r _; echo '{answer}'\n"));
    let script = format!(
        "#!/bin/sh\n{}read -r line; echo \"$line\" > then\n",
        answers.collect::<String>()
    );
    let provider = user.path("bin/kleya-node-mock");
    fs::write(&provider, script).unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let fake = Fake::new(&user, usize::MAX);
    let args = ["--provider", "mock", "launch", "--name", NODE];
    let child = user.kleya(&args).spawn().unwrap();
    let mut bus = fake.bus.accept().await;
    let _hello: BusHello = read_frame(&mut bus).await.unwrap();
    let asked: BusRequest = read_frame(&mut bus).await.unwrap();
    assert_eq!(asked, BusRequest::HostInfo);

    signal(&child, Signal::STOP);
    interrupt(&child);
    write_frame(&mut bus, &own_host_info()).await.unwrap();
    signal(&child, Signal::CONT);
    let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
    let ended = ended.expect("goes on").unwrap();
    let said = String::from_utf8(ended.stderr).unwrap();
    assert_eq!(ended.status.code(), Some(130), "{said}");
    let then = fs::read_to_string(user.path("then")).unwrap_or_default();
    assert!(!then.contains("launch"), "{then}");
}

/// Also while it pauses between two attempts, and while it waits for a Node that is not ready.
#[tokio::test]
async fn an_interrupt_ends_a_launch_wherever_it_waits() {
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": NODE, "name": "new", "state": "running",
        "managed": true, "backend": "metal", "node_kind": "bare-metal",
    });
    let [info, ready] = settling();
    let answers = [
        json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []}),
        info,
        ready,
        json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node}),
        json!({"kind": "node", "id": 0, "node": node}),
    ];
    let answers = answers.map(|answer| format!("read -r _; echo '{answer}'\n"));
    let args = [
        "--provider",
        "mock",
        "launch",
        "--name",
        NODE,
        "--machine",
        "machine.json",
    ];
    for silent_at in 0.. {
        let user = User::new();
        fs::remove_dir_all(user.path("bindings")).unwrap();
        let provider = user.path("bin/kleya-node-mock");
        fs::write(&provider, format!("#!/bin/sh\n{}", answers.concat())).unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        if let Some(steps) = interrupt_at(&user, &args, silent_at).await {
            // One for `kleyad`, three to pair, two times eight until the Node is ready, and ten
            // for the machine settings.
            assert_eq!(steps, 30);
            return;
        }
    }
}

#[tokio::test]
async fn an_interrupt_ends_the_look_for_the_release_before_anything_is_launched() {
    // A build with uncommitted changes has no release, so it does not look for one.
    if !LOCAL_REVISION.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let user = User::new();
    let config = fs::read_to_string(user.path("config.toml")).unwrap();
    let config = config.strip_prefix(MOCK_ARTIFACTS).unwrap();
    fs::write(user.path("config.toml"), config).unwrap();
    let provider = user.path("bin/kleya-node-mock");
    fs::write(&provider, "#!/bin/sh\n: > started\n").unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("https://{}", server.local_addr().unwrap());
    let mut launch = user.kleya(&["--provider", "mock", "launch", "--name", "new"]);
    let child = launch.env("KLEYA_UPDATE_API_URL", api).spawn().unwrap();
    // The server says nothing.
    let asked = tokio::time::timeout(LIMIT, server.accept()).await;
    let _silent = asked.expect("does not ask for the release").unwrap();
    interrupt(&child);
    let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
    let ended = ended.expect("goes on").unwrap();
    let said = String::from_utf8(ended.stderr).unwrap();
    assert_eq!(ended.status.code(), Some(130), "{said}");
    assert!(said.contains("cancelled: new"), "{said}");
    assert!(!user.path("started").exists(), "the provider was started");
}

#[tokio::test]
async fn an_interrupt_ends_a_program_or_the_wait_for_it() {
    let user = User::new();
    for args in [
        &["node", "exec", NODE, "--", "true"][..],
        &["node", "harness", NODE, "--", "true"],
        &["node", "exec", NODE, "--ignore-readiness", "--", "true"],
    ] {
        // Six of the session, ten of the program with its streams, and one of the end.
        assert_eq!(interrupt_everywhere(&user, args, |_| {}).await, 17);
    }
    let terminal = ["node", "terminal", NODE, "--", "true"];
    assert_eq!(interrupt_everywhere(&user, &terminal, |_| {}).await, 8);
}

#[tokio::test]
async fn an_interrupt_ends_configure_and_apply() {
    let user = User::new();
    let configure = ["node", "configure", NODE, "machine.json"];
    assert_eq!(interrupt_everywhere(&user, &configure, |_| {}).await, 10);
    let apply = ["node", "apply", NODE, "job.json"];
    assert_eq!(interrupt_everywhere(&user, &apply, |_| {}).await, 19);
}

#[tokio::test]
async fn an_interrupt_ends_what_is_asked_about_a_task() {
    let user = User::new();
    // Six of the session, seven of the streams, two about the task, and two of the end.
    for follow in [&["--follow"][..], &[]] {
        let log = [&["task", "log", NODE, "3fa91c02"][..], follow].concat();
        assert_eq!(interrupt_everywhere(&user, &log, |_| {}).await, 17);
    }
    for change in ["stop", "remove"] {
        let change = ["task", change, NODE, "3fa91c02"];
        assert_eq!(interrupt_everywhere(&user, &change, |_| {}).await, 8);
    }
}

#[tokio::test]
async fn an_interrupt_ends_a_change_of_the_library() {
    let user = User::new();
    fs::create_dir(user.path("team")).unwrap();
    let library = "version = 1\nname = \"team\"\n[mcp.docs]\nurl = \"https://example.com\"\n";
    fs::write(user.path("team/library.toml"), library).unwrap();
    // Six of the session, two of the bundle, one of the report and one of the end.
    let attach = ["library", "attach", "./team", "--node", NODE];
    assert_eq!(interrupt_everywhere(&user, &attach, |_| {}).await, 10);
    let detach = ["library", "detach", "--node", NODE];
    assert_eq!(interrupt_everywhere(&user, &detach, |_| {}).await, 8);
}

#[tokio::test]
async fn an_interrupt_ends_the_wait_for_a_node_that_lists_or_disables_a_capability() {
    let user = User::new();
    for (args, may_change) in [
        (&["cap", "list", "--node", NODE][..], false),
        (&["cap", "disable", "nodes", "--node", NODE], true),
    ] {
        let kleyad = PrivateUnixListener::bind(user.path("run").join(KLEYAD_SOCKET_NAME)).unwrap();
        let child = user.kleya(args).spawn().unwrap();
        let asked = async {
            let mut bus = kleyad.accept().await;
            let _hello: BusHello = read_frame(&mut bus).await.unwrap();
            let request: BusRequest = read_frame(&mut bus).await.unwrap();
            assert!(matches!(request, BusRequest::RemoteCoreRequest { .. }));
            bus
        };
        let _unanswered = tokio::time::timeout(LIMIT, asked).await.unwrap();
        interrupt(&child);
        let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
        let ended = ended
            .unwrap_or_else(|_| panic!("{args:?} goes on"))
            .unwrap();
        let said = String::from_utf8(ended.stderr).unwrap();
        assert_eq!(ended.status.code(), Some(130), "{args:?}: {said}");
        assert!(said.contains("cancelled: box-1"), "{said}");
        let still = "if box-1 has the request, it still disables 'nodes'";
        assert_eq!(said.contains(still), may_change, "{said}");
    }
}

/// `kleya` waits for the `kleyad` that it has started before it asks the first Node.
#[tokio::test]
async fn an_interrupt_ends_the_wait_of_a_status_for_kleyad() {
    let user = User::new();
    let kleyad = user.path("bin/kleyad");
    fs::write(&kleyad, "#!/bin/sh\n: > \"$HOME/started\"\nexec sleep 8\n").unwrap();
    fs::set_permissions(&kleyad, fs::Permissions::from_mode(0o700)).unwrap();
    let child = user.kleya(&["library", "status"]).spawn().unwrap();
    while !user.path("started").exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = Instant::now();
    interrupt(&child);
    let output = child.wait_with_output().await.unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{said}");
    assert!(started.elapsed() < Duration::from_secs(3), "{said}");
}

fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap();
    entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[tokio::test]
async fn an_interrupt_ends_a_copy_and_leaves_no_file_half_done() {
    let user = User::new();
    let upload = ["node", "copy", NODE, "large", ":there"];
    assert_eq!(interrupt_everywhere(&user, &upload, |_| {}).await, 12);

    let files = user.path("files");
    let untouched = |step| assert_eq!(names(&files), Vec::<String>::new(), "{step}");
    let download = ["node", "copy", NODE, ":there", "files/here"];
    assert_eq!(interrupt_everywhere(&user, &download, untouched).await, 16);
    assert_eq!(fs::read(files.join("here")).unwrap(), REMOTE_BYTES);

    // What has arrived is kept for the next attempt.
    fs::remove_file(files.join("here")).unwrap();
    let kept = |_| assert_eq!(names(&files), ["here.kleya-part"]);
    let resume = [&download[..], &["--resume"]].concat();
    assert_eq!(interrupt_everywhere(&user, &resume, kept).await, 16);
    assert_eq!(names(&files), ["here"]);
}

/// The partial file is hashed before anything is asked, without any wait for the Node.
#[tokio::test]
async fn an_interrupt_ends_the_hashing_of_a_partial_file() {
    // Holes that take far longer than the limit to hash, and no space.
    const PART_BYTES: u64 = 1 << 38;
    let user = User::new();
    let part = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(user.path("files/here.kleya-part"))
        .unwrap();
    part.set_len(PART_BYTES).unwrap();
    let args = ["node", "copy", NODE, ":there", "files/here", "--resume"];
    let mut child = user.kleya(&args).spawn().unwrap();
    let locked = async {
        while part.try_lock().is_ok() {
            part.unlock().unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(LIMIT, locked).await.unwrap();
    interrupt(&child);
    let status = tokio::time::timeout(LIMIT, child.wait()).await;
    let status = status.expect("the file is hashed to its end").unwrap();
    assert_eq!(status.code(), Some(130));
    assert_eq!(part.metadata().unwrap().len(), PART_BYTES);
}

/// The program has ended, and the command still waits for `kleyad`.
#[tokio::test]
async fn an_interrupt_does_not_hide_that_memory_ran_out() {
    let user = User::new();
    let said = "memory ran out: the kernel ended 1 process of this session, because the machine \
                had no memory left. The program ended with status 137\r\n";
    // The last step of each.
    for (args, silent_at) in [
        (
            &["node", "exec", NODE, "--memory", "1GiB", "--", "x"][..],
            16,
        ),
        (&["node", "apply", NODE, "job.json"], 18),
        (&["connect", NODE], 13),
    ] {
        let pty = nix::pty::openpty(None, None).unwrap();
        let end = || Stdio::from(pty.slave.try_clone().unwrap());
        let mut fake = Fake::new(&user, silent_at);
        fake.last = NodeFrame::Finished {
            status: 137,
            memory: Some(MemoryShortage {
                ended: 1,
                scope: ShortageScope::Machine,
                limit_bytes: None,
            }),
        };
        let silent = Arc::clone(&fake.silent);
        let mut command = user.kleya(args);
        command.stdin(end()).stdout(end()).stderr(end());
        let mut child = command.spawn().unwrap();
        drop(command);
        let serving = tokio::spawn(fake.serve());
        let wait = tokio::time::timeout(LIMIT, silent.notified()).await;
        wait.unwrap_or_else(|_| panic!("{args:?} does not reach step {silent_at}"));
        interrupt(&child);
        let status = tokio::time::timeout(LIMIT, child.wait()).await.unwrap();
        assert_eq!(status.unwrap().code(), Some(130), "{args:?}");
        end_serving(serving).await;
        let last = "cancelled: box-1\r\n";
        let shown = read_terminal(pty.master, last).await;
        // The line feed has a carriage return, so the terminal was no longer raw.
        assert_eq!(shown.matches(said).count(), 1, "{args:?}: {shown:?}");
        assert!(shown.ends_with(last), "{args:?}: {shown:?}");
    }
}

/// What a terminal shows up to the line `last`. One read can return less than was written.
async fn read_terminal(master: OwnedFd, last: &str) -> String {
    nix::fcntl::fcntl(
        &master,
        nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
    )
    .unwrap();
    let mut master = fs::File::from(master);
    let (began, mut shown) = (Instant::now(), Vec::new());
    while !shown.ends_with(last.as_bytes()) {
        let mut bytes = [0; 4096];
        match master.read(&mut bytes) {
            Ok(count) => shown.extend_from_slice(&bytes[..count]),
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock),
        }
        let text = String::from_utf8_lossy(&shown);
        assert!(began.elapsed() < LIMIT, "no {last:?}: {text:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    String::from_utf8(shown).unwrap()
}

/// Ctrl-C is an interrupt until the program runs. Then it is a key like any other.
#[tokio::test]
async fn the_terminal_is_raw_only_while_the_program_runs() {
    let user = User::new();
    for args in [
        &["connect", NODE][..],
        &["connect", NODE, "--ignore-readiness"],
        &["node", "harness", "--pty", NODE, "--", "true"],
    ] {
        for silent_at in 0..13 {
            let pty = nix::pty::openpty(None, None).unwrap();
            let end = || Stdio::from(pty.slave.try_clone().unwrap());
            let before = settings(&pty.slave);
            assert!(before.3.contains(LocalFlags::ISIG));
            let fake = Fake::new(&user, silent_at);
            let silent = Arc::clone(&fake.silent);
            let mut command = user.kleya(args);
            let mut child = command.stdin(end()).stdout(end()).spawn().unwrap();
            let serving = tokio::spawn(fake.serve());
            let wait = tokio::time::timeout(LIMIT, silent.notified()).await;
            wait.unwrap_or_else(|_| panic!("{args:?} does not reach step {silent_at}"));
            let is_raw = |terminal: &OwnedFd| !settings(terminal).3.contains(LocalFlags::ISIG);
            // Six steps of the session and five of the streams come before the program runs.
            if silent_at < 11 {
                assert!(!is_raw(&pty.slave), "{args:?} at step {silent_at}");
            } else {
                let raw = async {
                    while !is_raw(&pty.slave) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let raw = tokio::time::timeout(LIMIT, raw).await;
                raw.unwrap_or_else(|_| panic!("the terminal does not become raw"));
            }
            interrupt(&child);
            let status = tokio::time::timeout(LIMIT, child.wait()).await;
            let status = status.unwrap_or_else(|_| panic!("{args:?} goes on at {silent_at}"));
            assert_eq!(status.unwrap().code(), Some(130), "step {silent_at}");
            assert_eq!(settings(&pty.slave), before);
            end_serving(serving).await;
        }
    }
}

/// A program runs in a raw terminal, and somebody ends `kleya` itself.
#[tokio::test]
async fn the_terminal_is_restored_if_kleya_is_told_to_end() {
    let user = User::new();
    for signal in [Signal::TERM, Signal::HUP] {
        for silent_at in [11, 12] {
            let pty = nix::pty::openpty(None, None).unwrap();
            let end = || Stdio::from(pty.slave.try_clone().unwrap());
            let before = settings(&pty.slave);
            let fake = Fake::new(&user, silent_at);
            let mut command = user.kleya(&["connect", NODE]);
            let mut child = command.stdin(end()).stdout(end()).spawn().unwrap();
            let serving = tokio::spawn(fake.serve());
            let raw = async {
                while settings(&pty.slave) == before {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(LIMIT, raw).await.unwrap();
            let pid = i32::try_from(child.id().unwrap()).unwrap();
            kill_process(Pid::from_raw(pid).unwrap(), signal).unwrap();
            let status = tokio::time::timeout(LIMIT, child.wait()).await.unwrap();
            let status = status.unwrap();
            assert_eq!(settings(&pty.slave), before, "{signal:?}");
            assert_eq!(status.code(), Some(128 + signal.as_raw()));
            end_serving(serving).await;
        }
    }
}

/// Without a terminal to restore, a signal that the caller has `kleya` ignore stays ignored.
#[tokio::test]
async fn a_program_without_a_terminal_survives_a_hangup_under_nohup() {
    let user = User::new();
    let fake = Fake::new(&user, 15);
    let silent = Arc::clone(&fake.silent);
    let kleya = user.kleya(&["node", "exec", NODE, "--", "true"]);
    let mut command = Command::new("nohup");
    let kleya = kleya.as_std();
    command.arg(kleya.get_program()).args(kleya.get_args());
    for (name, value) in kleya.get_envs() {
        command.env(name, value.unwrap());
    }
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command.stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let serving = tokio::spawn(fake.serve());
    let wait = tokio::time::timeout(LIMIT, silent.notified()).await;
    wait.unwrap();
    let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
    kill_process(pid, Signal::HUP).unwrap();
    let ended = tokio::time::timeout(Duration::from_millis(300), child.wait()).await;
    assert!(ended.is_err(), "{ended:?}");
    interrupt(&child);
    let status = tokio::time::timeout(LIMIT, child.wait()).await.unwrap();
    assert_eq!(status.unwrap().code(), Some(130));
    end_serving(serving).await;
}

/// `kleyad` is started for the command and never answers.
#[tokio::test]
async fn an_interrupt_ends_the_wait_for_kleyad() {
    let user = User::new();
    let (kleyad, started) = (user.path("bin/kleyad"), user.path("started"));
    // It ends with the test.
    let script = format!(
        "#!/bin/sh\n: > '{0}'\nwhile [ -e '{0}' ]; do sleep 0.1; done\n",
        started.display()
    );
    fs::write(&kleyad, script).unwrap();
    fs::set_permissions(&kleyad, fs::Permissions::from_mode(0o700)).unwrap();
    let child = user.kleya(&["node", "exec", NODE, "--", "true"]);
    let child = { child }.spawn().unwrap();
    while !started.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    interrupt(&child);
    let out = child.wait_with_output().await.unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(130), "{said}");
}

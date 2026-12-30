//! A real `kleyad` with a paired controller, for tests that run the binary `kleya-noded`.

use kleya_core::{AlpnName, CapabilityName};
use kleya_ipc::{read_frame, write_frame};
use kleya_net::{
    identity::HostIdentity,
    peers::{CoreRegistration, PeerRole},
    router::{forward_capability_control, BusRouter, BusServer},
    transport::{bind_endpoint, dial_alpn},
};
use node_core::{
    library::LibraryReport, NodeControlReply, NodeFrame, NodeRequest, Payload, RemoteArgv,
    RunCredentialsId, StreamRole, TaskId, TaskNote, TaskStatus, TaskUntil, TerminalSize,
};
use node_daemon::LOCAL_REVISION;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// Longest time for one step of a test.
pub const STEP_LIMIT: Duration = Duration::from_secs(20);
const OUTPUT_BYTES_MAX: usize = 1 << 20;

/// What a program left behind.
#[derive(Debug)]
#[allow(dead_code)] // Not every test file reads all of it.
pub struct Ended {
    pub frame: NodeFrame,
    pub stdout: String,
    pub stderr: String,
}

/// A program that runs. Dropping it ends its session.
pub struct Running {
    connection: iroh::endpoint::Connection,
    control: (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
    pub input: iroh::endpoint::SendStream,
    outputs: Vec<JoinHandle<String>>,
}

impl Running {
    /// Wait until the program ends.
    pub async fn ended(mut self) -> Ended {
        // At the end of the input, a terminal shows a line feed.
        if self.outputs.len() == 2 {
            self.input.finish().unwrap();
        }
        let frame = read_frame(&mut self.control.1);
        let frame = tokio::time::timeout(STEP_LIMIT, frame).await;
        let mut texts = Vec::new();
        for output in self.outputs {
            texts.push(output.await.unwrap());
        }
        self.connection.close(0u32.into(), b"done");
        Ended {
            frame: frame.expect("the program goes on").unwrap(),
            stdout: texts.remove(0),
            stderr: texts.pop().unwrap_or_default(),
        }
    }
}

/// The host of a Node and its controller, without `kleya-noded`.
pub struct Host {
    tmp: tempfile::TempDir,
    router: Arc<BusRouter>,
    endpoint: iroh::Endpoint,
    controller: iroh::Endpoint,
    _paired: (CoreRegistration, iroh::endpoint::Connection),
    cancel: CancellationToken,
    serving: JoinHandle<kleya_core::Result<()>>,
    operations: AtomicU64,
}

/// What a Node has answered about tasks.
#[derive(Debug)]
#[allow(dead_code)] // Not every test file reads it.
pub struct Answered {
    /// How the tasks are.
    pub tasks: Vec<TaskStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub last: NodeFrame,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A request whose input has not been opened yet.
pub struct Announced {
    connection: iroh::endpoint::Connection,
    control: (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
}

impl Announced {
    /// Open the input, and return the first answer.
    #[allow(dead_code)] // Not every test file does.
    pub async fn answer(mut self) -> NodeFrame {
        let mut input = self.connection.open_uni().await.unwrap();
        input.write_u8(StreamRole::Input.as_u8()).await.unwrap();
        input.finish().unwrap();
        let answer = tokio::time::timeout(STEP_LIMIT, read_frame(&mut self.control.1)).await;
        answer.expect("an answer").unwrap()
    }
}

impl Host {
    pub async fn start() -> Self {
        // The path of a socket has to be short.
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        for name in ["home", "state"] {
            std::fs::create_dir(tmp.path().join(name)).unwrap();
        }
        let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(tmp.path().join("state"), private).unwrap();
        let core = || vec![AlpnName::core_v1().as_bytes().to_vec()];
        let identity = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let endpoint = bind_endpoint(identity.transport.clone(), core(), true);
        let endpoint = endpoint.await.unwrap();
        let router = BusRouter::new(endpoint.clone(), identity, LOCAL_REVISION.into());
        let router = Arc::new(router);
        let server = BusServer::bind(&tmp.path().join("run"), Arc::clone(&router), None).unwrap();
        let cancel = CancellationToken::new();
        let serving = tokio::spawn(server.run(cancel.clone()));

        let identity = HostIdentity::generate_ephemeral().unwrap();
        let controller = bind_endpoint(identity.transport.clone(), core(), true);
        let controller = controller.await.unwrap();
        let alpn = AlpnName::core_v1();
        let dial = dial_alpn(router.endpoint(), controller.addr(), &alpn);
        let accept = async { controller.accept().await.unwrap().await.unwrap() };
        let (dialed, accepted) = tokio::join!(dial, accept);
        let role = router.register_core_session(&dialed.unwrap(), PeerRole::Controller);
        Self {
            _paired: (role.unwrap(), accepted),
            tmp,
            router,
            endpoint,
            controller,
            cancel,
            serving,
            operations: AtomicU64::new(1),
        }
    }

    /// End the bus of `kleyad` with all sessions, and serve it again.
    #[allow(dead_code)] // Not every test file does.
    pub async fn restart_bus(&mut self) {
        self.cancel.cancel();
        (&mut self.serving).await.unwrap().unwrap();
        let router = Arc::clone(&self.router);
        let server = BusServer::bind(&self.path("run"), router, None).unwrap();
        self.cancel = CancellationToken::new();
        self.serving = tokio::spawn(server.run(self.cancel.clone()));
        self.wait_until_registered(true).await;
    }

    /// The controller revokes the Node, as `kleyad` tells its capabilities.
    #[allow(dead_code)] // Not every test file does.
    pub fn revoke(&self) {
        self.router.tell_controller_revoked();
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// The arguments with which `kleya-noded` serves this host.
    #[allow(dead_code)] // Not every test file does.
    pub fn serve_arguments(&self) -> Vec<String> {
        let path = |name: &str| self.path(name).to_str().unwrap().to_owned();
        let options = ["--state-dir", "--run-dir", "--home-dir"];
        let values = ["state", "run", "home"].map(path);
        let pairs = options.iter().map(|o| (*o).to_owned()).zip(values);
        let pairs = pairs.flat_map(|(option, value)| [option, value]);
        std::iter::once("serve".to_owned()).chain(pairs).collect()
    }

    fn is_registered(&self) -> bool {
        let nodes = CapabilityName::new("nodes").unwrap();
        self.router.find_capability(&nodes, "default").is_some()
    }

    pub async fn wait_until_registered(&self, registered: bool) {
        wait_for("the registration", || self.is_registered() == registered).await;
    }

    pub async fn begin(&self, request: NodeRequest) -> Running {
        let terminal = matches!(
            request,
            NodeRequest::Shell { .. } | NodeRequest::Run { pty: Some(_), .. }
        );
        let (connection, mut tx, rx) = self.session().await;
        write_frame(&mut tx, &self.start_frame(request))
            .await
            .unwrap();
        let mut input = connection.open_uni().await.unwrap();
        input.write_u8(StreamRole::Input.as_u8()).await.unwrap();
        let mut outputs = Vec::new();
        for _ in 0..if terminal { 1 } else { 2 } {
            let opened = tokio::time::timeout(STEP_LIMIT, connection.accept_uni()).await;
            let mut stream = opened.expect("the Node opens no stream").unwrap();
            let role = StreamRole::from_u8(stream.read_u8().await.unwrap()).unwrap();
            let read = async move {
                let bytes = stream.read_to_end(OUTPUT_BYTES_MAX).await.unwrap();
                String::from_utf8(bytes).unwrap()
            };
            outputs.push((role.as_u8(), tokio::spawn(read)));
        }
        outputs.sort_by_key(|(role, _)| *role);
        Running {
            connection,
            control: (tx, rx),
            input,
            outputs: outputs.into_iter().map(|(_, read)| read).collect(),
        }
    }

    async fn session(&self) -> Session {
        let alpn = AlpnName::node_v1();
        let connection = dial_alpn(&self.controller, self.endpoint.addr(), &alpn);
        let connection = connection.await.unwrap();
        let (mut tx, mut rx) = connection.open_bi().await.unwrap();
        tx.write_u8(u8::try_from(LOCAL_REVISION.len()).unwrap())
            .await
            .unwrap();
        tx.write_all(LOCAL_REVISION.as_bytes()).await.unwrap();
        let mut revision = vec![0; usize::from(rx.read_u8().await.unwrap())];
        rx.read_exact(&mut revision).await.unwrap();
        write_frame(&mut tx, &NodeFrame::Check).await.unwrap();
        let ready: NodeFrame = read_frame(&mut rx).await.unwrap();
        // A test of a Node that is not ready asks for that itself.
        assert!(matches!(ready, NodeFrame::Ready { .. }), "{ready:?}");
        (connection, tx, rx)
    }

    fn start_frame(&self, request: NodeRequest) -> NodeFrame {
        let number = self.operations.fetch_add(1, Ordering::Relaxed);
        let id = format!("{number:064x}");
        NodeFrame::Start {
            id,
            request,
            ignore_readiness: false,
        }
    }

    /// Send `argv` without the input that it waits for.
    #[allow(dead_code)] // Not every test file does.
    pub async fn announce(&self, argv: &[&str]) -> Announced {
        let (connection, mut tx, rx) = self.session().await;
        let start = self.start_frame(run_request(argv));
        write_frame(&mut tx, &start).await.unwrap();
        // The Node opens these before it waits for the input.
        for _ in 0..2 {
            drop(connection.accept_uni().await.unwrap());
        }
        Announced {
            connection,
            control: (tx, rx),
        }
    }

    /// Run `argv` with the operation ID of the last request.
    #[allow(dead_code)] // Not every test file does.
    pub async fn begin_repeated(&self, argv: &[&str]) -> Running {
        self.operations.fetch_sub(1, Ordering::Relaxed);
        self.begin_run(argv).await
    }

    /// Send `request` with the operation ID of the last one, and return the answer, if any.
    #[allow(dead_code)] // Not every test file does.
    pub async fn repeat(&self, request: NodeRequest) -> kleya_core::Result<NodeFrame> {
        self.operations.fetch_sub(1, Ordering::Relaxed);
        let (_connection, mut tx, mut rx) = self.session().await;
        write_frame(&mut tx, &self.start_frame(request)).await?;
        let answer = tokio::time::timeout(STEP_LIMIT, read_frame(&mut rx)).await;
        answer.expect("the session goes on")
    }

    pub async fn begin_run(&self, argv: &[&str]) -> Running {
        self.begin(run_request(argv)).await
    }

    pub async fn run(&self, argv: &[&str]) -> Ended {
        self.begin_run(argv).await.ended().await
    }

    /// Run `script` in Bash with a limit of its own.
    #[allow(dead_code)] // Not every test file does.
    pub async fn limited(&self, script: &str, limit: &str) -> Ended {
        let mut request = run_request(&["/bin/bash", "-c", script]);
        let NodeRequest::Run { memory, .. } = &mut request else {
            unreachable!("it runs a program");
        };
        *memory = Some(limit.parse().unwrap());
        self.begin(request).await.ended().await
    }

    /// Run a shell script to its end.
    #[allow(dead_code)] // Not every test file does.
    pub async fn sh(&self, script: &str) -> Ended {
        self.run(&["/bin/sh", "-c", script]).await
    }

    /// Replace the machine settings, and return the answer.
    #[allow(dead_code)] // Not every test file does.
    pub async fn configure(&self, document: &str) -> NodeFrame {
        let (connection, mut tx, mut rx) = self.session().await;
        let payload = Payload::from_bytes(document.as_bytes()).unwrap();
        let start = self.start_frame(NodeRequest::Configure { document: payload });
        write_frame(&mut tx, &start).await.unwrap();
        let mut stream = connection.open_uni().await.unwrap();
        stream.write_u8(StreamRole::Machine.as_u8()).await.unwrap();
        stream.write_all(document.as_bytes()).await.unwrap();
        stream.finish().unwrap();
        read_frame(&mut rx).await.unwrap()
    }

    /// Send a request about the Library, with its bundle if it has one, and return the report.
    #[allow(dead_code)] // Not every test file does.
    pub async fn library(&self, request: NodeRequest, bundle: Option<&[u8]>) -> LibraryReport {
        let (connection, mut tx, mut rx) = self.session().await;
        write_frame(&mut tx, &self.start_frame(request))
            .await
            .unwrap();
        if let Some(bundle) = bundle {
            let mut stream = connection.open_uni().await.unwrap();
            stream.write_u8(StreamRole::Library.as_u8()).await.unwrap();
            stream.write_all(bundle).await.unwrap();
            stream.finish().unwrap();
        }
        match read_frame(&mut rx).await.unwrap() {
            NodeFrame::Library { report } => report,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    /// Run a job with these commands, no script and this limit, and return its last frame.
    #[allow(dead_code)] // Not every test file does.
    pub async fn apply(&self, commands: &[&[&str]], memory: Option<&str>) -> NodeFrame {
        let job = serde_json::json!({"version": 1, "commands": commands}).to_string();
        let request = NodeRequest::Apply {
            document: Payload::from_bytes(job.as_bytes()).unwrap(),
            script: None,
            memory: memory.map(|size| size.parse().unwrap()),
            credentials: None,
        };
        self.job(request, &job, None).await.0
    }

    /// Run a job, and return its last frame and all its output.
    #[allow(dead_code)] // Not every test file does.
    pub async fn job(
        &self,
        request: NodeRequest,
        job: &str,
        script: Option<&str>,
    ) -> (NodeFrame, String) {
        let (connection, mut tx, mut rx) = self.session().await;
        let start = self.start_frame(request);
        write_frame(&mut tx, &start).await.unwrap();
        for (role, text) in [(StreamRole::Job, Some(job)), (StreamRole::Script, script)] {
            let Some(text) = text else { continue };
            let mut stream = connection.open_uni().await.unwrap();
            stream.write_u8(role.as_u8()).await.unwrap();
            stream.write_all(text.as_bytes()).await.unwrap();
            stream.finish().unwrap();
        }
        let mut shown = String::new();
        loop {
            match read_frame(&mut rx).await.unwrap() {
                NodeFrame::Step { .. } => {
                    for _ in 0..2 {
                        let mut output = connection.accept_uni().await.unwrap();
                        // The first byte is the role.
                        let bytes = output.read_to_end(OUTPUT_BYTES_MAX).await.unwrap();
                        shown.push_str(std::str::from_utf8(&bytes[1..]).unwrap());
                    }
                }
                NodeFrame::StepDone => {
                    write_frame(&mut tx, &NodeFrame::Drained).await.unwrap();
                }
                last => return (last, shown),
            }
        }
    }

    /// Start `argv` through the configured terminal adapter, and return the answer.
    #[allow(dead_code)] // Not every test file does.
    pub async fn terminal(&self, argv: &[&str]) -> NodeFrame {
        self.terminal_with(argv, None).await
    }

    /// The same, with the secrets that `credentials` names.
    #[allow(dead_code)] // Not every test file does.
    pub async fn terminal_with(
        &self,
        argv: &[&str],
        credentials: Option<RunCredentialsId>,
    ) -> NodeFrame {
        let (_connection, mut tx, mut rx) = self.session().await;
        let request = NodeRequest::Terminal {
            argv: arguments(argv),
            credentials,
        };
        write_frame(&mut tx, &self.start_frame(request))
            .await
            .unwrap();
        read_frame(&mut rx).await.unwrap()
    }

    /// The ID of the next task that is started.
    #[allow(dead_code)] // Not every test file does.
    pub fn next_task(&self) -> TaskId {
        let number = self.operations.fetch_add(1, Ordering::Relaxed);
        TaskId::new(format!("{number:08x}")).unwrap()
    }

    /// Send a request about tasks, and return everything that comes back.
    #[allow(dead_code)] // Not every test file does.
    pub async fn ask_tasks(&self, op_id: String, request: NodeRequest, input: &[u8]) -> Answered {
        let session = self.session().await;
        ask_tasks_in(session, op_id, request, input).await
    }

    /// Open a session now, and send a request about tasks in it later.
    #[allow(dead_code)] // Not every test file does.
    pub async fn task_session(&self) -> Session {
        self.session().await
    }

    /// Start `argv` as a task, and return its ID and the answer.
    #[allow(dead_code)] // Not every test file does.
    pub async fn try_task(&self, argv: &[&str], input: &[u8]) -> (TaskId, NodeFrame) {
        let id = self.next_task();
        let request = task_request(argv, input);
        let answered = self.ask_tasks(op_id_of(&id), request, input).await;
        (id, answered.last)
    }

    /// Start `argv` as a task that must run.
    #[allow(dead_code)] // Not every test file does.
    pub async fn task(&self, argv: &[&str], input: &[u8]) -> TaskId {
        let (id, last) = self.try_task(argv, input).await;
        assert_eq!(last, NodeFrame::finished(0));
        id
    }

    /// Send a request about a task that starts nothing.
    #[allow(dead_code)] // Not every test file does.
    pub async fn about_task(&self, request: NodeRequest) -> Answered {
        let op_id = format!("{:064x}", self.operations.fetch_add(1, Ordering::Relaxed));
        self.ask_tasks(op_id, request, b"").await
    }

    /// How all tasks are.
    #[allow(dead_code)] // Not every test file does.
    pub async fn tasks(&self) -> Vec<TaskStatus> {
        let answered = self.about_task(NodeRequest::TaskList {}).await;
        assert_eq!(answered.last, NodeFrame::finished(0));
        answered.tasks
    }

    /// How one task is.
    #[allow(dead_code)] // Not every test file does.
    pub async fn task_status(&self, id: &TaskId) -> TaskStatus {
        let found = self.tasks().await.into_iter().find(|task| task.id == *id);
        found.expect("the task is there")
    }

    /// The output of a task, until it ends or as it is now.
    #[allow(dead_code)] // Not every test file does.
    pub async fn task_log(&self, id: &TaskId, until: TaskUntil) -> Answered {
        let task = id.clone();
        let answered = self.about_task(NodeRequest::TaskLog { task, until }).await;
        assert_eq!(answered.last, NodeFrame::finished(0));
        assert_eq!(answered.tasks.len(), 2);
        answered
    }

    /// End a task.
    #[allow(dead_code)] // Not every test file does.
    pub async fn stop_task(&self, id: &TaskId) {
        let task = id.clone();
        let answered = self.about_task(NodeRequest::TaskStop { task }).await;
        assert_eq!(answered.last, NodeFrame::finished(0));
    }

    /// Send `payload` to the control socket, as `kleyad` does it for a controller.
    #[allow(dead_code)] // Not every test file does.
    pub async fn control(&self, payload: &[u8]) -> NodeControlReply {
        let nodes = CapabilityName::new("nodes").unwrap();
        let found = self.router.find_capability(&nodes, "default").unwrap();
        let socket = Path::new(&found.control_socket);
        let reply = forward_capability_control(socket, payload).await.unwrap();
        serde_json::from_slice(&reply).unwrap()
    }
}

/// A connection, and the two directions of its control stream.
pub type Session = (
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
);

/// The operation that starts the task `id`.
#[allow(dead_code)] // Not every test file does.
pub fn op_id_of(id: &TaskId) -> String {
    format!("{id}{:056}", 0)
}

/// Send a request about tasks in `session`, and return everything that comes back.
#[allow(dead_code)] // Not every test file does.
pub async fn ask_tasks_in(
    (connection, mut tx, mut rx): Session,
    id: String,
    request: NodeRequest,
    input: &[u8],
) -> Answered {
    let starts = matches!(request, NodeRequest::TaskStart { .. });
    let logs = matches!(request, NodeRequest::TaskLog { .. });
    let ignore_readiness = !starts;
    let start = NodeFrame::Start {
        id,
        request,
        ignore_readiness,
    };
    write_frame(&mut tx, &start).await.unwrap();
    if starts {
        let mut stream = connection.open_uni().await.unwrap();
        stream.write_u8(StreamRole::Input.as_u8()).await.unwrap();
        // A Node that refuses the start reads none of it.
        let _ = stream.write_all(input).await;
        let _ = stream.finish();
    }
    let mut answered = Answered {
        tasks: Vec::new(),
        stdout: Vec::new(),
        stderr: Vec::new(),
        last: NodeFrame::Check,
    };
    loop {
        let frame = tokio::time::timeout(2 * STEP_LIMIT, read_frame(&mut rx)).await;
        match frame.expect("an answer").unwrap() {
            NodeFrame::Task { task } => answered.tasks.push(task),
            last => {
                answered.last = last;
                break;
            }
        }
        if logs && answered.tasks.len() == 1 {
            for _ in 0..2 {
                let mut stream = connection.accept_uni().await.unwrap();
                let role = StreamRole::from_u8(stream.read_u8().await.unwrap());
                let bytes = stream.read_to_end(32 << 20).await.unwrap();
                match role {
                    Some(StreamRole::Output) => answered.stdout = bytes,
                    Some(StreamRole::Stderr) => answered.stderr = bytes,
                    other => panic!("unexpected stream {other:?}"),
                }
            }
        }
    }
    connection.close(0u32.into(), b"done");
    answered
}

/// The start of `argv` as a task.
#[allow(dead_code)] // Not every test file does.
pub fn task_request(argv: &[&str], input: &[u8]) -> NodeRequest {
    NodeRequest::TaskStart {
        argv: arguments(argv),
        input: Payload::from_bytes(input).unwrap(),
        memory: None,
        library_env: false,
        note: TaskNote {
            argv: arguments(argv),
            space: None,
            ws: None,
            memory: None,
            input: !input.is_empty(),
            harness: false,
        },
    }
}

fn arguments(argv: &[&str]) -> RemoteArgv {
    RemoteArgv::new(argv.iter().map(|arg| (*arg).to_owned()).collect()).unwrap()
}

pub fn run_request(argv: &[&str]) -> NodeRequest {
    NodeRequest::Run {
        argv: arguments(argv),
        pty: None,
        term: None,
        zstd: false,
        memory: None,
        credentials: None,
        library_env: false,
    }
}

#[allow(dead_code)] // Not every test file does.
pub fn terminal_request(argv: &[&str], size: TerminalSize) -> NodeRequest {
    NodeRequest::Run {
        argv: arguments(argv),
        pty: Some(size),
        term: None,
        zstd: false,
        memory: None,
        credentials: None,
        library_env: false,
    }
}

/// Wait until `holds`, for at most [`STEP_LIMIT`].
pub async fn wait_for(what: &str, holds: impl Fn() -> bool) {
    let wait = async {
        while !holds() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = tokio::time::timeout(STEP_LIMIT, wait).await;
    assert!(waited.is_ok(), "waited too long for {what}");
}

/// The binary under test.
pub fn noded() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_kleya-noded"))
}

//! `kleya task` and `--detach` against a scripted local `kleyad` with several Nodes behind it.

#![allow(missing_docs, clippy::unwrap_used, clippy::panic)]

use kleya_cli::{bindings::BindingStore, bus::LOCAL_REVISION, envelope::NodeTasks};
use kleya_core::{
    limits::{
        NODES_ASKED_AT_ONCE, NODES_ASKED_SECONDS, TASKS_KEPT_MAX, TASKS_RUNNING_MAX,
        TASK_INPUT_BYTES_MAX, TASK_LOG_BYTES_MAX, TASK_NOTE_BYTES_MAX,
    },
    remote::Enrollment,
    Blake3Digest, IrohEndpointId, PluginName,
};
use kleya_ipc::{
    read_frame, write_frame, BusHello, BusRequest, BusResponse, CoreFrame, HostBinding,
    HostBindingState, NodeKind, PrivateUnixListener, StreamClaimToken, StreamDirection,
    KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use node_core::{
    NodeFrame, NodeRequest, RemoteArgv, StreamRole, TaskId, TaskNote, TaskOutput, TaskState,
    TaskStatus, TaskUntil, NO_SUCH_TASK,
};
use rustix::process::{kill_process, Pid, Signal};
use std::{
    collections::HashMap,
    fs,
    future::pending,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Output, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
    process::Command,
    sync::{oneshot, Notify},
};

const ID: &str = "3fa91c02";
/// Far more than a command needs, also on a slow machine.
const LIMIT: Duration = Duration::from_secs(30);

fn digest(c: char) -> Blake3Digest {
    Blake3Digest::new(c.to_string().repeat(64)).unwrap()
}

fn endpoint(c: char) -> IrohEndpointId {
    IrohEndpointId::new(c.to_string().repeat(64)).unwrap()
}

fn paired(node: usize) -> HostBinding {
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("manual").unwrap(),
        scope: "lab".into(),
        host_id: name(node),
        nonce: digest('1'),
        delivery_key: None,
        controller: endpoint('a'),
        // Every machine has its own.
        node_endpoint: Some(IrohEndpointId::new(format!("{:064x}", node + 1)).unwrap()),
        node_pqc: Some(digest('2')),
        pairing_key: Some(digest('3')),
        enrollment: Enrollment::Fingerprint,
        state: HostBindingState::Paired,
        revoke_acknowledged: false,
    }
}

fn name(node: usize) -> String {
    format!("box-{node:02}")
}

/// What a Node does once it has read a request.
#[derive(Clone)]
enum Script {
    /// The client asks for nothing and closes the session, because the Node is not ready.
    Nothing,
    /// Send these frames.
    Say(Vec<NodeFrame>),
    /// Take the input, and then do that.
    Start(Box<Script>),
    /// Send how a task is before and after this many bytes on stdout and stderr, and the end.
    Log(Box<[TaskStatus; 2]>, [u64; 2]),
    /// Close the session.
    Leave,
    /// Say nothing more.
    Silent,
}

struct Node {
    ready: NodeFrame,
    script: Script,
}

impl From<Script> for Node {
    fn from(script: Script) -> Self {
        let ready = NodeFrame::ready();
        Self { ready, script }
    }
}

/// The local `kleyad`. Its Nodes are `box-00`, `box-01` and so on.
struct Kleyad {
    streams: PrivateUnixListener,
    claims: Mutex<HashMap<String, oneshot::Sender<UnixStream>>>,
    tokens: AtomicUsize,
    nodes: Vec<Node>,
    /// What each session asked for, with the input that it sent.
    asked: Mutex<Vec<(NodeFrame, Vec<u8>)>>,
    /// Sessions that are open, and the most that there were.
    open: AtomicUsize,
    most: AtomicUsize,
    /// A Node falls silent.
    silent: Notify,
}

impl Kleyad {
    async fn answer(self: Arc<Self>, bus: PrivateUnixListener) {
        let claiming = Arc::clone(&self);
        let claims = async move {
            loop {
                let mut stream = claiming.streams.accept().await;
                let mut token = [0; 32];
                stream.read_exact(&mut token).await.unwrap();
                let token = token.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>();
                let claim = claiming.claims.lock().unwrap().remove(&token.concat());
                claim.unwrap().send(stream).unwrap();
            }
        };
        let accepts = async {
            loop {
                let client = bus.accept().await;
                // One that leaves ends the task of its session with a panic that nobody awaits.
                tokio::spawn(Arc::clone(&self).session(client));
            }
        };
        tokio::join!(claims, accepts);
    }

    async fn stream(&self, bus: &mut UnixStream, role: Option<StreamRole>) -> Option<UnixStream> {
        let index = self.tokens.fetch_add(1, Ordering::Relaxed);
        let token = format!("{index:064x}");
        let (claimed, claim) = oneshot::channel();
        self.claims.lock().unwrap().insert(token.clone(), claimed);
        let ready = BusResponse::StreamReady {
            session_id: "s1".into(),
            stream_id: index as u64 + if role.is_some() { 1_000_000 } else { 0 },
            direction: StreamDirection::Uni,
            role: None,
            claim_token: StreamClaimToken::new(token).unwrap(),
        };
        write_frame(bus, &ready).await.ok()?;
        let mut stream = claim.await.ok()?;
        stream.write_u8(0).await.ok()?;
        if let Some(role) = role {
            stream.write_u8(role.as_u8()).await.ok()?;
        }
        Some(stream)
    }

    async fn session(self: Arc<Self>, mut bus: UnixStream) -> Option<()> {
        let _hello: BusHello = read_frame(&mut bus).await.ok()?;
        let request: BusRequest = read_frame(&mut bus).await.ok()?;
        let BusRequest::RemoteCoreRequest { binding, .. } = request else {
            panic!("no request to a Node: {request:?}");
        };
        let index: usize = binding.host_id.strip_prefix("box-")?.parse().ok()?;
        let most = self.open.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(most, Ordering::SeqCst);
        // Long enough for all others that are asked at the same time.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let served = self.serve(&mut bus, index).await;
        self.open.fetch_sub(1, Ordering::SeqCst);
        served?;
        while let Ok(request) = read_frame::<_, BusRequest>(&mut bus).await {
            assert!(matches!(request, BusRequest::CloseSession { .. }));
            write_frame(&mut bus, &BusResponse::Ok).await.ok()?;
        }
        Some(())
    }

    async fn serve(&self, bus: &mut UnixStream, index: usize) -> Option<()> {
        let parked = BusResponse::RemoteCoreReply {
            frame: CoreFrame::Parked,
            node_revision: "rev".into(),
            binding: None,
        };
        write_frame(bus, &parked).await.ok()?;
        let _dial: BusRequest = read_frame(bus).await.ok()?;
        let opened = BusResponse::SessionOpened {
            session_id: "s1".into(),
            peer: endpoint('b'),
            channel_binding: digest('4'),
            verified_peer_pqc: Some(digest('2')),
        };
        write_frame(bus, &opened).await.ok()?;
        let _open: BusRequest = read_frame(bus).await.ok()?;
        let mut control = self.stream(bus, None).await?;
        let length = control.read_u8().await.ok()?;
        control.write_u8(length).await.ok()?;
        let revision = LOCAL_REVISION.as_bytes();
        control.write_all(revision).await.ok()?;
        control
            .read_exact(&mut vec![0; revision.len()])
            .await
            .ok()?;
        let _check: NodeFrame = read_frame(&mut control).await.ok()?;
        let node = &self.nodes[index];
        write_frame(&mut control, &node.ready).await.ok()?;
        if let Script::Nothing = node.script {
            let close: BusRequest = read_frame(bus).await.ok()?;
            assert!(matches!(close, BusRequest::CloseSession { .. }));
            return write_frame(bus, &BusResponse::Ok).await.ok();
        }
        let start: NodeFrame = read_frame(&mut control).await.ok()?;
        let mut script = &node.script;
        let mut input = Vec::new();
        if let Script::Start(then) = script {
            let _open: BusRequest = read_frame(bus).await.ok()?;
            let mut stream = self.stream(bus, None).await?;
            stream.read_to_end(&mut input).await.ok()?;
            script = then;
        }
        self.asked.lock().unwrap().push((start, input));
        self.play(bus, &mut control, script).await
    }

    async fn play(
        &self,
        bus: &mut UnixStream,
        control: &mut UnixStream,
        script: &Script,
    ) -> Option<()> {
        match script {
            Script::Say(frames) => {
                for frame in frames {
                    write_frame(control, frame).await.ok()?;
                }
            }
            Script::Log(task, bytes) => {
                let [first, last] = &**task;
                let task = first.clone();
                write_frame(control, &NodeFrame::Task { task }).await.ok()?;
                let mut out = self.stream(bus, Some(StreamRole::Output)).await?;
                let mut err = self.stream(bus, Some(StreamRole::Stderr)).await?;
                let line = |count: u64| vec![b'x'; usize::try_from(count).unwrap()];
                let (outs, errs) = (line(bytes[0]), line(bytes[1]));
                let sent = tokio::join!(out.write_all(&outs), err.write_all(&errs));
                drop((out, err));
                sent.0.and(sent.1).ok()?;
                let task = last.clone();
                write_frame(control, &NodeFrame::Task { task }).await.ok()?;
                write_frame(control, &NodeFrame::finished(0)).await.ok()?;
            }
            Script::Leave | Script::Nothing => {}
            Script::Silent => {
                self.silent.notify_one();
                pending::<()>().await;
            }
            Script::Start(_) => panic!("the input is taken once"),
        }
        Some(())
    }
}

/// A user of `kleya` with a local `kleyad`.
struct User {
    dir: tempfile::TempDir,
    kleyad: Arc<Kleyad>,
    _answering: tokio_util::task::AbortOnDropHandle<()>,
}

impl User {
    fn with(nodes: Vec<Node>) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let config = format!("[capabilities]\nbin_dir = \"{}\"\n", bin.display());
        fs::write(dir.path().join("config.toml"), config).unwrap();
        let store = BindingStore::open_at(dir.path().join("bindings")).unwrap();
        for node in 0..nodes.len() {
            store.save(&paired(node), None).unwrap();
        }
        let bind = |name| PrivateUnixListener::bind(dir.path().join("run").join(name)).unwrap();
        let bus = bind(KLEYAD_SOCKET_NAME);
        let kleyad = Arc::new(Kleyad {
            streams: bind(KLEYAD_STREAMS_SOCKET_NAME),
            claims: Mutex::default(),
            tokens: AtomicUsize::new(1),
            nodes,
            asked: Mutex::default(),
            open: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            silent: Notify::new(),
        });
        let answering = tokio::spawn(Arc::clone(&kleyad).answer(bus));
        Self {
            dir,
            kleyad,
            _answering: tokio_util::task::AbortOnDropHandle::new(answering),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn kleya(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kleya"));
        cmd.current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_BINDINGS_DIR", self.path("bindings"))
            .arg("--config")
            .arg("config.toml")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn run(&self, args: &[&str]) -> Said {
        self.run_with(args, b"").await
    }

    async fn run_with(&self, args: &[&str], input: &[u8]) -> Said {
        fs::write(self.path("input"), input).unwrap();
        let input = fs::File::open(self.path("input")).unwrap();
        let output = self.kleya(args).stdin(input).output();
        Said::of(tokio::time::timeout(LIMIT, output).await.unwrap().unwrap())
    }

    /// Run `kleya` until its Node falls silent, and interrupt it there.
    async fn interrupt(&self, args: &[&str]) -> Said {
        let child = self.kleya(args).spawn().unwrap();
        let silent = self.kleyad.silent.notified();
        tokio::time::timeout(LIMIT, silent).await.unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        let interrupted = Instant::now();
        kill_process(pid, Signal::INT).unwrap();
        let output = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
        assert!(interrupted.elapsed() < Duration::from_secs(5), "{args:?}");
        Said::of(output.unwrap().unwrap())
    }

    /// The one request that arrived.
    fn asked(&self) -> (NodeFrame, Vec<u8>) {
        let mut asked = self.kleyad.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        asked.remove(0)
    }
}

#[derive(Debug)]
struct Said {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Said {
    fn of(output: Output) -> Self {
        Self {
            code: output.status.code(),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }
}

fn id(id: &str) -> TaskId {
    TaskId::new(id).unwrap()
}

fn task(state: TaskState, argv: &[&str]) -> TaskStatus {
    let output = TaskOutput {
        bytes: 9,
        dropped: 0,
    };
    TaskStatus {
        state,
        status: (state == TaskState::Ended).then_some(101),
        started_seconds_ago: Some(2 * 3600 + 5),
        output_seconds_ago: Some(40),
        stdout: Some(output),
        stderr: Some(TaskOutput::default()),
        note: Some(TaskNote {
            argv: RemoteArgv::new(argv.iter().map(|&it| it.to_owned()).collect()).unwrap(),
            space: None,
            ws: None,
            memory: None,
            input: true,
            harness: false,
        }),
        ..TaskStatus::unknown(id(ID))
    }
}

/// The answer to `task-list`.
fn listed(tasks: Vec<TaskStatus>) -> Script {
    let tasks = tasks.into_iter().map(|task| NodeFrame::Task { task });
    Script::Say(tasks.chain([NodeFrame::finished(0)]).collect())
}

fn items(json: &str) -> Vec<NodeTasks> {
    let mut document: serde_json::Value = serde_json::from_str(json).unwrap();
    serde_json::from_value(document["items"].take()).unwrap()
}

fn not_ready() -> NodeFrame {
    NodeFrame::not_ready("SSH is on".into(), true)
}

fn refusal(reason: &str) -> Script {
    let reason = reason.to_owned();
    Script::Say(vec![NodeFrame::Invalid { reason }])
}

#[tokio::test]
async fn a_list_has_a_row_for_each_task_and_text_of_a_node_stays_in_its_column() {
    let mut in_space = task(TaskState::Ended, &["claude", "-p"]);
    let note = in_space.note.as_mut().unwrap();
    (note.space, note.ws) = (Some("work".into()), Some("api".into()));
    let mut hostile = task(TaskState::Lost, &["a\tb\n\u{1b}[2J"]);
    hostile.output_seconds_ago = None;
    let long = "x".repeat(59);
    let tasks = vec![
        task(TaskState::Running, &["sh", "-c", "a b"]),
        in_space,
        hostile,
        TaskStatus::unknown(id("0badc0de")),
        task(TaskState::Running, &[&long, ""]),
        task(TaskState::Running, &[&long[1..], "y"]),
    ];
    let user = User::with(vec![listed(tasks).into()]);
    let said = user.run(&["task", "list"]).await;
    assert_eq!((said.code, said.err.as_str()), (Some(0), ""));
    let times = "started 2h ago\toutput 40s ago";
    let escaped = "'a\\tb\\n\\u001b[2J'";
    let expected = [
        format!("box-00\t{ID}\trunning\t{times}\t-\tsh -c 'a b'"),
        format!("box-00\t{ID}\tended 101\t{times}\twork/api\tclaude -p"),
        format!("box-00\t{ID}\tlost\tstarted 2h ago\t-\t-\t{escaped}"),
        "box-00\t0badc0de\tunknown\t-\t-\t-\t-".to_owned(),
        format!("box-00\t{ID}\trunning\t{times}\t-\t{long}…"),
        format!("box-00\t{ID}\trunning\t{times}\t-\t{} y", &long[1..]),
    ];
    assert_eq!(said.out.lines().collect::<Vec<_>>(), expected);
}

#[tokio::test]
async fn the_nodes_that_answer_are_shown_beside_one_that_does_not() {
    let running = || listed(vec![task(TaskState::Running, &["true"])]);
    let user = User::with(vec![
        running().into(),
        Script::Silent.into(),
        running().into(),
    ]);
    let started = Instant::now();
    let (rows, json) = tokio::join!(user.run(&["task", "list"]), async {
        let output = user.kleya(&["task", "list", "--json"]).output().await;
        Said::of(output.unwrap())
    });
    assert!(started.elapsed() >= Duration::from_secs(NODES_ASKED_SECONDS));
    let late = format!("box-01: did not answer within {NODES_ASKED_SECONDS} s\n");
    for said in [&rows, &json] {
        assert_eq!((said.code, said.err.as_str()), (Some(74), late.as_str()));
    }
    let named = rows.out.lines().map(|row| row.split('\t').next().unwrap());
    assert_eq!(named.collect::<Vec<_>>(), ["box-00", "box-02"]);
    let nodes = items(&json.out);
    assert_eq!(nodes.len(), 3);
    for (index, node) in nodes.iter().enumerate() {
        assert_eq!((&node.node, &node.host_id), (&name(index), &name(index)));
        assert_eq!(node.tasks.is_some(), index != 1);
        assert_eq!(node.error.is_some(), index == 1);
    }
}

#[tokio::test]
async fn sixteen_nodes_are_asked_at_once_and_all_are_shown() {
    assert_eq!(NODES_ASKED_AT_ONCE, 16);
    for count in [16, 17, 33] {
        let running = || listed(vec![task(TaskState::Running, &["true"])]).into();
        let user = User::with((0..count).map(|_| running()).collect());
        let said = user.run(&["task", "list"]).await;
        assert_eq!(said.code, Some(0), "{said:?}");
        assert_eq!(said.out.lines().count(), count);
        assert_eq!(user.kleyad.most.load(Ordering::SeqCst), 16);
    }
}

#[tokio::test]
async fn a_node_cannot_send_more_tasks_than_it_keeps() {
    let most = TASKS_RUNNING_MAX + TASKS_KEPT_MAX;
    assert_eq!(most, 96);
    for (count, code) in [(most - 1, 0), (most, 0), (most + 1, 74)] {
        let tasks = vec![task(TaskState::Running, &["true"]); count];
        let user = User::with(vec![listed(tasks).into()]);
        let said = user.run(&["task", "list", "box-00"]).await;
        assert_eq!(said.code, Some(code), "{count}: {}", said.err);
        assert_eq!(said.out.lines().count(), if code == 0 { count } else { 0 });
        assert_eq!(said.err.contains("more than 96 tasks"), code != 0);
    }
}

#[tokio::test]
async fn without_a_node_there_is_nothing_to_list() {
    let user = User::with(Vec::new());
    let said = user.run(&["task", "list"]).await;
    assert_eq!((said.code, said.out.as_str()), (Some(0), ""));
    let said = user.run(&["task", "list", "--json"]).await;
    assert!(said.code == Some(0) && items(&said.out).is_empty());
}

#[tokio::test]
async fn a_program_starts_with_what_is_on_stdin_and_only_its_id_is_printed() {
    let started = || Script::Start(Box::new(Script::Say(vec![NodeFrame::finished(0)])));
    for (command, options, input) in [
        ("exec", &[][..], &b"a prompt"[..]),
        ("harness", &["--memory", "2GiB"], b""),
    ] {
        let user = User::with(vec![started().into()]);
        let start = ["node", command, "box-00", "--detach"];
        let args = [&start[..], options, &["--", "claude", "-p"]].concat();
        let said = user.run_with(&args, input).await;
        assert_eq!(said.code, Some(0), "{said:?}");
        let (asked, sent) = user.asked();
        assert_eq!(sent, input);
        let NodeFrame::Start {
            id: op_id,
            request,
            ignore_readiness: false,
        } = asked
        else {
            panic!("{asked:?}");
        };
        let task = TaskId::of_operation(&op_id).unwrap();
        assert_eq!(said.out, format!("{task}\n"));
        let follow = format!(" task log box-00 {task} --follow\n");
        assert!(
            said.err.starts_with("follow: kleya ") && said.err.contains(&follow),
            "{}",
            said.err
        );
        let NodeRequest::TaskStart {
            argv,
            library_env,
            memory,
            note,
            ..
        } = request
        else {
            panic!("{request:?}");
        };
        assert_eq!(argv.as_slice(), ["claude", "-p"]);
        // Only a harness gets the credentials of the Library.
        assert_eq!(
            (library_env, note.harness),
            (command == "harness", command == "harness")
        );
        assert_eq!(
            (memory.is_some(), note.memory),
            (!options.is_empty(), memory)
        );
        assert_eq!((note.argv, note.input), (argv, !input.is_empty()));
    }
}

#[tokio::test]
async fn what_a_task_cannot_have_is_refused_before_anything_is_sent() {
    let long = "x".repeat(TASK_NOTE_BYTES_MAX);
    let too_much = vec![b'x'; TASK_INPUT_BYTES_MAX + 1];
    let exec = ["node", "exec", "box-00", "--detach"];
    let harness = ["node", "harness", "box-00", "--detach"];
    let user = User::with(vec![Script::Silent.into()]);
    for (command, options, input, reason) in [
        (
            exec,
            &["--preset", "agent", "--", "true"][..],
            &b""[..],
            "--preset",
        ),
        (
            exec,
            &["--ignore-readiness", "--", "true"],
            b"",
            "--ignore-readiness",
        ),
        (exec, &["--after", ID, "--", "true"], b"", "--after"),
        (exec, &["--", &long], b"", "Put a long prompt on stdin"),
        (
            exec,
            &["--", "true"],
            &too_much,
            "has at most 1048576 bytes",
        ),
        (harness, &["--pty", "--", "true"], b"", "--pty"),
        (
            harness,
            &["--preset", "agent", "--", "true"],
            b"",
            "--preset",
        ),
        (harness, &["--space", "work", "--", "true"], b"", "--space"),
    ] {
        let said = user
            .run_with(&[&command[..], options].concat(), input)
            .await;
        assert_eq!((said.code, said.out.as_str()), (Some(2), ""), "{reason}");
        assert!(said.err.contains(reason), "{reason}: {}", said.err);
    }
    for args in [
        &["task", "wait", "box-00", ID][..],
        &["task", "resume", "box-00", ID],
        &["task", "log", "box-00", "3FA91C02"],
        &["task", "stop", "box-00"],
    ] {
        assert_eq!(user.run(args).await.code, Some(2), "{args:?}");
    }
    assert!(user.kleyad.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_start_without_an_answer_names_the_task_that_may_run() {
    let start = |then| Node::from(Script::Start(Box::new(then)));
    let failed = NodeFrame::Failed {
        reason: "no such file".into(),
    };
    let args = ["node", "exec", "box-00", "--detach", "--", "true"];
    for (then, may_run) in [
        (Script::Leave, true),
        (Script::Say(vec![failed]), false),
        (Script::Say(vec![NodeFrame::Drained]), false),
    ] {
        let user = User::with(vec![start(then)]);
        let said = user.run(&args).await;
        assert_eq!((said.code, said.out.as_str()), (Some(74), ""), "{said:?}");
        let NodeFrame::Start { id: op_id, .. } = user.asked().0 else {
            panic!("no start");
        };
        let task = TaskId::of_operation(&op_id).unwrap();
        let named = said
            .err
            .contains(&format!("task {task} may run on 'box-00': kleya "));
        assert_eq!((named, said.err.contains("may run")), (may_run, may_run));
        assert_eq!(
            said.err.contains(" task list box-00\n"),
            may_run,
            "{}",
            said.err
        );
        assert!(!said.err.contains("follow:"));
    }
    let user = User::with(vec![start(Script::Silent)]);
    let said = user.interrupt(&args).await;
    assert_eq!((said.code, said.out.as_str()), (Some(130), ""));
    assert!(said.err.contains("may run on 'box-00'"), "{}", said.err);
    // The Node starts nothing before it has the input.
    let user = User::with(vec![Script::Silent.into()]);
    let said = user.interrupt(&args).await;
    assert_eq!(said.code, Some(130));
    assert!(!said.err.contains("may run"), "{}", said.err);
}

#[tokio::test]
async fn on_a_node_that_is_not_ready_only_a_start_is_refused() {
    let node = |script| Node {
        ready: not_ready(),
        script,
    };
    let running = task(TaskState::Running, &["true"]);
    let done = || Script::Say(vec![NodeFrame::finished(0)]);
    let log = Script::Log(Box::new([running.clone(), running.clone()]), [9, 0]);
    for (args, script, code) in [
        (&["task", "list"][..], listed(vec![running]), 0),
        (&["task", "log", "box-00", ID], log, 0),
        (&["task", "stop", "box-00", ID], done(), 0),
        (&["task", "remove", "box-00", ID], done(), 0),
        (
            &["node", "exec", "box-00", "--detach", "--", "true"],
            Script::Nothing,
            8,
        ),
    ] {
        let user = User::with(vec![node(script)]);
        let said = user.run(args).await;
        assert_eq!(said.code, Some(code), "{args:?}: {}", said.err);
        if code == 0 {
            let (asked, _) = user.asked();
            let NodeFrame::Start {
                ignore_readiness, ..
            } = asked
            else {
                panic!("{asked:?}");
            };
            assert!(ignore_readiness);
        }
    }
}

#[tokio::test]
async fn a_log_passes_the_output_on_and_counts_what_is_missing() {
    let first = task(TaskState::Running, &["true"]);
    let mut last = task(TaskState::Ended, &["true"]);
    last.stdout = Some(TaskOutput {
        bytes: 100,
        dropped: 60,
    });
    for (follow, until) in [(false, TaskUntil::Now), (true, TaskUntil::Follow)] {
        let script = Script::Log(Box::new([first.clone(), last.clone()]), [40, 3]);
        let user = User::with(vec![script.into()]);
        let options = if follow { &["--follow"][..] } else { &[] };
        let said = user
            .run(&[&["task", "log", "box-00", ID], options].concat())
            .await;
        assert_eq!((said.code, said.out), (Some(0), "x".repeat(40)));
        let missing = "stdout: 60 of 100 bytes are missing, which the Node did not keep\n";
        let end = format!("task {ID} ended with status 101\n");
        let end = if follow { end.as_str() } else { "" };
        // The messages do not continue the last line of the program.
        assert_eq!(said.err, format!("xxx\n{missing}{end}"));
        let asked = NodeRequest::TaskLog {
            task: id(ID),
            until,
        };
        assert!(matches!(user.asked().0, NodeFrame::Start { request, .. } if request == asked));
    }
}

#[tokio::test]
async fn a_log_has_no_more_bytes_than_a_node_keeps() {
    let running = task(TaskState::Running, &["true"]);
    for (bytes, follow, code) in [
        (TASK_LOG_BYTES_MAX, false, 0),
        (TASK_LOG_BYTES_MAX + 1, false, 74),
        (TASK_LOG_BYTES_MAX + 1, true, 0),
    ] {
        let script = Script::Log(Box::new([running.clone(), running.clone()]), [0, bytes]);
        let user = User::with(vec![script.into()]);
        let options = if follow { &["--follow"][..] } else { &[] };
        let said = user
            .run(&[&["task", "log", "box-00", ID], options].concat())
            .await;
        assert_eq!(said.code, Some(code), "{bytes}");
    }
}

#[tokio::test]
async fn an_unknown_task_and_a_lost_connection_have_codes_of_their_own() {
    for command in ["log", "stop", "remove"] {
        for (script, code, part) in [
            (refusal(NO_SUCH_TASK), 3, ID),
            (refusal("the task runs"), 2, "the task runs"),
            (Script::Leave, 74, "ended before it answered"),
        ] {
            let user = User::with(vec![script.into()]);
            let said = user.run(&["task", command, "box-00", ID]).await;
            assert_eq!(
                (said.code, said.out.as_str()),
                (Some(code), ""),
                "{command}"
            );
            assert!(said.err.contains(part), "{}", said.err);
        }
    }
}

#[tokio::test]
async fn an_interrupt_ends_a_list_while_a_node_is_silent() {
    let running = listed(vec![task(TaskState::Running, &["true"])]);
    let user = User::with(vec![running.into(), Script::Silent.into()]);
    let said = user.interrupt(&["task", "list"]).await;
    assert_eq!((said.code, said.out.as_str()), (Some(130), ""));
}

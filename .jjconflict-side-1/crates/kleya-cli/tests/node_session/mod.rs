//! What `kleya` makes of the last frame of a session, from a `kleyad` and a Node that follow a
//! script.

use super::{
    kleya_bin, node_answers, on_terminal::OnTerminal, save_paired_binding, setup_env_dir,
    UPDATED_NODE,
};
use kleya_cli::bus::LOCAL_REVISION;
use kleya_core::{Blake3Digest, IrohEndpointId};
use kleya_ipc::{
    read_frame, write_frame, BusHello, BusRequest, BusResponse, CoreFrame, PrivateUnixListener,
    StreamClaimToken, StreamDirection, KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use node_core::{NodeFrame, NodeRequest, StreamRole};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

const TOKEN: [u8; 32] = [7; 32];
const SESSION: &str = "session-1";

/// A controller with one paired Node.
struct Controller {
    /// What the program prints on each of its streams.
    printed: &'static str,
    tmp: tempfile::TempDir,
    run_dir: PathBuf,
    cfg_path: PathBuf,
}

/// The local `kleyad` of one command, and the Node behind it.
struct Peers {
    bus: UnixStream,
    streams: PrivateUnixListener,
}

impl Controller {
    fn new() -> Self {
        let (tmp, _, run_dir, cfg_path) = setup_env_dir();
        save_paired_binding(&tmp.path().join("bindings"));
        let job = r#"{"version":1,"commands":[["true"]]}"#;
        fs::write(tmp.path().join("job.json"), job).unwrap();
        Self {
            printed: "",
            tmp,
            run_dir,
            cfg_path,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", &self.run_dir)
            .env("KLEYA_BINDINGS_DIR", self.tmp.path().join("bindings"))
            .current_dir(self.tmp.path())
            .arg("--config")
            .arg(&self.cfg_path)
            .args(args)
            .env("KLEYA_NO_COMPRESSION", "1");
        command
    }

    /// Run `args` on a terminal while the Node ends the session with `last`. Return the exit code,
    /// the terminal, and what the Node was asked to start.
    async fn run(&self, args: &[&str], last: &Value) -> (i32, String, NodeRequest) {
        let peers = self.peers(last);
        let terminal = OnTerminal::start_whole(self.command(args));
        let (code, _, screen) = terminal.end().await;
        (code, screen, peers.await.unwrap())
    }

    /// Wait for one command, whose session the Node ends with `last`.
    fn peers(&self, last: &Value) -> tokio::task::JoinHandle<NodeRequest> {
        let bus = PrivateUnixListener::bind(self.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
        let streams = self.run_dir.join(KLEYAD_STREAMS_SOCKET_NAME);
        let streams = PrivateUnixListener::bind(streams).unwrap();
        let (last, printed) = (last.clone(), self.printed);
        tokio::spawn(async move {
            let bus = bus.accept().await;
            Peers { bus, streams }.serve(&last, printed).await
        })
    }
}

impl Peers {
    async fn serve(mut self, last: &Value, printed: &str) -> NodeRequest {
        let _hello: BusHello = read_frame(&mut self.bus).await.unwrap();
        let (mut control, mut started, mut inbound) = (None, None, Vec::new());
        loop {
            // A command whose request was refused leaves, and `kleyad` closes its session.
            let Ok(request) = read_frame(&mut self.bus).await else {
                return started.unwrap();
            };
            match request {
                BusRequest::RemoteCoreRequest { .. } => {
                    self.answer(&node_answers(CoreFrame::Parked, "rev1")).await;
                }
                BusRequest::DialPeer { peer, .. } => self.answer(&opened(peer)).await,
                BusRequest::OpenStream { role: None, .. } => {
                    self.answer(&stream_ready(None)).await;
                    control = Some(ready_node(self.claimed().await).await);
                }
                BusRequest::OpenStream { role, .. } => {
                    self.answer(&stream_ready(role)).await;
                    inbound.push(self.claimed().await);
                    let control = control.as_mut().unwrap();
                    let start: NodeFrame = read_frame(control).await.unwrap();
                    let NodeFrame::Start { request, .. } = start else {
                        panic!("unexpected frame {start:?}");
                    };
                    for role in outputs(&request) {
                        self.answer(&stream_ready(Some(role.as_u8()))).await;
                        let mut stream = self.claimed().await;
                        stream.write_u8(role.as_u8()).await.unwrap();
                        stream.write_all(printed.as_bytes()).await.unwrap();
                    }
                    write_frame(control, last).await.unwrap();
                    started = Some(request);
                }
                BusRequest::CloseSession { .. } => {
                    self.answer(&BusResponse::Ok).await;
                    return started.unwrap();
                }
                other => panic!("unexpected request {other:?}"),
            }
        }
    }

    async fn answer(&mut self, response: &BusResponse) {
        write_frame(&mut self.bus, response).await.unwrap();
    }

    /// The stream that `kleya` claims next.
    async fn claimed(&self) -> UnixStream {
        let mut stream = self.streams.accept().await;
        let mut token = [0; 32];
        stream.read_exact(&mut token).await.unwrap();
        assert_eq!(token, TOKEN);
        stream.write_all(&[0]).await.unwrap();
        stream
    }
}

fn opened(peer: IrohEndpointId) -> BusResponse {
    let digest = |digit: &str| Blake3Digest::new(digit.repeat(64)).unwrap();
    BusResponse::SessionOpened {
        session_id: SESSION.into(),
        peer,
        channel_binding: digest("6"),
        verified_peer_pqc: Some(digest("2")),
    }
}

fn stream_ready(role: Option<u8>) -> BusResponse {
    let direction = match role {
        Some(_) => StreamDirection::Uni,
        None => StreamDirection::Bi,
    };
    BusResponse::StreamReady {
        session_id: SESSION.into(),
        stream_id: 0,
        direction,
        role,
        claim_token: StreamClaimToken::from_bytes(&TOKEN),
    }
}

/// Say on the control stream that the Node is ready.
async fn ready_node(mut control: UnixStream) -> UnixStream {
    // `kleya` sends the rest of its revision once it has read that of the Node.
    let mut revision = vec![0; usize::from(control.read_u8().await.unwrap())];
    let length = u8::try_from(LOCAL_REVISION.len()).unwrap();
    control.write_all(&[length]).await.unwrap();
    control.write_all(LOCAL_REVISION.as_bytes()).await.unwrap();
    control.read_exact(&mut revision).await.unwrap();
    let check: NodeFrame = read_frame(&mut control).await.unwrap();
    assert_eq!(check, NodeFrame::Check);
    write_frame(&mut control, &NodeFrame::ready())
        .await
        .unwrap();
    control
}

/// The streams that a Node opens for `request`. A job without steps has none.
fn outputs(request: &NodeRequest) -> &'static [StreamRole] {
    match request {
        NodeRequest::Run { pty: None, .. } => &[StreamRole::Output, StreamRole::Stderr],
        NodeRequest::Run { .. } | NodeRequest::Shell { .. } => &[StreamRole::Output],
        _ => &[],
    }
}

const EXEC: &[&str] = &["node", "exec", UPDATED_NODE, "--", "make"];
const HARNESS: &[&str] = &["node", "harness", UPDATED_NODE, "--", "make"];
const APPLY: &[&str] = &["node", "apply", UPDATED_NODE, "job.json"];
const CONNECT: &[&str] = &["connect", UPDATED_NODE];

/// Lines of the terminal without the line feeds of either kind.
fn lines(screen: &str) -> Vec<&str> {
    screen.lines().filter(|line| !line.is_empty()).collect()
}

#[tokio::test]
async fn a_command_that_lost_a_process_says_so_and_has_a_code_of_its_own() {
    let controller = Controller::new();
    let limit = 8_u64 << 30;
    for (status, of_command) in [(0, 0), (1, 77), (75, 75), (137, 77)] {
        let memory = json!({"ended": 1, "scope": "session", "limit_bytes": limit});
        let last = json!({"kind": "finished", "status": status, "memory": memory});
        for (args, code) in [
            (EXEC, of_command),
            (HARNESS, of_command),
            (APPLY, of_command),
            (CONNECT, status),
        ] {
            let (exit, screen, _) = controller.run(args, &last).await;
            assert_eq!(exit, code, "{args:?} {status}: {screen}");
            let said = format!(
                "memory ran out: the kernel ended 1 process of this session, which reached its \
                 limit of 8 GiB. The program ended with status {status}"
            );
            let [line] = lines(&screen)[..] else {
                panic!("{args:?} {status}: {screen}");
            };
            assert!(line.ends_with(&said), "{args:?} {status}: {screen}");
        }
        // Without a loss, the status is that of the program, and nothing is said.
        let last = json!({"kind": "finished", "status": status});
        for args in [EXEC, HARNESS, APPLY, CONNECT] {
            let (exit, screen, _) = controller.run(args, &last).await;
            assert_eq!((exit, screen.trim()), (status, ""), "{args:?}");
        }
    }
}

#[tokio::test]
async fn a_shortage_that_makes_no_sense_is_a_broken_answer() {
    let controller = Controller::new();
    for memory in [
        json!({"ended": 0, "scope": "session"}),
        json!({"ended": 1, "scope": "forged"}),
    ] {
        let last = json!({"kind": "finished", "status": 1, "memory": memory});
        for args in [EXEC, CONNECT] {
            let (exit, screen, _) = controller.run(args, &last).await;
            assert_eq!(exit, 74, "{args:?}: {screen}");
            assert!(screen.contains("kleya-noded sent an invalid"), "{screen}");
            assert!(!screen.contains("forged"), "{screen}");
        }
    }
}

#[tokio::test]
async fn a_limit_is_sent_with_the_request_and_a_refusal_is_a_usage_error() {
    let controller = Controller::new();
    let limited = |args: &[&'static str]| -> Vec<&'static str> {
        let at = args.iter().position(|arg| *arg == UPDATED_NODE).unwrap();
        [&args[..at], &["--memory", "8GiB"], &args[at..]].concat()
    };
    let sent = |request: NodeRequest| match request {
        NodeRequest::Run { memory, .. }
        | NodeRequest::Shell { memory, .. }
        | NodeRequest::Apply { memory, .. } => memory,
        other => panic!("unexpected request {other:?}"),
    };
    let done = json!({"kind": "finished", "status": 0});
    let reason = "this Node cannot limit memory: kleya-noded has no control group of its own";
    let refusal = json!({"kind": "invalid", "reason": reason});
    for args in [EXEC, HARNESS, APPLY, CONNECT] {
        let (code, _, request) = controller.run(args, &done).await;
        assert_eq!((code, sent(request)), (0, None), "{args:?}");
        let args = limited(args);
        let (code, _, request) = controller.run(&args, &done).await;
        let limit = Some("8GiB".parse().unwrap());
        assert_eq!((code, sent(request)), (0, limit), "{args:?}");
        let (code, screen, _) = controller.run(&args, &refusal).await;
        assert_eq!(code, 2, "{args:?}: {screen}");
        assert!(screen.contains(reason), "{args:?}: {screen}");
    }
    // Somebody who examines a Node that is not ready can limit that too.
    for args in [EXEC, CONNECT] {
        let mut args = limited(args);
        let at = args.iter().position(|arg| *arg == UPDATED_NODE).unwrap();
        args.insert(at, "--ignore-readiness");
        let (code, _, request) = controller.run(&args, &done).await;
        let limit = Some("8GiB".parse().unwrap());
        assert_eq!((code, sent(request)), (0, limit), "{args:?}");
    }
}

#[test]
fn a_size_that_is_not_valid_and_a_limit_for_a_terminal_server_are_refused_before_any_contact() {
    let controller = Controller::new();
    for (args, said) in [
        (
            &["connect", UPDATED_NODE, "--memory", "8GB"][..],
            "such as 512MiB or 8GiB",
        ),
        (
            &[
                "node",
                "apply",
                UPDATED_NODE,
                "job.json",
                "--memory",
                "63MiB",
            ],
            "from 64MiB to 16384GiB",
        ),
        (
            &[
                "node",
                "terminal",
                UPDATED_NODE,
                "--memory",
                "8GiB",
                "--",
                "make",
            ],
            "unexpected argument '--memory'",
        ),
    ] {
        let out = controller.command(args).output().unwrap();
        let shown = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {shown}");
        assert!(shown.contains(said), "{args:?}: {shown}");
    }
}

/// What a session says that ended with `status` after a loss.
fn lost(status: i32) -> (Value, String) {
    let memory = json!({"ended": 2, "scope": "machine"});
    let said = format!(
        "memory ran out: the kernel ended 2 processes of this session, because the machine had \
         no memory left. The program ended with status {status}"
    );
    let last = json!({"kind": "finished", "status": status, "memory": memory});
    (last, said)
}

#[tokio::test]
async fn the_message_is_a_line_of_its_own_after_a_program_that_was_ended_within_one() {
    let mut controller = Controller::new();
    for printed in ["Building 3/7", "Building 3/7\n", ""] {
        controller.printed = printed;
        for status in [0, 137] {
            let (last, said) = lost(status);
            for args in [EXEC, CONNECT] {
                let (_, screen, _) = controller.run(args, &last).await;
                let (before, line) = screen.trim_end().rsplit_once('\n').unwrap_or(("", &screen));
                assert!(line.trim_end().ends_with(&said), "{args:?}: {screen:?}");
                assert!(!line.contains("Building"), "{args:?}: {screen:?}");
                // No empty line where none is needed.
                assert!(!before.ends_with("\n\r"), "{args:?}: {screen:?}");
                assert_eq!(before.is_empty(), printed.is_empty(), "{screen:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_loss_is_told_also_if_the_output_is_lost() {
    let mut controller = Controller::new();
    controller.printed = "built\n";
    let (last, said) = lost(0);
    let peers = controller.peers(&last);
    let mut command = controller.command(EXEC);
    // Nobody reads the stdout of the program.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    command.stdin(std::process::Stdio::null()).stdout(writer);
    command.stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    drop(command);
    let ended = tokio::task::spawn_blocking(|| child.wait_with_output().unwrap());
    let ended = ended.await.unwrap();
    peers.await.unwrap();
    let stderr = String::from_utf8(ended.stderr).unwrap();
    assert_eq!(ended.status.code(), Some(74), "{stderr}");
    assert!(stderr.contains("cannot write the output"), "{stderr}");
    assert!(stderr.lines().any(|line| line == said), "{stderr}");
}

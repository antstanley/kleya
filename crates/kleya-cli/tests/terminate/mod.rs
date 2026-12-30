//! `kleya terminate` and `kleya cap disable spaces` with Spaces that do not unmount.
//!
//! A scripted local `kleyad` answers for the Node, and a scripted plugin for its provider.

use super::{
    kleya_bin, node_fails,
    on_terminal::{OnTerminal, PATIENCE},
    save_paired_binding, setup_env_dir, write_exec, UPDATED_NODE,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use clap::Parser as _;
use kleya_cli::{bindings::BindingStore, clap_args, config_loader, exit_code, terminate};
use kleya_core::{AlpnName, CapabilityName, IpcVersion};
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusErrorCode, BusHello, BusRequest,
    BusResponse, CapabilityAuthPolicy, CapabilityDescriptor, CoreErrorCode, CoreFrame,
    HostBindingState, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use space_core::model::{
    DurabilityStatus, RefusedWrite, RefusedWriteReason, SpaceIpcErrorCode, SpaceIpcRequest,
    SpaceIpcResponse, UnpublishedArea,
};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const QUESTION: &str = "may not be stored and would be lost? [y/N]";

/// What the Node does with a request to unmount one Space.
#[derive(Debug, Clone)]
enum Reply {
    Space(Box<SpaceIpcResponse>),
    Core(CoreErrorCode),
    Bus(BusErrorCode),
    /// A frame that breaks the protocol.
    Invalid,
    /// Never answer.
    Silence,
}

fn busy() -> Reply {
    Reply::Space(Box::new(SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: "the mountpoint is busy".into(),
    }))
}

fn unmounted(store_retained: bool, durability: Option<DurabilityStatus>) -> SpaceIpcResponse {
    SpaceIpcResponse::Unmounted {
        store_retained,
        durability,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        host_files_left: None,
    }
}

/// One request to unmount: the Space, and whether it was forced.
type Asked = (String, bool);

#[derive(Default)]
struct Node {
    replies: HashMap<String, VecDeque<Reply>>,
    asked: Vec<Asked>,
}

struct Lab {
    tmp: tempfile::TempDir,
    cfg_path: PathBuf,
    node: Arc<Mutex<Node>>,
}

impl Lab {
    /// A paired Node, and Spaces that give `replies` in turn, and then `unmounted`.
    fn new(replies: &[(&str, &[Reply])]) -> Self {
        let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
        let log = tmp.path().join("provider.log").display().to_string();
        write_exec(
            &bin_dir.join("kleya-node-mock"),
            &format!(
                r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"kind":"describe"'*'"node_id":"web"'*)
      echo "{{\"kind\":\"error\",\"id\":$id,\"code\":\"not-found\",\"message\":\"none\"}}" ;;
    *'"kind":"describe"'*)
      node='"provider":"mock","scope":"lab","node_id":"{UPDATED_NODE}","name":"web"'
      node="$node,\"backend\":\"metal\",\"node_kind\":\"bare-metal\""
      node="{{$node,\"state\":\"running\",\"managed\":true}}"
      echo "{{\"kind\":\"node\",\"id\":$id,\"node\":$node}}" ;;
    *'"kind":"list"'*)
      node='"provider":"mock","scope":"lab","node_id":"{UPDATED_NODE}","name":"web"'
      node="$node,\"backend\":\"metal\",\"node_kind\":\"bare-metal\""
      node="{{$node,\"state\":\"running\",\"managed\":true}}"
      echo "{{\"kind\":\"nodes\",\"id\":$id,\"nodes\":[$node],\"unread\":[]}}" ;;
    *) echo "{{\"kind\":\"ok\",\"id\":$id}}" ;;
  esac
done"#
            ),
        );
        save_paired_binding(&tmp.path().join("bindings"));
        let spaces = tmp.path().join("spaces");
        fs::create_dir(&spaces).unwrap();
        fs::set_permissions(&spaces, fs::Permissions::from_mode(0o700)).unwrap();
        let mut node = Node::default();
        for (space, replies) in replies {
            fs::write(spaces.join(format!("{space}.json")), "{}").unwrap();
            let replies = replies.iter().cloned().collect();
            node.replies.insert((*space).to_owned(), replies);
        }
        let node = Arc::new(Mutex::new(node));
        let listener = PrivateUnixListener::bind(run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
        tokio::spawn(serve_kleyad(listener, Arc::clone(&node)));
        Self {
            tmp,
            cfg_path,
            node,
        }
    }

    fn set_state(&self, state: HostBindingState) {
        let store = BindingStore::open_at(self.tmp.path().join("bindings")).unwrap();
        let mut binding = store.resolve(UPDATED_NODE).unwrap().unwrap();
        binding.state = state;
        if state == HostBindingState::Pending {
            (binding.node_endpoint, binding.node_pqc) = (None, None);
            binding.pairing_key = None;
        }
        store.save(&binding, None).unwrap();
    }

    fn with_env(&self, mut command: Command) -> Command {
        let dir = self.tmp.path();
        command
            .env("HOME", dir)
            .env("KLEYA_RUNTIME_DIR", dir.join("run"))
            .env("KLEYA_BINDINGS_DIR", dir.join("bindings"))
            .env("KLEYA_SPACES_DIR", dir.join("spaces"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn args<'a>(&'a self, handle: &'a str, options: &[&'a str]) -> Vec<&'a str> {
        let cfg_path = self.cfg_path.to_str().unwrap();
        let args = ["--config", cfg_path, "--provider", "mock", "terminate"];
        [&args, &[handle][..], options].concat()
    }

    fn terminate(&self, options: &[&str]) -> Command {
        self.terminate_handle(UPDATED_NODE, options)
    }

    fn terminate_handle(&self, handle: &str, options: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command.args(self.args(handle, options));
        self.with_env(command)
    }

    fn asked(&self) -> Vec<Asked> {
        self.node.lock().unwrap().asked.clone()
    }

    /// Check whether the provider was told to terminate the Node, and that the binding fits.
    fn assert_terminated(&self, terminated: bool) {
        let log = fs::read_to_string(self.tmp.path().join("provider.log")).unwrap_or_default();
        assert_eq!(log.contains("terminate"), terminated, "{log}");
        let store = BindingStore::open_at(self.tmp.path().join("bindings")).unwrap();
        let kept = store.resolve(UPDATED_NODE).unwrap().is_some();
        assert_eq!(kept, !terminated);
    }
}

async fn serve_kleyad(listener: PrivateUnixListener, node: Arc<Mutex<Node>>) {
    loop {
        let mut stream = listener.accept().await;
        let node = Arc::clone(&node);
        tokio::spawn(async move {
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                let Some(answer) = answer(request, &node) else {
                    std::future::pending::<()>().await;
                    return;
                };
                if write_frame(&mut stream, &answer).await.is_err() {
                    return;
                }
            }
        });
    }
}

fn answer(request: BusRequest, node: &Mutex<Node>) -> Option<BusResponse> {
    let BusRequest::RemoteCoreRequest { frame, .. } = request else {
        unreachable!("unexpected request {request:?}");
    };
    let CoreFrame::CapabilityControl {
        capability,
        instance,
        payload_b64,
    } = frame
    else {
        unreachable!("unexpected frame {frame:?}");
    };
    assert_eq!(capability.as_str(), "spaces");
    let payload = B64.decode(payload_b64).unwrap();
    let request = serde_json::from_slice(&payload).unwrap();
    let SpaceIpcRequest::Unmount {
        force,
        offline,
        discard,
        ..
    } = request
    else {
        unreachable!("only an unmount is expected");
    };
    assert!(!offline && !discard, "no local store may be deleted");
    let mut node = node.lock().unwrap();
    node.asked.push((instance.clone(), force));
    let replies = node.replies.get_mut(&instance).unwrap();
    let reply = replies.pop_front();
    let frame = match reply.unwrap_or_else(|| Reply::Space(Box::new(unmounted(false, None)))) {
        Reply::Space(response) => CoreFrame::CapabilityControlReply {
            payload_b64: B64.encode(serde_json::to_vec(&response).unwrap()),
        },
        Reply::Core(code) => CoreFrame::Error {
            code,
            reason: "scripted".into(),
        },
        Reply::Bus(code) => return Some(node_fails(code)),
        Reply::Invalid => CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "forged\nline".into(),
        },
        Reply::Silence => return None,
    };
    Some(super::node_answers(frame, kleya_cli::bus::LOCAL_REVISION))
}

async fn output(mut command: Command) -> Output {
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

fn assert_kept(lab: &Lab, screen: &str) {
    lab.assert_terminated(false);
    let kept = format!("node '{UPDATED_NODE}' was not terminated: ");
    assert!(screen.contains(&kept), "{screen}");
    assert!(screen.contains("repeat the command once the Spaces can unmount"));
    assert!(screen.contains("--discard-unflushed"), "{screen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_y_or_yes_terminates_a_node_whose_space_refuses_to_unmount() {
    for (entered, terminated) in [
        ("y\n", true),
        ("yes\n", true),
        ("n\n", false),
        ("\n", false),
        ("yep\n", false),
        ("\u{4}", false),
    ] {
        let lab = Lab::new(&[("docs", &[busy()])]);
        let mut run = OnTerminal::start(lab.terminate(&["--yes"]), "");
        run.wait_for(QUESTION).await;
        assert_eq!(lab.asked(), [("docs".into(), false)]);
        lab.assert_terminated(false);
        run.enter(entered);
        let (code, stdout, screen) = run.end().await;
        assert!(screen.contains("space 'docs': the mountpoint is busy"));
        let question = format!("terminate '{UPDATED_NODE}' although edits in Space 'docs' may");
        assert!(screen.contains(&question), "{screen}");
        assert!(screen.contains("(60 s, then no)"), "{screen}");
        if terminated {
            assert_eq!(
                (code, stdout.as_str()),
                (0, "terminated: id=box-1 name=web\n")
            );
            lab.assert_terminated(true);
            assert_eq!(lab.asked()[1..], [("docs".into(), true)]);
        } else {
            assert_eq!((code, stdout.as_str()), (10, ""), "{entered:?}");
            assert_kept(&lab, &screen);
            assert_eq!(lab.asked().len(), 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_typed_before_the_question_does_not_answer_it() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    let mut run = OnTerminal::start(lab.terminate(&["--yes"]), "y\nyes\n");
    run.wait_for(QUESTION).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(run.child.try_wait().unwrap().is_none(), "{}", run.screen());
    run.enter("n\n");
    let (code, _, screen) = run.end().await;
    assert_eq!(code, 10);
    assert_kept(&lab, &screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_command_keeps_the_node() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    let run = OnTerminal::start(lab.terminate(&["--yes"]), "");
    run.wait_for(QUESTION).await;
    run.interrupt();
    let (code, stdout, screen) = run.end().await;
    assert_eq!((code, stdout.as_str()), (130, ""));
    assert_kept(&lab, &screen);

    let lab = Lab::new(&[("docs", &[Reply::Silence]), ("work", &[])]);
    let run = OnTerminal::start(lab.terminate(&["--yes"]), "");
    let started = Instant::now();
    while lab.asked().is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    run.interrupt();
    let (code, _, screen) = run.end().await;
    assert_eq!((code, lab.asked().len()), (130, 1));
    assert!(!screen.contains(QUESTION), "{screen}");
    assert_kept(&lab, &screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_at_the_first_question_ends_the_command() {
    let lab = Lab::new(&[("docs", &[])]);
    let run = OnTerminal::start(lab.terminate(&[]), "");
    run.wait_for("terminate 'web' (box-1)? [y/N]").await;
    run.interrupt();
    let (code, stdout, screen) = run.end().await;
    assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
    assert_eq!(lab.asked(), Vec::<Asked>::new());
    lab.assert_terminated(false);
}

/// The question comes only after the provider has answered, and shows what nobody has seen yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_typed_during_the_lookup_does_not_answer_the_first_question() {
    let lab = Lab::new(&[("docs", &[])]);
    let mut run = OnTerminal::start(lab.terminate(&[]), "y\nyes\n");
    run.wait_for("terminate 'web' (box-1)? [y/N]").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(run.child.try_wait().unwrap().is_none(), "{}", run.screen());
    run.enter("y\n");
    let (code, stdout, screen) = run.end().await;
    let told = (code, stdout.as_str());
    assert_eq!(told, (0, "terminated: id=box-1 name=web\n"), "{screen}");
    lab.assert_terminated(true);
}

/// `kleya launch --space` can go on in another terminal while nobody answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_is_paired_during_the_first_question_keeps_its_edits() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    lab.set_state(HostBindingState::Pending);
    let mut run = OnTerminal::start(lab.terminate(&[]), "");
    run.wait_for("terminate 'web' (box-1)? [y/N]").await;
    save_paired_binding(&lab.tmp.path().join("bindings"));
    run.enter("y\n");
    run.wait_for(QUESTION).await;
    run.enter("n\n");
    let (code, _, screen) = run.end().await;
    assert_eq!(code, 10, "{screen}");
    assert_eq!(lab.asked(), [("docs".into(), false)]);
    assert_kept(&lab, &screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_only_the_provider_knows_does_not_skip_the_spaces() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    let run = output(lab.terminate_handle("web", &["--yes"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(10), "{said}");
    assert!(said.contains("node 'web' was not terminated: "), "{said}");
    assert_eq!(lab.asked(), [("docs".into(), false)]);
    lab.assert_terminated(false);
    let run = output(lab.terminate_handle("web", &["--yes"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(run.stdout, b"terminated: id=box-1 name=web\n");
    lab.assert_terminated(true);
}

const LIMITED: &str = "KLEYA_TEST_LIMITED_TERMINATE";
const LIMIT: Duration = Duration::from_secs(1);

/// `kleya terminate` with short limits. The test below runs it as a process of its own.
#[test]
#[ignore = "started by terminate::the_node_is_kept_when_nobody_answers"]
fn terminate_with_short_limits() {
    let args = std::env::var(LIMITED).unwrap();
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let cli = clap_args::Cli::parse_from(args);
    let cfg = config_loader::load(cli.config.as_deref()).unwrap();
    let clap_args::Cmd::Terminate(options) = &cli.command else {
        unreachable!("only terminate is run here");
    };
    let limits = terminate::Limits {
        unmount: LIMIT,
        recheck: LIMIT / 10,
        answer: LIMIT,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let run = terminate::run_within(options, &cli, &cfg, &cancel, limits);
    let code = runtime
        .block_on(run)
        .unwrap_or_else(|err| exit_code::code_for(&err));
    // Waits for every thread, as the end of `main` does.
    drop(runtime);
    std::process::exit(code);
}

fn limited(lab: &Lab, options: &[&str]) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "terminate::terminate_with_short_limits"]);
    command.args(["--ignored", "--nocapture"]);
    let args = [&["kleya"], &lab.args(UPDATED_NODE, options)[..]].concat();
    command.env(LIMITED, serde_json::to_string(&args).unwrap());
    lab.with_env(command)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_is_kept_when_nobody_answers() {
    let lab = Lab::new(&[("docs", &[Reply::Silence])]);
    let run = OnTerminal::start(limited(&lab, &["--yes"]), "");
    run.wait_for(QUESTION).await;
    let asked_at = Instant::now();
    let (code, _, screen) = run.end().await;
    let took = asked_at.elapsed();
    assert!(took > LIMIT / 2 && took < LIMIT * 2, "{took:?}");
    assert_eq!(code, 10);
    assert!(
        screen.contains("space 'docs': no answer within 1 s"),
        "{screen}"
    );
    assert!(
        screen.contains("not terminated: no answer within 1 s"),
        "{screen}"
    );
    assert_kept(&lab, &screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_terminal_the_node_is_kept_at_once() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    let started = Instant::now();
    let redirected = output(lab.terminate(&["--yes"])).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    let said = String::from_utf8(redirected.stderr).unwrap();
    assert_eq!(redirected.status.code(), Some(10), "{said}");
    assert!(redirected.stdout.is_empty() && !said.contains(QUESTION));
    assert!(said.contains("is not a terminal"), "{said}");
    assert_kept(&lab, &said);

    // A terminal on stdin alone is not enough: the question would not be seen.
    let lab = Lab::new(&[("docs", &[busy()])]);
    let pty = nix::pty::openpty(None, None).unwrap();
    let mut command = lab.terminate(&["--yes"]);
    command.stdin(Stdio::from(pty.slave));
    let redirected = output(command).await;
    assert_eq!(redirected.status.code(), Some(10));
    assert_kept(&lab, &String::from_utf8(redirected.stderr).unwrap());
    drop(pty.master);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_unflushed_replaces_only_the_second_question() {
    let lab = Lab::new(&[("docs", &[busy(), busy()])]);
    let run = output(lab.terminate(&["--yes", "--discard-unflushed"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(0), "{said}");
    assert_eq!(run.stdout, b"terminated: id=box-1 name=web\n");
    assert!(
        said.contains("space 'docs': the mountpoint is busy"),
        "{said}"
    );
    assert!(
        said.contains("'docs' after a forced unmount: the mountpoint is busy"),
        "{said}"
    );
    assert!(!said.contains(QUESTION), "{said}");
    assert_eq!(lab.asked(), [("docs".into(), false), ("docs".into(), true)]);
    lab.assert_terminated(true);

    let lab = Lab::new(&[("docs", &[busy()])]);
    let run = output(lab.terminate(&["--discard-unflushed"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(10), "{said}");
    assert!(said.contains("terminate 'web' (box-1)? [y/N]"), "{said}");
    assert_eq!(lab.asked(), Vec::<Asked>::new());
    lab.assert_terminated(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_is_not_attached_causes_no_question() {
    let absent = [Reply::Core(CoreErrorCode::NotFound)];
    let lab = Lab::new(&[("docs", &absent), ("work", &[])]);
    let run = output(lab.terminate(&["--yes"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let docs = || ("docs".to_owned(), false);
    // The Node is asked again, because a Space is unknown there while it registers.
    assert_eq!(lab.asked(), [docs(), ("work".into(), false), docs()]);
    assert!(!String::from_utf8(run.stderr).unwrap().contains("space '"));
    lab.assert_terminated(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_registers_again_is_unmounted_before_the_node_goes() {
    let absent = Reply::Core(CoreErrorCode::NotFound);
    let lab = Lab::new(&[("docs", &[absent.clone(), busy()])]);
    let run = output(limited(&lab, &["--yes"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(10), "{said}");
    assert!(
        said.contains("space 'docs': the mountpoint is busy"),
        "{said}"
    );
    assert_eq!(lab.asked().len(), 2);
    assert_kept(&lab, &said);

    let lab = Lab::new(&[("docs", &[absent])]);
    let run = output(limited(&lab, &["--yes"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(lab.asked().len(), 2);
    lab.assert_terminated(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_configured_space_is_named_if_the_node_cannot_answer() {
    let lost = [Reply::Bus(BusErrorCode::Io)];
    for revoked in [false, true] {
        let lab = Lab::new(&[("docs", &lost), ("work", &[])]);
        if revoked {
            lab.set_state(HostBindingState::Revoked);
        }
        let run = OnTerminal::start(lab.terminate(&["--yes"]), "");
        run.wait_for(QUESTION).await;
        let contacted = usize::from(!revoked);
        assert_eq!(lab.asked().len(), contacted);
        let mut run = run;
        run.enter("y\n");
        let (code, _, screen) = run.end().await;
        assert_eq!(code, 0, "{screen}");
        assert!(screen.contains("in Spaces 'docs', 'work' may"), "{screen}");
        assert_eq!(screen.matches("it may not be attached there").count(), 2);
        // There is nobody to force.
        assert_eq!(lab.asked().len(), contacted);
        lab.assert_terminated(true);
    }

    let lab = Lab::new(&[("docs", &lost)]);
    lab.set_state(HostBindingState::Pending);
    let run = output(lab.terminate(&["--yes"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(
        lab.asked().is_empty(),
        "a Node that was never paired holds no Space"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_the_command_after_the_space_has_unmounted_terminates_the_node() {
    let lab = Lab::new(&[("docs", &[busy()])]);
    let first = output(lab.terminate(&["--yes"])).await;
    assert_eq!(first.status.code(), Some(10));
    lab.assert_terminated(false);
    let second = output(lab.terminate(&["--yes"])).await;
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    assert_eq!(second.stdout, b"terminated: id=box-1 name=web\n");
    lab.assert_terminated(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spaces_that_cannot_be_listed_keep_the_node_unless_their_edits_may_be_lost() {
    let lab = Lab::new(&[("docs", &[])]);
    let spaces = lab.tmp.path().join("spaces");
    fs::set_permissions(&spaces, fs::Permissions::from_mode(0o755)).unwrap();
    let run = output(lab.terminate(&["--yes"])).await;
    assert_eq!(run.status.code(), Some(74), "{run:?}");
    let said = String::from_utf8(run.stderr).unwrap();
    assert!(said.contains("cannot be listed"), "{said}");
    lab.assert_terminated(false);
    let run = output(lab.terminate(&["--yes", "--discard-unflushed"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(lab.asked(), Vec::<Asked>::new());
    lab.assert_terminated(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_plugin_is_found_before_a_space_is_unmounted() {
    let lab = Lab::new(&[("docs", &[])]);
    fs::remove_file(lab.tmp.path().join("bin/kleya-node-mock")).unwrap();
    let run = output(lab.terminate(&["--yes"])).await;
    assert_ne!(run.status.code(), Some(0));
    assert_eq!(lab.asked(), Vec::<Asked>::new());
    lab.assert_terminated(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cap_disable_keeps_a_space_registered_that_refuses_to_unmount() {
    let (tmp, _bin_dir, run_dir, cfg_path) = setup_env_dir();
    let spaces = CapabilityName::new("spaces").unwrap();
    let socket = capability_socket_path(&run_dir, &spaces, "docs").unwrap();
    let space = PrivateUnixListener::bind(socket.clone()).unwrap();
    let descriptor = CapabilityDescriptor {
        capability: spaces.clone(),
        instance: "docs".into(),
        alpn: AlpnName::space_v1(),
        route_key: None,
        auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
        control_socket: socket.display().to_string(),
        revision: "rev42".into(),
        ipc_version: IpcVersion::V1,
    };
    let (asked, was_asked) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let refused = SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: "the mountpoint is busy".into(),
        };
        for answer in [refused, unmounted(false, None)] {
            let mut stream = space.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            let plain = matches!(request, SpaceIpcRequest::Unmount { force: false, .. });
            assert!(plain, "{request:?}");
            write_frame(&mut stream, &answer).await.unwrap();
        }
        // The last one is not answered.
        let mut stream = space.accept().await;
        read_frame::<_, SpaceIpcRequest>(&mut stream).await.unwrap();
        asked.send(stream).unwrap();
    });
    let unregistered = Arc::new(Mutex::new(0));
    let count = Arc::clone(&unregistered);
    let kleyad = PrivateUnixListener::bind(run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    tokio::spawn(async move {
        loop {
            let mut stream = kleyad.accept().await;
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                let answer = match request {
                    BusRequest::ListCapabilities => BusResponse::Capabilities {
                        capabilities: vec![descriptor.clone()],
                    },
                    BusRequest::UnregisterCapability { .. } => {
                        *count.lock().unwrap() += 1;
                        BusResponse::Ok
                    }
                    other => unreachable!("unexpected request {other:?}"),
                };
                write_frame(&mut stream, &answer).await.unwrap();
            }
        }
    });
    let disable = || {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", tmp.path())
            .env("KLEYA_RUNTIME_DIR", &run_dir)
            .arg("--config")
            .arg(&cfg_path)
            .args(["cap", "disable", "spaces"]);
        command
    };
    for (code, calls) in [(74, 0), (0, 1)] {
        let run = output(disable()).await;
        assert_eq!(run.status.code(), Some(code), "{run:?}");
        assert_eq!(*unregistered.lock().unwrap(), calls);
        let said = String::from_utf8(run.stderr).unwrap();
        assert_eq!(
            said.contains("the mountpoint is busy"),
            code == 74,
            "{said}"
        );
    }
    let command = OnTerminal::start(disable(), "");
    let _unanswered = was_asked.await.unwrap();
    command.interrupt();
    let (code, _, screen) = command.end().await;
    assert_eq!(code, 130, "{screen}");
    let says = "space 'docs' is still being unmounted";
    assert!(screen.contains(says), "{screen}");
    assert_eq!(*unregistered.lock().unwrap(), 1, "it stays registered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reason_of_a_space_cannot_change_what_the_question_says() {
    let hostile = || {
        Reply::Space(Box::new(SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: super::display_text::hostile(),
        }))
    };
    let lab = Lab::new(&[("alpha", &[hostile(), hostile()])]);
    let mut command = OnTerminal::start(lab.terminate(&["--yes"]), "");
    command.wait_for(QUESTION).await;
    command.enter("n\n");
    let (code, stdout, screen) = command.end().await;
    assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
    // The terminal itself puts a carriage return before each line feed.
    let screen = screen.replace("\r\n", "\n");
    super::display_text::assert_escaped(&screen);
    assert_kept(&lab, &screen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_reply_of_a_space_confirms_nothing() {
    let invalid = || {
        Reply::Space(Box::new(SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: String::new(),
        }))
    };
    let lab = Lab::new(&[("alpha", &[invalid(), invalid()])]);
    let result = output(lab.terminate(&["--yes"])).await;
    assert_eq!(result.status.code(), Some(10), "{result:?}");
    lab.assert_terminated(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_frame_of_a_node_does_not_end_the_unmounting() {
    let lab = Lab::new(&[("alpha", &[Reply::Invalid]), ("beta", &[])]);
    let result = output(lab.terminate(&["--yes", "--discard-unflushed"])).await;
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let said = String::from_utf8(result.stderr).unwrap();
    let named = "space 'alpha': io: the Node's kleyad sent an invalid CoreFrame\n";
    assert_eq!(said, named);
    let asked = [("alpha", false), ("beta", false), ("alpha", true)];
    let asked = asked.map(|(space, forced)| (space.to_owned(), forced));
    assert_eq!(lab.asked(), asked);
    lab.assert_terminated(true);
}

/// No command reads the edits of a fenced workspace back from the bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_in_quarantine_keep_the_node() {
    let quarantined = DurabilityStatus {
        workspaces: Vec::new(),
        unpublished_areas: vec![UnpublishedArea::Quarantine],
        ..DurabilityStatus::default()
    };
    let lab = Lab::new(&[(
        "docs",
        &[Reply::Space(Box::new(unmounted(true, Some(quarantined))))],
    )]);
    let run = output(lab.terminate(&["--yes"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(10), "{said}");
    let named = "quarantined edits in ws/.quarantine/";
    assert!(said.contains(named), "{said}");
    lab.assert_terminated(false);
}

/// It is gone already, so the Node is not kept for it. But whoever counts on it has to know.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_that_were_lost_when_a_grant_ended_are_named() {
    let answer = SpaceIpcResponse::Unmounted {
        store_retained: false,
        durability: Some(DurabilityStatus::default()),
        stuck_mount: None,
        lost_writes: Some("not all was stored when the grant ended".into()),
        refused_writes: vec![RefusedWrite {
            path: "ws/main/a.log".into(),
            workspace: None,
            reason: RefusedWriteReason::ReadOnly,
            count: 1,
            first_at: 1,
            last_at: 1,
        }],
        refused_writes_left_out: 0,
        host_files_left: None,
    };
    let lab = Lab::new(&[("docs", &[Reply::Space(Box::new(answer))])]);
    let run = output(lab.terminate(&["--yes"])).await;
    let said = String::from_utf8(run.stderr).unwrap();
    assert_eq!(run.status.code(), Some(0), "{said}");
    assert!(said.contains("not all was stored when"), "{said}");
    assert!(said.contains("'ws/main/a.log' (read-only here)"), "{said}");
    lab.assert_terminated(true);
}

/// Data that is never uploaded is lost with the Node. That is said, and asks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpublished_data_is_named_and_does_not_keep_the_node() {
    let areas = vec![UnpublishedArea::Repo, UnpublishedArea::Artifacts];
    let unpublished = DurabilityStatus {
        workspaces: Vec::new(),
        unpublished_areas: areas,
        ..DurabilityStatus::default()
    };
    for (durability, says) in [
        (
            Some(unpublished),
            "it has local changes in repo/, local changes in artifacts/ that only this host can \
             show; that is lost with the Node",
        ),
        (None, "it may have data that was never uploaded"),
    ] {
        let lab = Lab::new(&[(
            "docs",
            &[Reply::Space(Box::new(unmounted(true, durability)))],
        )]);
        let run = output(lab.terminate(&["--yes"])).await;
        let said = String::from_utf8(run.stderr).unwrap();
        assert_eq!(run.status.code(), Some(0), "{said}");
        assert!(said.contains(&format!("space 'docs': {says}")), "{said}");
        assert!(!said.contains(QUESTION), "{said}");
        assert_eq!(lab.asked(), [("docs".into(), false)]);
        lab.assert_terminated(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_is_gone_is_said_to_have_had_stored_secrets() {
    let lab = Lab::new(&[]);
    let creds = lab.tmp.path().join(".config/kleya/creds");
    fs::create_dir_all(&creds).unwrap();
    fs::set_permissions(&creds, fs::Permissions::from_mode(0o700)).unwrap();
    let list = creds.join("deliveries.jsonl");
    let line = |host_id: &str, name: &str| {
        let entry = serde_json::json!({
            "time": 1, "node": "a", "host_id": host_id, "name": name, "variable": "NPM_TOKEN",
            "fingerprint": "0".repeat(16), "approved": false,
        });
        format!("{entry}\n")
    };
    fs::write(&list, line(UPDATED_NODE, "npm") + &line("other", "docs")).unwrap();
    fs::set_permissions(&list, fs::Permissions::from_mode(0o600)).unwrap();
    let run = output(lab.terminate(&["--yes"])).await;
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert_eq!(run.stdout, b"terminated: id=box-1 name=web\n");
    let said = String::from_utf8(run.stderr).unwrap();
    let expected = "node 'box-1' had got stored secrets, and each works until its issuer ends it: \
                    npm (NPM_TOKEN, 0000000000000000). If a program there can have passed them \
                    on, end them there";
    assert!(said.contains(expected), "{said}");
    assert!(!said.contains("docs"), "{said}");
    lab.assert_terminated(true);
}

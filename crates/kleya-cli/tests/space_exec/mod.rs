//! `kleya space exec` and `ws attach` with a scripted `kleya-spaced`.

use super::{kleya_bin, on_terminal::OnTerminal, setup_env_dir};
use kleya_core::CapabilityName;
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use space_core::model::{
    HostFilesPlace, HostFilesTool, LeaseMode, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
    WorkspaceLeaseState,
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

/// Far longer than anything here takes, so that only a hang reaches it.
const PATIENCE: Duration = Duration::from_secs(30);

/// A program that says when it runs, and that it was asked to end.
const OBEDIENT: &str = "trap 'echo asked; exit 3' TERM; echo runs; while :; do sleep 0.05; done";
/// One that runs for longer than a few looks at the lease, and ends by itself.
const SHORT: &str = "echo runs; sleep 5; echo done; exit 7";

struct Host {
    tmp: tempfile::TempDir,
    run: PathBuf,
    config: PathBuf,
    /// Answer to `ws-lease`.
    lease: Arc<Mutex<SpaceIpcResponse>>,
    /// Modes that `ws-attach` asked for.
    modes: Arc<Mutex<Vec<Option<LeaseMode>>>>,
    /// Where the Space is mounted, with the workspace `main`.
    mountpoint: Option<PathBuf>,
    /// Further variables in the answer to `exec-env`.
    synced: Vec<(String, String)>,
    /// Why `exec-env` is refused, if it is.
    refusal: Option<&'static str>,
    /// Whether the daemon is from before host files.
    is_before_host_files: bool,
    /// Directory that it gives for host files.
    outside: Option<PathBuf>,
}

impl Host {
    fn new(state: WorkspaceLeaseState) -> Self {
        let (tmp, _bin, run, config) = setup_env_dir();
        let mountpoint = tmp.path().canonicalize().unwrap().join("mnt");
        std::fs::create_dir_all(mountpoint.join("ws/main/src")).unwrap();
        Self {
            mountpoint: Some(mountpoint),
            synced: Vec::new(),
            tmp,
            run,
            config,
            lease: Arc::new(Mutex::new(SpaceIpcResponse::WsLease { state })),
            modes: Arc::default(),
            refusal: None,
            is_before_host_files: false,
            outside: None,
        }
    }

    /// Answer as the daemon of `demo` until the task is aborted.
    fn serve(&self) -> JoinHandle<()> {
        let spaces = CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&self.run, &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let (lease, modes) = (Arc::clone(&self.lease), Arc::clone(&self.modes));
        let mountpoint = self.mountpoint.as_ref();
        let mountpoint = mountpoint.map(|path| path.display().to_string());
        let mut env = BTreeMap::from([("FROM_SPACE".to_owned(), "yes".to_owned())]);
        env.extend(self.synced.clone());
        let refusal = self.refusal;
        let is_before_host_files = self.is_before_host_files;
        let host_files = self.outside.as_ref().map(|path| HostFilesPlace {
            path: Some(path.display().to_string()),
            tools: [HostFilesTool::Pnpm, HostFilesTool::Uv].into(),
            created: false,
            error: None,
        });
        tokio::spawn(async move {
            loop {
                let mut stream = listener.accept().await;
                let Ok(request) = read_frame::<_, SpaceIpcRequest>(&mut stream).await else {
                    continue;
                };
                let answer = match request {
                    SpaceIpcRequest::ExecEnv {
                        host_files: true, ..
                    } if is_before_host_files => SpaceIpcResponse::Error {
                        code: SpaceIpcErrorCode::Invalid,
                        reason: "invalid SpaceIpcRequest JSON: unknown field `host_files`, \
                                 expected `ipc_version`"
                            .to_owned(),
                    },
                    SpaceIpcRequest::ExecEnv { .. } => match refusal {
                        None => SpaceIpcResponse::ExecEnv {
                            env: env.clone(),
                            mountpoint: mountpoint.clone(),
                            host_files: host_files.clone(),
                        },
                        Some(reason) => SpaceIpcResponse::Error {
                            code: SpaceIpcErrorCode::Invalid,
                            reason: reason.to_owned(),
                        },
                    },
                    SpaceIpcRequest::WsLease { workspace, .. } => {
                        assert_eq!(workspace.as_str(), "main");
                        lease.lock().unwrap().clone()
                    }
                    SpaceIpcRequest::WsAttach { mode, .. } => {
                        modes.lock().unwrap().push(mode);
                        SpaceIpcResponse::Ok
                    }
                    // Without an answer to this, the Space is taken for a mounted one, and
                    // nothing is said of quarantines.
                    SpaceIpcRequest::Status { .. } | SpaceIpcRequest::Checkouts { .. } => {
                        SpaceIpcResponse::Error {
                            code: SpaceIpcErrorCode::Io,
                            reason: "this is not known".into(),
                        }
                    }
                    other => unreachable!("unexpected request {other:?}"),
                };
                // The program may have been stopped meanwhile.
                let _ = write_frame(&mut stream, &answer).await;
            }
        })
    }

    fn answer(&self, lease: SpaceIpcResponse) {
        *self.lease.lock().unwrap() = lease;
    }

    fn space(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        // What the caller of the tests has chosen for these tools would count as a choice here.
        for (name, _) in std::env::vars_os() {
            let tools = ["UV_", "PNPM_", "pnpm_", "npm_config_", "CARGO_"];
            if tools
                .iter()
                .any(|tool| name.to_string_lossy().starts_with(tool))
            {
                command.env_remove(name);
            }
        }
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", &self.run)
            .arg("--config")
            .arg(&self.config)
            .arg("space")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn exec(&self, script: &str) -> Command {
        let args = [
            "exec", "demo", "--ws", "main", "--", "/bin/sh", "-c", script,
        ];
        self.space(&args)
    }
}

/// Wait until the program of `child` runs, whose first line says so.
async fn until_it_runs(child: &mut Child) -> BufReader<tokio::process::ChildStdout> {
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let read = timeout(PATIENCE, stdout.read_line(&mut line)).await;
    read.unwrap().unwrap();
    assert_eq!(line, "runs\n");
    stdout
}

/// Exit code, what the program printed after its first line, and stderr.
async fn ended(
    child: Child,
    mut stdout: BufReader<tokio::process::ChildStdout>,
) -> (Option<i32>, String, String) {
    let mut printed = String::new();
    let read = timeout(PATIENCE, stdout.read_to_string(&mut printed)).await;
    read.unwrap().unwrap();
    let Output { status, stderr, .. } = child.wait_with_output().await.unwrap();
    let stderr = crate::own_config::without_config(&String::from_utf8(stderr).unwrap());
    (status.code(), printed, stderr)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_workspace_stops_its_program_with_exit_code_75() {
    for (state, told) in [
        (WorkspaceLeaseState::Paused, "is paused"),
        (WorkspaceLeaseState::Fenced, "is fenced"),
    ] {
        let host = Host::new(WorkspaceLeaseState::Held);
        let daemon = host.serve();
        let mut child = host.exec(OBEDIENT).spawn().unwrap();
        let stdout = until_it_runs(&mut child).await;
        host.answer(SpaceIpcResponse::WsLease { state });
        let (code, printed, stderr) = ended(child, stdout).await;
        assert_eq!((code, printed.as_str()), (Some(75), "asked\n"), "{stderr}");
        assert!(stderr.contains(told), "{stderr}");
        assert!(stderr.contains("the command was stopped"), "{stderr}");
        daemon.abort();
    }
}

/// A program that is stopped may not get to restore the terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_is_as_before_after_a_program_was_stopped() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let script = format!("stty raw -echo; echo changed >&2; {OBEDIENT}");
    let command = host.exec(&script).into_std();
    let terminal = OnTerminal::start(command, "");
    terminal.wait_for("changed").await;
    host.answer(SpaceIpcResponse::WsLease {
        state: WorkspaceLeaseState::Paused,
    });
    // This compares the settings.
    let (code, stdout, screen) = terminal.end().await;
    assert_eq!((code, stdout.as_str()), (75, "runs\nasked\n"), "{screen}");
    daemon.abort();
}

/// The program runs a job in the foreground, as a shell does, and ends without it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shell_has_its_terminal_back_after_a_program_was_stopped() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let exec = host
        .exec("set -m; stty -echo; (echo job; exec sleep 10) >&2")
        .into_std();
    let mut command = std::process::Command::new("setsid");
    command.args(["--ctty", "--wait", "sh", "-c"]);
    command.arg("\"$0\" \"$@\"; echo exit $?; ps -o pgid=,tpgid= -p $$");
    command.arg(exec.get_program()).args(exec.get_args());
    let set = exec
        .get_envs()
        .filter_map(|(key, value)| Some((key, value?)));
    command.envs(set).stdout(Stdio::piped());
    let terminal = OnTerminal::start(command, "");
    terminal.wait_for("job").await;
    host.answer(SpaceIpcResponse::WsLease {
        state: WorkspaceLeaseState::Paused,
    });
    let (_, stdout, screen) = terminal.end().await;
    let (exit, groups) = stdout.trim().split_once('\n').unwrap();
    assert_eq!(exit, "exit 75", "{screen}");
    let groups: Vec<&str> = groups.split_whitespace().collect();
    assert!(
        matches!(groups[..], [own, front] if own == front),
        "{groups:?}"
    );
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_started_in_a_lost_workspace() {
    for state in [WorkspaceLeaseState::Paused, WorkspaceLeaseState::Fenced] {
        let host = Host::new(state);
        let daemon = host.serve();
        let output = host.exec("echo runs").output().await.unwrap();
        assert_eq!(output.status.code(), Some(75), "{output:?}");
        assert_eq!(output.stdout, Vec::<u8>::new());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("the command was not started"), "{stderr}");
        daemon.abort();
    }
}

/// `kleya update` leaves the daemon of a mounted Space as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_from_before_an_update_is_named_as_the_cause() {
    let old = "invalid SpaceIpcRequest JSON: unknown field `sign_program`, expected `ipc_version` \
               or `workspace`";
    for (reason, is_old) in [(old, true), ("another reason", false)] {
        let mut host = Host::new(WorkspaceLeaseState::Held);
        host.refusal = Some(reason);
        let daemon = host.serve();
        let output = host.exec("echo runs").output().await.unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(output.stdout, Vec::<u8>::new());
        let stderr = String::from_utf8(output.stderr).unwrap();
        let told =
            stderr.contains("older than this kleya") && stderr.contains("space unmount demo");
        assert_eq!(told, is_old, "{stderr}");
        assert_eq!(stderr.contains(reason), !is_old, "{stderr}");
        daemon.abort();
    }
}

/// Its programs start all the same, only without host files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_from_before_host_files_still_starts_programs() {
    let mut host = Host::new(WorkspaceLeaseState::Held);
    host.is_before_host_files = true;
    let daemon = host.serve();
    // Nobody may ask it for the build of the daemon, because nothing fails.
    let kleyad = PrivateUnixListener::bind(host.run.join(KLEYAD_SOCKET_NAME)).unwrap();
    let script = "echo runs; test -z \"${KLEYA_HOST_DIR+set}\"";
    let (code, stdout, stderr) = output(host.exec(script)).await;
    assert_eq!((code, &*stdout), (Some(0), "runs\n"), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("packages and build files go into the mount"));
    assert!(stderr.contains("`kleya space unmount demo`"), "{stderr}");
    // Whoever does not want them does not have to know.
    let args = [
        "exec",
        "demo",
        "--ws",
        "main",
        "--no-host-files",
        "--",
        "true",
    ];
    let (code, _, stderr) = output(host.space(&args)).await;
    assert_eq!((code, &*stderr), (Some(0), ""));
    let asked = timeout(Duration::from_millis(50), kleyad.accept()).await;
    assert!(asked.is_err(), "the build was looked up");
    daemon.abort();
}

/// An interrupt also ends the programs of the look, which must not count as an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_before_the_program_runs_starts_nothing() {
    let mut host = Host::new(WorkspaceLeaseState::Held);
    host.outside = Some(host.tmp.path().join("files"));
    let daemon = host.serve();
    let (bin, asked) = (host.tmp.path().join("tools"), host.tmp.path().join("asked"));
    fs::create_dir(&bin).unwrap();
    let uv = format!("#!/bin/sh\ntouch '{}'\nexec sleep 9\n", asked.display());
    fs::write(bin.join("uv"), uv).unwrap();
    fs::set_permissions(bin.join("uv"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = host.exec("echo runs");
    let path = std::env::join_paths([bin, "/usr/bin".into(), "/bin".into()]).unwrap();
    let child = command.env("PATH", path).spawn().unwrap();
    let until_asked = async {
        while !asked.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(PATIENCE, until_asked).await.unwrap();
    let begun = std::time::Instant::now();
    let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
    kill(pid, Signal::SIGINT).unwrap();
    let ended = timeout(PATIENCE, child.wait_with_output()).await.unwrap();
    let ended = ended.unwrap();
    assert_eq!((ended.status.code(), &*ended.stdout), (Some(130), &b""[..]));
    assert!(begun.elapsed() < Duration::from_secs(8), "it did not wait");
    daemon.abort();
}

/// A daemon that restarts may hold the lease afterwards, so silence stops nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_goes_on_unless_its_workspace_is_known_to_be_lost() {
    let answers = [
        None,
        Some(SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: "a reason".into(),
        }),
        Some(SpaceIpcResponse::WsLease {
            state: WorkspaceLeaseState::Absent,
        }),
        Some(SpaceIpcResponse::WsLease {
            state: WorkspaceLeaseState::Held,
        }),
    ];
    let run = |answer: Option<SpaceIpcResponse>| async move {
        let host = Host::new(WorkspaceLeaseState::Held);
        let daemon = host.serve();
        let script = format!("test \"$FROM_SPACE\" = yes || exit 1; {SHORT}");
        let mut child = host.exec(&script).spawn().unwrap();
        let stdout = until_it_runs(&mut child).await;
        let said = format!("{answer:?}");
        match answer {
            Some(answer) => host.answer(answer),
            None => daemon.abort(),
        }
        let (code, printed, stderr) = ended(child, stdout).await;
        assert_eq!((code, printed.as_str()), (Some(7), "done\n"), "{said}");
        assert_eq!(stderr, "", "{said}");
        daemon.abort();
    };
    let together: tokio::task::JoinSet<()> = answers.into_iter().map(run).collect();
    together.join_all().await;
}

/// The daemon knows the mode of the Space, and applies it if the person gives none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_attach_sends_only_a_mode_that_was_given() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let attach = ["ws", "attach", "demo", "main"];
    for mode in [
        &[][..],
        &["--lease-mode", "strict"],
        &["--lease-mode", "optimistic"],
    ] {
        let output = host.space(&[&attach, mode].concat()).output().await;
        assert_eq!(output.unwrap().status.code(), Some(0));
    }
    let expected = [None, Some(LeaseMode::Strict), Some(LeaseMode::Optimistic)];
    assert_eq!(*host.modes.lock().unwrap(), expected);
    daemon.abort();
}

/// Exit code, stdout and stderr of a command that ends by itself.
async fn output(mut command: Command) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = timeout(PATIENCE, command.output()).await.unwrap().unwrap();
    let text = |bytes| crate::own_config::without_config(&String::from_utf8(bytes).unwrap());
    (status.code(), text(stdout), text(stderr))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_starts_in_its_workspace_unless_it_is_there_already() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let mount = host.mountpoint.clone().unwrap();
    std::fs::create_dir_all(mount.join("ws/other")).unwrap();
    let root = mount.join("ws/main");
    for (from, expected) in [
        (host.tmp.path().to_path_buf(), &root),
        (mount.join("ws/other"), &root),
        (root.clone(), &root),
        (root.join("src"), &root.join("src")),
    ] {
        let mut command = host.exec("echo \"$PWD\"; pwd -P");
        command.current_dir(&from);
        let (code, stdout, stderr) = output(command).await;
        assert_eq!((code, stderr.as_str()), (Some(0), ""), "{from:?}");
        let expected = expected.display();
        assert_eq!(stdout, format!("{expected}\n{expected}\n"), "{from:?}");
    }
    // A shell corrects the variable itself, and other programs go by it.
    let mut command = host.space(&["exec", "demo", "--ws", "main", "--", "env"]);
    command
        .current_dir(host.tmp.path())
        .env("PWD", "/elsewhere");
    let (code, stdout, stderr) = output(command).await;
    assert_eq!(code, Some(0), "{stderr}");
    let expected = format!("PWD={}", root.display());
    assert!(stdout.lines().any(|line| line == expected), "{stdout}");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_started_without_a_mount_or_a_workspace_in_it() {
    let mut host = Host::new(WorkspaceLeaseState::Held);
    // No daemon runs.
    let (code, stdout, stderr) = output(host.exec("echo runs")).await;
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    let command = "kleya space attach demo --node <NODE> --ws main";
    assert!(stderr.contains(command), "{stderr}");

    let mount = host.mountpoint.take().unwrap();
    let daemon = host.serve();
    let (code, stdout, stderr) = output(host.exec("echo runs")).await;
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    assert!(stderr.contains("is not mounted on this host"), "{stderr}");
    daemon.abort();
    let _ = daemon.await;

    std::fs::remove_dir_all(mount.join("ws")).unwrap();
    host.mountpoint = Some(mount);
    let daemon = host.serve();
    let (code, stdout, stderr) = output(host.exec("echo runs")).await;
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    let command = "kleya space ws attach demo main";
    assert!(stderr.contains(command), "{stderr}");
    daemon.abort();
}

/// Its input ends at once, and a login shell ends with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_program_a_shell_is_started() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let mut command = host.space(&["exec", "demo", "--ws", "main"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"echo shell in \"$(pwd -P)\"; exit 7\n")
        .await
        .unwrap();
    drop(stdin);
    let ended = timeout(PATIENCE, child.wait_with_output()).await;
    let ended = ended.unwrap().unwrap();
    assert_eq!(ended.status.code(), Some(7), "{ended:?}");
    let root = host.mountpoint.as_ref().unwrap().join("ws/main");
    let expected = format!("shell in {}\n", root.display());
    let stdout = String::from_utf8(ended.stdout).unwrap();
    assert!(stdout.ends_with(&expected), "{stdout}");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unwatched_program_outlives_its_workspace_but_is_not_started_in_a_lost_one() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let exec = |script: &str| {
        let args = ["exec", "demo", "--ws", "main", "--no-watch", "--"];
        host.space(&[&args[..], &["/bin/sh", "-c", script]].concat())
    };
    let mut child = exec(SHORT).spawn().unwrap();
    let stdout = until_it_runs(&mut child).await;
    let lost = SpaceIpcResponse::WsLease {
        state: WorkspaceLeaseState::Fenced,
    };
    host.answer(lost);
    let (code, printed, stderr) = ended(child, stdout).await;
    assert_eq!((code, printed.as_str()), (Some(7), "done\n"), "{stderr}");
    assert_eq!(stderr, "");

    let (code, stdout, stderr) = output(exec("echo runs")).await;
    assert_eq!((code, stdout.as_str()), (Some(75), ""), "{stderr}");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_a_signal_ends_has_the_status_that_a_shell_gives_it() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let (code, _, stderr) = output(host.exec("kill -KILL $$")).await;
    assert_eq!(code, Some(137), "{stderr}");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_of_the_program_is_not_called_one_of_kleya() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let (code, stdout, stderr) =
        output(host.exec("kill -INT $PPID; sleep 0.3; echo goes on")).await;
    assert_eq!((code, stdout.as_str()), (Some(0), "goes on\n"), "{stderr}");
    assert!(!stderr.contains("SIGINT"), "{stderr}");
    daemon.abort();
}

/// Whoever started `kleya` signals the program, and learns by which signal it ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unwatched_program_takes_the_place_of_kleya() {
    let host = Host::new(WorkspaceLeaseState::Held);
    let daemon = host.serve();
    let script = "echo $$; kill -KILL $$";
    let args = ["exec", "demo", "--ws", "main", "--no-watch", "--"];
    let mut command = host.space(&[&args[..], &["/bin/sh", "-c", script]].concat());
    let child = command.spawn().unwrap();
    let started = child.id().unwrap();
    let ended = timeout(PATIENCE, child.wait_with_output()).await;
    let ended = ended.unwrap().unwrap();
    let stdout = String::from_utf8(ended.stdout).unwrap();
    assert_eq!(stdout, format!("{started}\n"));
    let signal = std::os::unix::process::ExitStatusExt::signal(&ended.status);
    assert_eq!(signal, Some(9), "{:?}", ended.status);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_of_the_space_replaces_those_of_the_caller() {
    let script = "echo \"${ANTHROPIC_API_KEY-none} ${OPENAI_API_KEY-none} $GH_TOKEN\"";
    let mut host = Host::new(WorkspaceLeaseState::Held);
    for (synced, expected) in [
        ("GH_TOKEN", "caller caller synced\n"),
        ("OPENAI_API_KEY", "none synced caller\n"),
    ] {
        host.synced = vec![(synced.to_owned(), "synced".to_owned())];
        let daemon = host.serve();
        let mut command = host.exec(script);
        for name in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GH_TOKEN"] {
            command.env(name, "caller");
        }
        let (code, stdout, stderr) = output(command).await;
        assert_eq!((code, stdout.as_str()), (Some(0), expected), "{stderr}");
        daemon.abort();
        let _ = daemon.await;
    }
}

/// `kleya node harness --space` brings the variables of the preset `git` so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_author_that_the_caller_brings_is_not_called_invented() {
    const FIELDS: [(&str, &str); 4] = [
        ("GIT_AUTHOR_NAME", "kleya-space-main"),
        ("GIT_AUTHOR_EMAIL", "main@demo.kleya.invalid"),
        ("GIT_COMMITTER_NAME", "kleya-space-main"),
        ("GIT_COMMITTER_EMAIL", "main@demo.kleya.invalid"),
    ];
    let mut host = Host::new(WorkspaceLeaseState::Held);
    let owned = |(name, value): (&str, &str)| (name.to_owned(), value.to_owned());
    host.synced = FIELDS.map(owned).into();
    let daemon = host.serve();
    for (brought, invented) in [(0, Some("author")), (2, Some("committer")), (4, None)] {
        let mut args = vec!["exec", "--ws", "main"];
        for (name, _) in &FIELDS[..brought] {
            args.extend(["--own-variable", name]);
        }
        args.extend([
            "demo",
            "--",
            "/bin/sh",
            "-c",
            "echo \"$GIT_COMMITTER_NAME\"",
        ]);
        let mut command = host.space(&args);
        for (name, _) in &FIELDS[..brought] {
            command.env(name, "A");
        }
        let (code, stdout, stderr) = output(command).await;
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(stdout == "A\n", brought == 4, "{stdout}");
        match invented {
            Some(role) => assert!(stderr.contains(&format!("invented {role} '")), "{stderr}"),
            None => assert_eq!(stderr, "", "{brought}"),
        }
    }
    daemon.abort();
}

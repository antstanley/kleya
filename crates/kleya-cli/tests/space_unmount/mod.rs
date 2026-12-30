//! `kleya space unmount`, `status`, `ws flush` and `ws release` with a scripted `kleya-spaced`.

use super::{
    kleya_bin,
    on_terminal::{OnTerminal, PATIENCE},
    setup_env_dir, write_exec,
};
use kleya_core::CapabilityName;
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusHello, BusRequest, BusResponse,
    PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use space_core::model::{
    DurabilityStatus, HostFilesStatus, HostFilesTool, LocalStoreRecord, RefusedWrite,
    RefusedWriteReason, SharedPublicationState, SharedPublicationStatus, SpaceId,
    SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName, UnpublishedArea,
    WorkspaceDurability, WorkspaceFlushState, WorkspaceName, LOCAL_STORE_RECORD_FILE,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::Instant,
};

const EDITS: &str = "edits of 'main' (2 files, 70 bytes)";

fn edited() -> DurabilityStatus {
    DurabilityStatus {
        workspaces: vec![WorkspaceDurability {
            workspace: WorkspaceName::new("main").unwrap(),
            state: WorkspaceFlushState::Pending,
            unflushed_files: 2,
            unflushed_bytes: 70,
            last_flush_at: Some(1_760_000_000),
            last_error: None,
        }],
        unpublished_areas: vec![UnpublishedArea::Repo],
        ..DurabilityStatus::default()
    }
}

fn space_id() -> SpaceId {
    SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32])
}

fn status(store_retained: bool, durability: Option<DurabilityStatus>) -> SpaceIpcResponse {
    SpaceIpcResponse::Status {
        space_name: SpaceName::new("demo").unwrap(),
        space_id: space_id(),
        mounted: !store_retained,
        mountpoint: None,
        leased_workspaces: Vec::new(),
        online_peers: 0,
        store_retained,
        durability,
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines: None,
        manifest_missing: false,
    }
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

/// How often `unmount` was asked for, and with which flags: force, offline, discard.
type Asked = Vec<(bool, bool, bool)>;

/// The only workspace whose flush is ever answered.
const FLUSHED: &str = "main";

struct Host {
    tmp: tempfile::TempDir,
    bin: PathBuf,
    run: PathBuf,
    config: PathBuf,
    asked: Arc<Mutex<Asked>>,
    /// Answer to a request to delete host files. Without one, whoever asks waits.
    cleaned: Arc<Mutex<Option<SpaceIpcResponse>>>,
}

impl Host {
    fn new() -> Self {
        let (tmp, bin, run, config) = setup_env_dir();
        Self {
            tmp,
            bin,
            run,
            config,
            asked: Arc::default(),
            cleaned: Arc::new(Mutex::new(Some(SpaceIpcResponse::Ok))),
        }
    }

    /// Answer as the daemon of `demo`: `status` to every question for it, `last` to an unmount.
    fn serve(&self, status: SpaceIpcResponse, last: SpaceIpcResponse) {
        let spaces = CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&self.run, &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let asked = Arc::clone(&self.asked);
        let cleaned = self.cleaned.lock().unwrap().clone();
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            loop {
                let mut stream = listener.accept().await;
                let Ok(request) = read_frame::<_, SpaceIpcRequest>(&mut stream).await else {
                    continue;
                };
                let answer = match request {
                    SpaceIpcRequest::Status { .. } => &status,
                    // Like a daemon that does not know the question.
                    SpaceIpcRequest::Checkouts { .. } => &SpaceIpcResponse::Error {
                        code: SpaceIpcErrorCode::Invalid,
                        reason: String::new(),
                    },
                    SpaceIpcRequest::CleanHostFiles { .. } => {
                        let Some(cleaned) = &cleaned else {
                            asked.lock().unwrap().push((false, false, false));
                            unanswered.push(stream);
                            continue;
                        };
                        cleaned
                    }
                    SpaceIpcRequest::WsRelease { .. } => &SpaceIpcResponse::Ok,
                    SpaceIpcRequest::WsFlush { workspace, .. } if workspace.as_str() == FLUSHED => {
                        &SpaceIpcResponse::Ok
                    }
                    SpaceIpcRequest::WsFlush { .. } => {
                        asked.lock().unwrap().push((false, false, false));
                        unanswered.push(stream);
                        continue;
                    }
                    SpaceIpcRequest::Unmount {
                        force,
                        offline,
                        discard,
                        ..
                    } => {
                        asked.lock().unwrap().push((force, offline, discard));
                        &last
                    }
                    other => unreachable!("unexpected request {other:?}"),
                };
                write_frame(&mut stream, answer).await.unwrap();
            }
        });
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join(".config/kleya/spaces")
    }

    /// Leave the record of a local store, as an earlier run does.
    fn leave_store(&self, flushed: bool) {
        let base = self.state();
        let store = LocalStoreRecord::store_dir(&base, &SpaceName::new("demo").unwrap());
        fs::create_dir_all(&store).unwrap();
        let mut record = LocalStoreRecord::new(space_id()).unwrap();
        record.flushed = flushed;
        let raw = serde_json::to_vec(&record).unwrap();
        fs::write(store.join(LOCAL_STORE_RECORD_FILE), raw).unwrap();
    }

    fn space(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.tmp.path())
            .env_remove("XDG_STATE_HOME")
            .env("KLEYA_RUNTIME_DIR", &self.run)
            .arg("--config")
            .arg(&self.config)
            .arg("space")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Run a command without a terminal. Returns its exit code, stdout and stderr.
    async fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut command = self.space(args);
        let ended = tokio::task::spawn_blocking(move || command.output().unwrap());
        let Output {
            status,
            stdout,
            stderr,
        } = ended.await.unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (status.code().unwrap(), text(stdout), text(stderr))
    }

    fn asked(&self) -> Asked {
        self.asked.lock().unwrap().clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_nothing_serves_is_named_with_the_command_that_mounts_it() {
    let host = Host::new();
    let mount = "space mount demo";
    for args in [
        &["status", "demo"][..],
        &["status", "demo", "--json"],
        &["ws", "list", "demo"],
        &["ws", "flush", "demo", "main"],
        &["unmount", "demo"],
    ] {
        let (code, stdout, stderr) = host.run(args).await;
        assert_eq!((code, stdout.as_str()), (74, ""), "{args:?}: {stderr}");
        // This host does not know the name, and could be a Node.
        for part in [
            "space 'demo'",
            "Check the name",
            mount,
            "attach demo --node",
            "repeat every other option",
        ] {
            assert!(stderr.contains(part), "no {part}: {stderr}");
        }
        assert!(!stderr.contains("os error"), "{stderr}");
    }

    let spaces = host.state();
    fs::create_dir_all(&spaces).unwrap();
    fs::set_permissions(&spaces, fs::Permissions::from_mode(0o700)).unwrap();
    let config = serde_json::json!({
        "space_name": "demo", "space_id": "1".repeat(64), "bucket": "test-bucket",
        "prefix": "", "key_store": "file",
    });
    // The mount says what is wrong with settings that are not valid.
    for settings in [config.to_string(), "{".to_owned()] {
        fs::write(spaces.join("demo.json"), settings).unwrap();
        let (code, _, stderr) = host.run(&["status", "demo"]).await;
        assert_eq!(code, 74, "{stderr}");
        let ends = stderr.trim_end().ends_with(mount);
        assert!(ends && !stderr.contains("Check the name"), "{stderr}");
    }
}

/// The error of the daemon has the command. What it cannot say is for how long this goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_login_is_named_with_the_time_since_which_nothing_was_stored() {
    let reason = "the AWS login has expired; run `aws sso login --sso-session corp`";
    let error = format!("storage adapter s3: {reason}");
    let mut durability = edited();
    durability.workspaces[0].state = WorkspaceFlushState::Failing;
    durability.workspaces[0].last_error = Some(error.clone());
    let host = Host::new();
    let failed = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: error.clone(),
    };
    host.serve(status(false, Some(durability)), failed);
    let since = "nothing has been stored in the bucket or read from it since 2025-10-09T08:53:20Z";

    let (code, stdout, stderr) = host.run(&["status", "demo"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(&error), "{stdout}");
    let hint = stderr.lines().find(|line| line.contains(since)).unwrap();
    assert!(hint.ends_with(&format!("): {reason}")), "{hint}");
    let (_, stdout, stderr) = host.run(&["status", "demo", "--json"]).await;
    assert!(
        stdout.contains(&error) && !stderr.contains(since),
        "{stderr}"
    );

    let (code, _, stderr) = host.run(&["unmount", "demo"]).await;
    assert_eq!(code, 74, "{stderr}");
    assert!(
        stderr.contains(reason) && stderr.contains(since),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_store_is_named_on_stderr_and_is_no_failure() {
    for (args, asked) in [
        (&["unmount", "demo", "--force"][..], (true, false, false)),
        (&["unmount", "demo", "--offline"], (false, true, false)),
        (&["daemon", "stop", "demo"], (false, false, false)),
    ] {
        let host = Host::new();
        host.serve(status(false, None), unmounted(true, Some(edited())));
        let (code, stdout, stderr) = host.run(args).await;
        assert_eq!((code, stdout.lines().count()), (0, 1), "{stderr}");
        let kept = "the local store of space 'demo' is kept: it has";
        assert!(stderr.contains(kept) && !stdout.contains("kept"));
        assert!(stderr.contains(EDITS), "{stderr}");
        assert!(stderr.contains("local changes in repo/"), "{stderr}");
        assert!(stderr.contains("--discard"), "{stderr}");
        assert_eq!(host.asked(), [asked]);
    }

    let host = Host::new();
    let nothing = Some(DurabilityStatus::default());
    host.serve(status(false, None), unmounted(false, nothing));
    let (code, stdout, stderr) = host.run(&["unmount", "demo"]).await;
    assert_eq!((code, stdout.as_str()), (0, "unmounted space 'demo'\n"));
    assert_eq!(stderr, "");
}

/// `answer` of a daemon that has noted something about mounts that have ended.
fn with_notes(mut answer: SpaceIpcResponse) -> SpaceIpcResponse {
    let (SpaceIpcResponse::Status {
        stuck_mount,
        lost_writes,
        ..
    }
    | SpaceIpcResponse::Unmounted {
        stuck_mount,
        lost_writes,
        ..
    }) = &mut answer
    else {
        panic!("{answer:?} has no notes");
    };
    *stuck_mount = Some("a program still waits".into());
    *lost_writes = Some("not all was stored\u{1b}[2J".into());
    answer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_ended_mounts_have_left_is_said_on_stderr() {
    let host = Host::new();
    let last = with_notes(unmounted(false, Some(DurabilityStatus::default())));
    host.serve(with_notes(status(false, None)), last);
    for args in [&["status", "demo"][..], &["unmount", "demo"]] {
        let (code, stdout, stderr) = host.run(args).await;
        assert_eq!(code, 0, "{stderr}");
        for note in ["a program still waits", "not all was stored"] {
            assert!(stderr.contains(note) && !stdout.contains(note), "{stderr}");
        }
        assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    }
    let (code, stdout, _) = host.run(&["status", "demo", "--json"]).await;
    let shown: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        (code, &shown["data"]["stuck_mount"]),
        (0, &"a program still waits".into())
    );
    let said = shown["data"]["lost_writes"].as_str().unwrap();
    assert!(said.starts_with("not all was stored"), "{said}");
}

/// `answer` with two files that lack a refused write, of which one has escape codes in its name.
fn with_refused(mut answer: SpaceIpcResponse) -> SpaceIpcResponse {
    let write = |path: &str, workspace: &str| RefusedWrite {
        path: path.into(),
        workspace: Some(WorkspaceName::new(workspace).unwrap()),
        reason: RefusedWriteReason::NoSpace,
        count: 3,
        first_at: 1_760_000_000,
        last_at: 1_760_000_009,
    };
    let (SpaceIpcResponse::Status {
        refused_writes,
        refused_writes_left_out,
        ..
    }
    | SpaceIpcResponse::Unmounted {
        refused_writes,
        refused_writes_left_out,
        ..
    }) = &mut answer
    else {
        panic!("{answer:?} has no refused writes");
    };
    *refused_writes = vec![
        write("ws/main/a\u{1b}[2J.log", "main"),
        write("ws/other/b.log", "other"),
    ];
    *refused_writes_left_out = 5;
    answer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_that_lack_a_refused_write_are_named_on_stderr() {
    let host = Host::new();
    let last = with_refused(unmounted(false, Some(DurabilityStatus::default())));
    host.serve(with_refused(status(false, None)), last);
    for args in [&["status", "demo"][..], &["unmount", "demo"]] {
        let (code, stdout, stderr) = host.run(args).await;
        assert_eq!(code, 0, "{stderr}");
        let note = "7 files of space 'demo' may lack something that programs have written, which \
                    was refused: 'ws/main/a\\u001b[2J.log' (no room on the disk), \
                    'ws/other/b.log' (no room on the disk) and 5 more. Write them again, or \
                    delete them";
        assert!(stderr.contains(note), "{stderr}");
        assert!(!stdout.contains("b.log"), "{stdout}");
    }
    let (_, stdout, _) = host.run(&["status", "demo", "--json"]).await;
    let shown: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let expected = serde_json::json!({
        "path": "ws/main/a\u{1b}[2J.log", "workspace": "main", "reason": "no-space", "count": 3,
        "first_at": 1_760_000_000, "last_at": 1_760_000_009,
    });
    assert_eq!(shown["data"]["refused_writes"][0], expected);
    assert_eq!(shown["data"]["refused_writes_left_out"], 5);
}

/// A program that reads the document finds the fields also if there is nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_in_json_always_has_the_refused_writes() {
    let host = Host::new();
    host.serve(status(false, None), unmounted(false, None));
    let (_, stdout, _) = host.run(&["status", "demo", "--json"]).await;
    let shown: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(shown["data"]["refused_writes"], serde_json::json!([]));
    assert_eq!(shown["data"]["refused_writes_left_out"], 0);
}

/// The flush has done its work, so it does not fail for a file of another workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_names_the_files_of_other_workspaces_and_succeeds() {
    let host = Host::new();
    let last = unmounted(false, None);
    host.serve(with_refused(status(false, None)), last);
    let (code, stdout, stderr) = host.run(&["ws", "flush", "demo", FLUSHED]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "flushed workspace 'main' in space 'demo'\n");
    let note = "1 file of other workspaces of space 'demo' may lack something that programs have \
                written, which was refused: 'ws/other/b.log' (no room on the disk). Write it";
    assert!(stderr.contains(note), "{stderr}");
    assert!(!stderr.contains("ws/main/"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmount_that_is_refused_fails() {
    let host = Host::new();
    let refused = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: "flush of workspace 'main' is incomplete".into(),
    };
    host.serve(status(false, None), refused);
    let (code, stdout, stderr) = host.run(&["unmount", "demo"]).await;
    assert_eq!((code, stdout.as_str()), (74, ""));
    assert!(stderr.contains("'main' is incomplete"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_without_consent_changes_nothing() {
    let host = Host::new();
    host.serve(status(false, Some(edited())), unmounted(false, None));
    let (code, stdout, stderr) = host.run(&["unmount", "demo", "--discard"]).await;
    assert_eq!((code, stdout.as_str()), (10, ""), "{stderr}");

    for (entered, code) in [("n\n", 10), ("\n", 10), ("y\n", 0)] {
        let before = host.asked().len();
        let mut on = OnTerminal::start(host.space(&["unmount", "demo", "--discard"]), "");
        on.wait_for("[y/N]").await;
        let screen = on.screen();
        for named in ["space 'demo'", EDITS, "local changes in repo/"] {
            assert!(screen.contains(named), "{screen}");
        }
        assert_eq!(host.asked().len(), before);
        on.enter(entered);
        let ended = ended(&mut on).await;
        assert_eq!(ended, code, "{}", on.screen());
        assert_eq!(host.asked().len(), before + usize::from(code == 0));
    }
    assert_eq!(host.asked(), [(false, false, true)]);
}

async fn ended(on: &mut OnTerminal) -> i32 {
    let started = Instant::now();
    loop {
        if let Some(status) = on.child.try_wait().unwrap() {
            return status.code().unwrap();
        }
        assert!(started.elapsed() < PATIENCE, "{}", on.screen());
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_with_yes_asks_nothing_and_must_delete_the_store() {
    let host = Host::new();
    host.serve(status(true, None), unmounted(false, None));
    let args = ["unmount", "demo", "--discard", "--yes", "--offline"];
    let (code, stdout, stderr) = host.run(&args).await;
    let done = "unmounted space 'demo' and deleted its local store\n";
    assert_eq!((code, stdout.as_str()), (0, done), "{stderr}");
    assert!(!stderr.contains("[y/N]"), "{stderr}");
    assert_eq!(host.asked(), [(false, true, true)]);

    let host = Host::new();
    host.serve(status(true, None), unmounted(true, Some(edited())));
    let (code, _, stderr) = host.run(&args).await;
    assert_eq!(code, 74, "{stderr}");
    assert!(stderr.contains("was not deleted"), "{stderr}");

    // The consent belongs to one option, so it is refused without that.
    let (code, _, _) = host.run(&["unmount", "demo", "--yes"]).await;
    assert_eq!(code, 2);
    assert_eq!(host.asked().len(), 1);
}

/// Answer as an idle `kleyad`.
fn serve_kleyad(run: &Path) {
    let listener = PrivateUnixListener::bind(run.join(KLEYAD_SOCKET_NAME)).unwrap();
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            while read_frame::<_, BusRequest>(&mut stream).await.is_ok() {
                write_frame(&mut stream, &BusResponse::Ok).await.unwrap();
            }
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_starts_the_daemon_for_a_store_of_an_earlier_run() {
    let host = Host::new();
    let started = host.tmp.path().join("started");
    // It has to go on for a while: `kleya` takes one that ends for one that cannot start.
    let script = format!("echo \"$@\" > '{}'\nexec sleep 5", started.display());
    write_exec(&host.bin.join("kleya-spaced"), &script);
    serve_kleyad(&host.run);

    let discard = ["unmount", "demo", "--discard", "--yes"];
    let (code, _, stderr) = host.run(&discard).await;
    assert_ne!(code, 0);
    assert!(stderr.contains("local store of space 'demo'"), "{stderr}");
    assert!(!started.exists(), "there is nothing to delete");

    host.leave_store(false);
    let (code, _, _) = host.run(&["unmount", "demo", "--discard"]).await;
    assert_eq!(code, 10);
    assert!(!started.exists(), "nobody has agreed");

    let wait_and_serve = async {
        let since = Instant::now();
        while !started.exists() {
            assert!(since.elapsed() < PATIENCE, "the daemon was not started");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        host.serve(status(true, None), unmounted(false, None));
    };
    let ((code, stdout, stderr), ()) = tokio::join!(host.run(&discard), wait_and_serve);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("deleted its local store"), "{stdout}");
    assert_eq!(host.asked(), [(false, false, true)]);
    let args = fs::read_to_string(&started).unwrap();
    // Without the directory, it would listen where nobody asks it.
    let run = host.run.display();
    assert_eq!(args, format!("serve --space demo --run-dir {run}\n"));
}

const CLEAN: [&str; 4] = ["scratch", "clean", "demo", "--host-files"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_files_are_shown_and_what_is_left_of_them_is_named() {
    let host = Host::new();
    let of = |left, complete, bytes: &[(HostFilesTool, u64)]| HostFilesStatus {
        workspace: WorkspaceName::new("main").unwrap(),
        path: "/c/kleya/workspaces/ab/main".into(),
        left,
        bytes: bytes.iter().copied().collect(),
        complete,
    };
    let mut shown = status(false, None);
    if let SpaceIpcResponse::Status { host_files, .. } = &mut shown {
        *host_files = vec![
            of(false, false, &[(HostFilesTool::Uv, 9)]),
            of(true, false, &[]),
        ];
    }
    let mut last = unmounted(false, None);
    if let SpaceIpcResponse::Unmounted {
        host_files_left, ..
    } = &mut last
    {
        *host_files_left = Some("/c/kleya/workspaces/ab".into());
    }
    host.serve(shown, last);
    let (code, stdout, _) = host.run(&["status", "demo"]).await;
    assert_eq!(code, 0);
    let lines: Vec<&str> = stdout.lines().skip(1).collect();
    let path = "path=/c/kleya/workspaces/ab/main";
    let sizes = format!("host-files ws=main pnpm=0 uv=>9 cargo=0 {path}");
    assert_eq!(lines, [sizes, format!("host-files left {path}")]);
    let (_, stdout, _) = host.run(&["status", "demo", "--json"]).await;
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["data"]["host_files"][0]["bytes"]["uv"], 9);
    assert_eq!(json["data"]["host_files"][1]["left"], true);
    let (code, _, stderr) = host.run(&["unmount", "demo"]).await;
    assert_eq!(code, 0);
    assert!(
        stderr.contains("host files in '/c/kleya/workspaces/ab' could not be deleted"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_files_are_deleted_on_request_by_a_running_daemon() {
    let error = |code, reason: &str| SpaceIpcResponse::Error {
        code,
        reason: reason.into(),
    };
    let older = "invalid SpaceIpcRequest JSON: unknown variant `clean-host-files`";
    for (answer, expected, says) in [
        (SpaceIpcResponse::Ok, 0, ""),
        (
            error(SpaceIpcErrorCode::Io, "host files are left in '/c'"),
            74,
            "left in '/c'",
        ),
        (error(SpaceIpcErrorCode::Invalid, older), 2, "is older"),
    ] {
        let host = Host::new();
        *host.cleaned.lock().unwrap() = Some(answer);
        host.serve(status(false, None), unmounted(false, None));
        let (code, stdout, stderr) = host.run(&CLEAN).await;
        assert_eq!(code, expected, "{stderr}");
        assert!(stderr.contains(says), "{stderr}");
        let done = "deleted the host files of space 'demo'\n";
        assert_eq!(stdout, if code == 0 { done } else { "" });
        assert_eq!(host.asked(), [], "the Space stays mounted");
    }
}

/// A deletion can take minutes, and goes on in the daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_the_wait_for_a_deletion() {
    let host = Host::new();
    *host.cleaned.lock().unwrap() = None;
    host.serve(status(false, None), unmounted(false, None));
    let child = host.space(&CLEAN).spawn().unwrap();
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
    let since = Instant::now();
    while host.asked().is_empty() {
        assert!(since.elapsed() < PATIENCE, "never asked");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    let ended = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap());
    let ended = tokio::time::timeout(PATIENCE, ended).await;
    if ended.is_err() {
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    }
    let out = ended
        .expect("the command goes on after an interrupt")
        .unwrap();
    assert_eq!(out.status.code(), Some(130));
    assert_eq!(out.stdout, b"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_files_of_an_ended_daemon_are_deleted_by_one_that_is_ended_again() {
    let host = Host::new();
    let started = host.tmp.path().join("started");
    // It runs until its socket is there. One that has ended is not waited for.
    let script = format!("echo \"$@\" > '{}'; exec sleep 5", started.display());
    write_exec(&host.bin.join("kleya-spaced"), &script);
    serve_kleyad(&host.run);
    let (code, _, stderr) = host.run(&CLEAN).await;
    assert_eq!(code, 3, "{stderr}");
    assert!(!started.exists(), "this host does not know the Space");

    host.leave_store(false);
    let wait_and_serve = async {
        let since = Instant::now();
        while !started.exists() {
            assert!(since.elapsed() < PATIENCE, "the daemon was not started");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        host.serve(status(true, None), unmounted(true, None));
    };
    let ((code, stdout, stderr), ()) = tokio::join!(host.run(&CLEAN), wait_and_serve);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "deleted the host files of space 'demo'\n");
    // Offline, which keeps the store.
    assert_eq!(host.asked(), [(false, true, false)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_tells_what_exists_here_only() {
    let host = Host::new();
    host.serve(status(false, Some(edited())), unmounted(false, None));
    let (code, stdout, _) = host.run(&["status", "demo"]).await;
    assert_eq!(code, 0);
    let lines: Vec<&str> = stdout.lines().skip(1).collect();
    let workspace = "workspace=main state=pending unflushed_files=2 unflushed_bytes=70 \
                     last_flush=2025-10-09T08:53:20Z";
    assert_eq!(lines, [workspace, "unpublished=repo/"]);
    let (_, stdout, _) = host.run(&["status", "demo", "--json"]).await;
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let durability = &json["data"]["durability"];
    assert_eq!(durability["workspaces"][0]["state"], "pending");
    assert_eq!(durability["unpublished_areas"][0], "repo");
    assert_eq!(json["data"]["store_retained"], false);
    assert_eq!(json["data"]["store_flushed"], serde_json::Value::Null);
    assert_eq!(durability["shared"]["state"], "clean");

    let host = Host::new();
    let shared = SharedPublicationStatus {
        state: SharedPublicationState::Pending,
        last_applied_at: Some(1_760_000_000),
        unpublished: vec!["refs/stash".into(), "refs/tags/v1".into()],
        ..SharedPublicationStatus::default()
    };
    let durability = DurabilityStatus {
        shared,
        ..DurabilityStatus::default()
    };
    host.serve(status(false, Some(durability)), unmounted(false, None));
    let (_, stdout, _) = host.run(&["status", "demo"]).await;
    let expected = "shared state=pending last_published=- last_applied=2025-10-09T08:53:20Z \
                    local_only=refs/stash,refs/tags/v1";
    assert_eq!(stdout.lines().nth(1), Some(expected));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_a_kept_store_without_a_daemon() {
    let host = Host::new();
    let (code, _, _) = host.run(&["status", "demo"]).await;
    assert_ne!(code, 0, "there is neither a daemon nor a store");

    for (flushed, says) in [(false, "possible"), (true, "none")] {
        host.leave_store(flushed);
        let (code, stdout, stderr) = host.run(&["status", "demo"]).await;
        assert_eq!(code, 0, "{stderr}");
        let end = format!(
            "mounted=false mountpoint=- peers=0 leased=0 store=retained unflushed_edits={says} \
             store_dir={}\n",
            host.state().join("demo").display()
        );
        assert!(stdout.ends_with(&end), "{stdout}");
        let (_, stdout, _) = host.run(&["status", "demo", "--json"]).await;
        let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(json["data"]["store_retained"], true);
        assert_eq!(json["data"]["store_flushed"], flushed);
        assert_eq!(json["data"]["daemon_running"], false);
    }

    let record = host.state().join("demo/store/store.json");
    fs::write(&record, "{").unwrap();
    let (code, _, stderr) = host.run(&["status", "demo"]).await;
    assert_ne!(code, 0);
    let store = record.parent().unwrap().display().to_string();
    assert!(
        stderr.contains(&store) && stderr.contains("damaged"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_warns_of_commits_that_stay_here() {
    for (areas, warns) in [(vec![UnpublishedArea::Repo], true), (Vec::new(), false)] {
        let host = Host::new();
        let durability = DurabilityStatus {
            workspaces: Vec::new(),
            unpublished_areas: areas,
            ..DurabilityStatus::default()
        };
        let mut named = durability.clone();
        named.shared.unpublished = vec!["refs/stash".into()];
        host.serve(status(false, Some(durability)), unmounted(false, None));
        let (code, _, stderr) = host.run(&["ws", "release", "demo", "main"]).await;
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(
            stderr.contains("will not have the commits"),
            warns,
            "{stderr}"
        );
        let host = Host::new();
        host.serve(status(false, Some(named)), unmounted(false, None));
        let (_, _, stderr) = host.run(&["ws", "release", "demo", "main"]).await;
        assert_eq!(stderr.contains("will not have them: refs/stash"), warns);
    }
}

/// The passes of a local copy and the last flush can take minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_only_the_wait_for_an_unmount_an_attach_and_a_release() {
    let unmounted = "space 'demo' is still being unmounted";
    for (args, says) in [
        (&["unmount", "demo"][..], unmounted),
        (&["unmount", "demo", "--discard", "--yes"], unmounted),
        (&["daemon", "stop", "demo"], unmounted),
        (
            &["ws", "attach", "demo", "main"],
            "workspace 'main' of space 'demo' is still being attached",
        ),
        (
            &["ws", "release", "demo", "main"],
            "workspace 'main' of space 'demo' is still being released",
        ),
    ] {
        let host = Host::new();
        let spaces = CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&host.run, &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let command = OnTerminal::start(host.space(args), "");
        let asked = async {
            loop {
                let mut stream = listener.accept().await;
                let request = read_frame::<_, SpaceIpcRequest>(&mut stream).await;
                if !matches!(request, Ok(SpaceIpcRequest::Status { .. })) {
                    break stream;
                }
                write_frame(&mut stream, &status(false, None))
                    .await
                    .unwrap();
            }
        };
        let unanswered = tokio::time::timeout(PATIENCE, asked).await.unwrap();
        command.interrupt();
        let (code, stdout, screen) = command.end().await;
        assert_eq!((code, stdout.as_str()), (130, ""), "{args:?}: {screen}");
        assert!(screen.contains(says), "{screen}");
        drop(unanswered);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_only_the_wait_for_a_flush() {
    let host = Host::new();
    host.serve(status(false, None), unmounted(false, None));
    let (code, stdout, stderr) = host.run(&["ws", "flush", "demo", FLUSHED]).await;
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, "flushed workspace 'main' in space 'demo'\n");

    let command = OnTerminal::start(host.space(&["ws", "flush", "demo", "slow"]), "");
    let started = Instant::now();
    while host.asked().is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    command.interrupt();
    let (code, stdout, screen) = command.end().await;
    assert_eq!((code, stdout.as_str()), (130, ""));
    assert!(screen.contains("still being flushed"), "{screen}");

    let (code, _, stderr) = host.run(&["ws", "flush", "demo", "not/a/name"]).await;
    assert_ne!(code, 0, "{stderr}");
    assert_eq!(host.asked().len(), 1);
}

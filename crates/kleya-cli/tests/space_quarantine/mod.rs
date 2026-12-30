//! `kleya space quarantine` with a scripted `kleya-spaced`.

use super::{
    kleya_bin,
    on_terminal::{OnTerminal, PATIENCE},
    setup_env_dir,
};
use kleya_core::CapabilityName;
use kleya_ipc::{capability_socket_path, read_frame, write_frame, PrivateUnixListener};
use space_core::model::{
    Blake3Digest, IrohEndpointId, QuarantineContent, QuarantineId, QuarantineInfo,
    RefusedQuarantine, RestoreOutcome, RestoreReport, RestoreState, RestoredFile, ShownCommits,
    SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, StoredQuarantine, WorkspaceName,
};
use std::{
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const OWN: &str = "main@epoch-3";
const FOREIGN: &str = "main@epoch-5";

fn one(name: &str, host: u8, is_own: bool) -> QuarantineInfo {
    QuarantineInfo {
        id: QuarantineId {
            name: name.parse().unwrap(),
            host: IrohEndpointId::from_bytes([host; 32]),
        },
        is_own,
        is_local: is_own,
        stored: Some(StoredQuarantine {
            snapshot: Blake3Digest::hash(&[host]),
            winning_epoch: 9,
            created_at: 1_760_000_000,
        }),
        files: Some(7),
        bytes: Some(900),
        edited: Some(2),
        has_contribution: false,
        content: QuarantineContent::Complete,
        problem: None,
    }
}

fn all() -> Vec<QuarantineInfo> {
    let mut foreign = one(FOREIGN, 2, false);
    foreign.edited = None;
    foreign.content = QuarantineContent::Incomplete;
    foreign.problem = Some("its base\u{1b}[2J is gone".into());
    vec![one(OWN, 1, true), foreign]
}

/// One page for each quarantine, and what is refused with the last one.
fn page(name: Option<&str>, after: Option<&QuarantineId>) -> SpaceIpcResponse {
    let mut left = all();
    left.retain(|one| name.is_none_or(|name| one.id.name.to_string() == name));
    left.retain(|one| after.is_none_or(|after| one.id > *after));
    let more = left.len() > 1;
    left.truncate(1);
    let refused = RefusedQuarantine {
        key: "quarantine/00.sealed".into(),
        reason: "it is damaged".into(),
    };
    SpaceIpcResponse::Quarantines {
        quarantines: left,
        more,
        refused: if more { Vec::new() } else { vec![refused] },
        refused_count: if more { 0 } else { 3 },
    }
}

fn report() -> RestoreReport {
    let mut report = RestoreReport::default();
    let beside = RestoreOutcome::Beside {
        copy: "a\u{1b}b.conflict-01010101".into(),
    };
    for (path, result) in [
        ("a\u{1b}b", beside),
        ("gone", RestoreOutcome::Kept),
        ("new", RestoreOutcome::Written),
    ] {
        let path = path.to_owned();
        report.add(RestoredFile { result, path });
    }
    report.knows_base = true;
    report.snapshot = Some(Blake3Digest::hash(b"after"));
    report.commits = Some(ShownCommits {
        refs: format!("refs/space/{OWN}/"),
        problem: None,
    });
    report
}

struct Host {
    tmp: tempfile::TempDir,
    run: PathBuf,
    config: PathBuf,
    /// Requests that change something.
    asked: Arc<Mutex<Vec<SpaceIpcRequest>>>,
}

impl Host {
    /// Answer as the daemon of `demo`. A request that changes something gets `last`, or nothing.
    fn serve(last: Option<SpaceIpcResponse>) -> Self {
        Self::serve_slowly(last, Vec::new())
    }

    /// The same, but a restore gets its answer only after `progress` has been asked for and told.
    fn serve_slowly(last: Option<SpaceIpcResponse>, progress: Vec<SpaceIpcResponse>) -> Self {
        let (tmp, _bin, run, config) = setup_env_dir();
        let spaces = CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&run, &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let asked: Arc<Mutex<Vec<SpaceIpcRequest>>> = Arc::default();
        let host = Self {
            tmp,
            run,
            config,
            asked: Arc::clone(&asked),
        };
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            let mut progress = progress.into_iter();
            loop {
                let mut stream = listener.accept().await;
                let Ok(request) = read_frame::<_, SpaceIpcRequest>(&mut stream).await else {
                    continue;
                };
                if let SpaceIpcRequest::ListQuarantines { name, after, .. } = &request {
                    let name = name.as_ref().map(ToString::to_string);
                    let page = page(name.as_deref(), after.as_ref());
                    write_frame(&mut stream, &page).await.unwrap();
                    continue;
                }
                let is_progress = matches!(request, SpaceIpcRequest::RestoreProgress { .. });
                asked.lock().unwrap().push(request);
                if is_progress {
                    let Some(answer) = progress.next() else {
                        continue;
                    };
                    write_frame(&mut stream, &answer).await.unwrap();
                }
                match &last {
                    Some(last) if is_progress && progress.len() == 0 => {
                        // Not before the one that asks could ask again.
                        tokio::time::sleep(Duration::from_millis(1_500)).await;
                        for mut stream in unanswered.drain(..) {
                            write_frame(&mut stream, last).await.unwrap();
                        }
                    }
                    _ if is_progress => {}
                    Some(_) if progress.len() > 0 => unanswered.push(stream),
                    Some(last) => write_frame(&mut stream, last).await.unwrap(),
                    None => unanswered.push(stream),
                }
            }
        });
        host
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", &self.run)
            .arg("--config")
            .arg(&self.config)
            .args(["space", "quarantine"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Run a command without a terminal. Returns its exit code, stdout and stderr.
    async fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut command = self.command(args);
        let ended = tokio::task::spawn_blocking(move || command.output().unwrap());
        let Output {
            status,
            stdout,
            stderr,
        } = ended.await.unwrap();
        let text = |bytes| crate::own_config::without_config(&String::from_utf8(bytes).unwrap());
        (status.code().unwrap(), text(stdout), text(stderr))
    }

    fn asked(&self) -> Vec<SpaceIpcRequest> {
        self.asked.lock().unwrap().clone()
    }
}

fn restored(report: RestoreReport) -> SpaceIpcResponse {
    let report = Box::new(report);
    SpaceIpcResponse::QuarantineRestored { report }
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_has_every_page_and_names_what_is_wrong_on_stderr() {
    let host = Host::serve(None);
    let (code, stdout, stderr) = host.run(&["list", "demo"]).await;
    assert_eq!(code, 0, "{stderr}");
    let rows = "main@epoch-3\tthis-host\t2025-10-09T08:53:20Z\tfiles=7\tedited=2\tbytes=900\t\
                here+bucket\tcomplete\n\
                main@epoch-5\t02020202\t2025-10-09T08:53:20Z\tfiles=7\tedited=-\tbytes=900\t\
                bucket\tincomplete\n";
    assert_eq!(stdout, rows);
    for part in [
        "is gone",
        "quarantine/00.sealed cannot be accepted",
        "2 more records",
    ] {
        assert!(stderr.contains(part), "{stderr}");
    }
    assert!(!stderr.contains('\u{1b}'), "{stderr}");

    let (code, stdout, _) = host.run(&["list", "demo", "--json"]).await;
    let items = &json(&stdout)["items"];
    assert_eq!((code, items.as_array().unwrap().len()), (0, 2));
    assert_eq!(items[0]["quarantine"], OWN);
    assert_eq!(items[0]["stored"]["winning_epoch"], 9);
    assert_eq!(items[1]["host"], "02".repeat(32));
    assert_eq!(items[1]["edited"], serde_json::Value::Null);
    assert_eq!(items[1]["content"], "incomplete");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_names_each_file_and_asks_for_what_was_listed() {
    let host = Host::serve(Some(restored(report())));
    let (code, stdout, stderr) = host.run(&["restore", "demo", OWN]).await;
    assert_eq!(code, 0, "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert!(lines[0].starts_with("beside\ta") && lines[0].ends_with("b.conflict-01010101"));
    assert_eq!(lines[1..3], ["kept\tgone", "written\tnew"]);
    assert!(lines[3].starts_with("restored quarantine main@epoch-3 of host 01010101"));
    assert!(lines[3].contains("workspace 'main': 1 written, 1 beside"));
    assert!(!stdout.contains('\u{1b}'), "{stdout}");
    assert!(stderr.contains("refs/space/main@epoch-3/"));

    let args = [
        "restore",
        "demo",
        FOREIGN,
        "--ws",
        "other",
        "--dry-run",
        "--json",
    ];
    let (code, stdout, stderr) = host.run(&args).await;
    assert_eq!(code, 0, "{stderr}");
    let data = &json(&stdout)["data"];
    assert_eq!((&data["written"], &data["beside"]), (&1.into(), &1.into()));
    assert_eq!(data["files"][0]["outcome"], "beside");
    assert_eq!(data["files"][0]["copy"], "a\u{1b}b.conflict-01010101");
    assert_eq!(
        (&data["workspace"], &data["dry_run"]),
        (&"other".into(), &true.into())
    );
    let expected = [(OWN, 1, "main", false), (FOREIGN, 2, "other", true)];
    let expected = expected.map(|(name, id, workspace, dry_run)| {
        let one = one(name, id, false);
        SpaceIpcRequest::RestoreQuarantine {
            ipc_version: 1,
            id: one.id,
            snapshot: one.stored.unwrap().snapshot,
            workspace: WorkspaceName::new(workspace).unwrap(),
            dry_run,
        }
    });
    let mut asked = host.asked();
    // What else may lack something is asked after each of them.
    let is_status = |request: &SpaceIpcRequest| matches!(request, SpaceIpcRequest::Status { .. });
    assert_eq!(asked.iter().filter(|it| is_status(it)).count(), 2);
    asked.retain(|request| !is_status(request));
    assert_eq!(asked, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_that_takes_long_says_how_far_it_is() {
    let at = |state, done: u64| SpaceIpcResponse::RestoreProgress {
        state,
        done_bytes: done << 20,
        total_bytes: 300 << 20,
    };
    let refuse = |code, reason: &str| SpaceIpcResponse::Error {
        code,
        reason: reason.into(),
    };
    // It is not known yet at first, which is no failure.
    let known = vec![
        refuse(SpaceIpcErrorCode::NotFound, "restore"),
        at(RestoreState::Copying, 0),
        at(RestoreState::Storing, 300),
    ];
    let host = Host::serve_slowly(Some(restored(report())), known);
    let (code, stdout, stderr) = host.run(&["restore", "demo", OWN, "--json"]).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json(&stdout)["data"]["written"], 1);
    let (copying, rest) = stderr.split_once('\n').unwrap();
    let id = one(OWN, 1, true).id;
    let expected = format!("copying 300 MiB of quarantine {id} to workspace 'main'");
    assert_eq!(copying, expected);
    assert!(
        rest.starts_with("storing the workspace in the bucket\n"),
        "{rest}"
    );

    // A daemon of an earlier version is asked once, and its restore goes on.
    let older = "invalid SpaceIpcRequest JSON: unknown variant `restore-progress`";
    let older = vec![refuse(SpaceIpcErrorCode::Invalid, older)];
    let host = Host::serve_slowly(Some(restored(report())), older);
    let (code, stdout, stderr) = host.run(&["restore", "demo", OWN]).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("written\tnew"), "{stdout}");
    assert!(!stderr.contains("variant"), "{stderr}");
    // The restore, one question how far it is, and the status after it.
    assert_eq!(host.asked().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_that_is_not_safe_yet_is_a_failure() {
    let mut unstored = report();
    unstored.not_stored = Some("the store does not answer".into());
    let mut incomplete = report();
    incomplete.add(RestoredFile {
        path: "lost".into(),
        result: RestoreOutcome::Missing,
    });
    let mut hidden = report();
    hidden.commits.as_mut().unwrap().problem = Some("the Space is not mounted".into());
    for (report, part) in [
        (unstored, "kleya space ws flush demo main"),
        (incomplete, "the content of 1 files"),
        (hidden, "are shown: the Space is not mounted; keep it"),
    ] {
        let host = Host::serve(Some(restored(report)));
        let (code, stdout, stderr) = host.run(&["restore", "demo", OWN]).await;
        assert_eq!(code, 74, "{stderr}");
        assert!(stderr.contains(part), "{stderr}");
        assert!(stdout.contains("written\tnew"), "{stdout}");
    }
    let refused = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::NotFound,
        reason: "active lease 'main'".into(),
    };
    let host = Host::serve(Some(refused));
    let (code, stdout, _) = host.run(&["restore", "demo", OWN]).await;
    assert_eq!((code, stdout.as_str()), (3, ""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_needs_a_yes_and_an_exact_target() {
    let host = Host::serve(Some(SpaceIpcResponse::Ok));
    let (code, stdout, _) = host.run(&["delete", "demo", OWN]).await;
    assert_ne!(code, 0);
    assert_eq!(stdout, "");
    for (args, part) in [
        (&["delete", "demo", FOREIGN, "--yes"][..], "--host"),
        (
            &["delete", "demo", OWN, "--yes", "--host", "0101"],
            "8 or more",
        ),
        (
            &["delete", "demo", OWN, "--yes", "--host", "02020202"],
            "--host",
        ),
        (&["delete", "demo", "main@epoch-4", "--yes"], "main@epoch-4"),
        (&["delete", "demo", "main", "--yes"], "main"),
    ] {
        let (code, _, stderr) = host.run(args).await;
        assert_ne!(code, 0);
        assert!(stderr.contains(part), "{stderr}");
    }
    assert_eq!(host.asked(), []);

    // A script says by itself that commits may go. The question names them.
    let flag = "--discard-commits";
    let args = ["delete", "demo", FOREIGN, "--yes", "--host", "02020202"];
    for args in [&args[..], &[&args[..], &[flag]].concat()] {
        let (code, stdout, stderr) = host.run(args).await;
        let done = "deleted quarantine main@epoch-5 of host 02020202\n";
        assert_eq!((code, stdout.as_str()), (0, done), "{stderr}");
    }
    let requests = [false, true].map(|discard| deletion(FOREIGN, 2, discard));
    assert_eq!(host.asked(), requests);
}

fn deletion(name: &str, host: u8, discard_commits: bool) -> SpaceIpcRequest {
    let one = one(name, host, false);
    SpaceIpcRequest::DeleteQuarantine {
        ipc_version: 1,
        id: one.id,
        snapshot: Some(one.stored.unwrap().snapshot),
        discard_commits,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_to_the_question_is_no_unless_it_is_yes() {
    let host = Host::serve(Some(SpaceIpcResponse::Ok));
    for (entered, deletes) in [("\n", false), ("n\n", false), ("y\n", true)] {
        let mut on = OnTerminal::start(host.command(&["delete", "demo", OWN]), "");
        on.wait_for("[y/N]").await;
        let screen = on.screen();
        for part in [
            "'main@epoch-3'",
            "this host (01010101)",
            "'main' in epoch 3",
            "lost",
        ] {
            assert!(screen.contains(part), "{screen}");
        }
        assert_eq!(host.asked(), []);
        on.enter(entered);
        let (code, _, screen) = on.end().await;
        assert_eq!(code == 0, deletes, "{screen}");
        let requests = Vec::from_iter(deletes.then(|| deletion(OWN, 1, true)));
        assert_eq!(host.asked(), requests);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_the_wait_and_says_that_the_daemon_goes_on() {
    for (args, part) in [
        (&["restore", "demo", OWN][..], "finish the restore"),
        (&["delete", "demo", OWN, "--yes"], "finish the deletion"),
    ] {
        let host = Host::serve(None);
        let on = OnTerminal::start(host.command(args), "");
        let started = Instant::now();
        while host.asked().is_empty() {
            assert!(started.elapsed() < PATIENCE, "{}", on.screen());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        on.interrupt();
        let (code, stdout, screen) = on.end().await;
        assert_eq!((code, stdout.as_str()), (130, ""));
        assert!(screen.contains(part), "{screen}");
    }
}

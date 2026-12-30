//! Tasks of the binary `kleya-noded` on a host without systemd.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod support;

use kleya_core::limits::{TASKS_RUNNING_MAX, TASK_LOG_BYTES_MAX, TASK_LOG_SEGMENT_BYTES};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use node_core::{NodeFrame, NodeRequest, TaskId, TaskState, TaskStatus, TaskUntil, NO_SUCH_TASK};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
};
use support::{ask_tasks_in, noded, op_id_of, task_request, wait_for, Host};

struct Noded {
    host: Host,
    daemon: tokio::process::Child,
}

fn spawn(host: &Host, more: &[&str]) -> tokio::process::Child {
    tokio::process::Command::new(noded())
        .args(host.serve_arguments())
        .args(more)
        .stdin(Stdio::null())
        // The supervisors have the same one, and nothing waits for them.
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

impl Noded {
    async fn start() -> Self {
        Self::start_with(&[]).await
    }

    async fn start_with(more: &[&str]) -> Self {
        let host = Host::start().await;
        let daemon = spawn(&host, more);
        host.wait_until_registered(true).await;
        Self { host, daemon }
    }

    /// End the daemon without a chance to clean up.
    async fn kill(&mut self) {
        self.daemon.start_kill().unwrap();
        self.daemon.wait().await.unwrap();
        self.host.wait_until_registered(false).await;
    }

    async fn start_again(&mut self) {
        self.daemon = spawn(&self.host, &[]);
        self.host.wait_until_registered(true).await;
    }

    fn dir(&self, id: &TaskId) -> PathBuf {
        self.host.path("state/tasks").join(id.as_str())
    }

    fn supervisor(&self, id: &TaskId) -> Pid {
        let record = fs::read(self.dir(id).join("record.json")).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
        let process = record["supervisor"].as_i64().unwrap();
        Pid::from_raw(i32::try_from(process).unwrap())
    }

    /// Start a program that writes its process ID to stdout and then waits.
    async fn waiting(&self) -> (TaskId, Pid) {
        let id = self
            .host
            .task(&["sh", "-c", "echo $$; exec sleep 300"], b"")
            .await;
        let file = self.dir(&id).join("stdout.0");
        let shown = || fs::read_to_string(&file).unwrap_or_default();
        wait_for("the process ID", || shown().ends_with('\n')).await;
        let process = shown().trim().parse().unwrap();
        (id, Pid::from_raw(process))
    }
}

impl Drop for Noded {
    fn drop(&mut self) {
        // The tasks outlive the daemon, and a test that fails must not leave them.
        let tasks = fs::read_dir(self.host.path("state/tasks"));
        for entry in tasks.into_iter().flatten().flatten() {
            let record = fs::read(entry.path().join("record.json")).unwrap_or_default();
            let record: serde_json::Value = serde_json::from_slice(&record).unwrap_or_default();
            let ended = entry.path().join("result.json").exists();
            let process = record["supervisor"].as_i64().filter(|_| !ended);
            if let Some(process) = process.and_then(|it| i32::try_from(it).ok()) {
                let _ = kill(Pid::from_raw(process), Signal::SIGTERM);
            }
        }
    }
}

fn is_alive(process: Pid) -> bool {
    kill(process, None).is_ok()
}

fn ended(task: &TaskStatus) -> Option<i32> {
    (task.state == TaskState::Ended)
        .then_some(task.status)
        .flatten()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_outlives_its_controller_and_both_daemons() {
    let mut noded = Noded::start().await;
    let gate = noded.host.path("gate");
    let script = format!(
        "read line; echo \"begin $line\"; while [ ! -e {} ]; do sleep 0.05; done; echo end; exit 7",
        gate.display()
    );
    let id = noded.host.task(&["sh", "-c", &script], b"prompt\n").await;
    noded.host.restart_bus().await;
    assert_eq!(noded.host.task_status(&id).await.state, TaskState::Running);
    noded.kill().await;
    fs::write(&gate, "").unwrap();
    noded.start_again().await;
    let log = noded.host.task_log(&id, TaskUntil::Follow).await;
    assert_eq!(
        String::from_utf8(log.stdout).unwrap(),
        "begin prompt\nend\n"
    );
    assert_eq!(ended(&log.tasks[1]), Some(7));
    let status = noded.host.task_status(&id).await;
    assert_eq!(ended(&status), Some(7));
    assert!(status.note.unwrap().input && status.output_seconds_ago.is_some());
    let socket = noded.host.path("run/tasks").join(id.as_str());
    wait_for("the supervisor", || !socket.exists()).await;
}

/// The end of a terminal or of a login session ends everything in it.
#[tokio::test(flavor = "multi_thread")]
async fn the_supervisor_of_a_task_leaves_the_group_of_the_daemon() {
    let noded = Noded::start().await;
    let own = rustix::process::getpgrp().as_raw_nonzero().to_string();
    assert_eq!(
        noded.host.sh("ps -o pgid= -p $PPID").await.stdout.trim(),
        own
    );
    let script = "echo $PPID; ps -o pgid= -p $PPID";
    let id = noded.host.task(&["sh", "-c", script], b"").await;
    let log = noded.host.task_log(&id, TaskUntil::Follow).await;
    let shown = String::from_utf8(log.stdout).unwrap();
    let shown: Vec<_> = shown.split_whitespace().collect();
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert_eq!(shown[0], shown[1], "it leads its group");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_has_the_status_of_its_program() {
    let noded = Noded::start().await;
    for (script, status) in [
        ("exit 0", 0),
        ("exit 1", 1),
        ("kill -KILL $$", 137),
        ("kill -TERM $$", 143),
        ("exit 127", 127),
    ] {
        let id = noded.host.task(&["sh", "-c", script], b"").await;
        let log = noded.host.task_log(&id, TaskUntil::Follow).await;
        assert_eq!(ended(&log.tasks[1]), Some(status), "{script}");
    }
    // The program has the environment, the directory and the session of a foreground one.
    let id = noded
        .host
        .task(&["sh", "-c", "echo err >&2; pwd; env"], b"")
        .await;
    let log = noded.host.task_log(&id, TaskUntil::Follow).await;
    let shown = String::from_utf8(log.stdout).unwrap();
    let foreground = noded.host.sh("pwd; env").await.stdout;
    let sorted = |text: &str| {
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    assert_eq!(sorted(&shown), sorted(&foreground));
    assert_eq!(log.stderr, b"err\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_is_not_found_leaves_no_task() {
    let noded = Noded::start().await;
    let (id, last) = noded.host.try_task(&["kleya-no-such-program"], b"").await;
    let NodeFrame::Failed { reason } = last else {
        panic!("expected a failure, got {last:?}");
    };
    let expected = "program 'kleya-no-such-program' not found in /";
    assert!(reason.starts_with(expected), "{reason}");
    assert_eq!(noded.host.tasks().await, []);
    assert!(!noded.dir(&id).exists());
    let sockets = noded.host.path("run/tasks");
    wait_for("the supervisor", || !sockets.join(id.as_str()).exists()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_starts_with_one_id_start_one_program() {
    let noded = Noded::start().await;
    let marks = noded.host.path("marks");
    let script = format!("echo x >>{}; sleep 300", marks.display());
    let argv = ["sh", "-c", &script];
    let id = noded.host.next_task();
    let ask = |tail: &str| {
        // The ID of the task is only the beginning of that of the start.
        let op_id = format!("{id}{tail:0>56}");
        noded.host.ask_tasks(op_id, task_request(&argv, b""), b"")
    };
    let (one, other) = tokio::join!(ask("1"), ask("2"));
    let refused = |last: &NodeFrame| matches!(last, NodeFrame::Invalid { .. });
    let finished = NodeFrame::finished(0);
    let lasts = [one.last, other.last];
    assert!(
        lasts.contains(&finished) && lasts.iter().any(refused),
        "{lasts:?}"
    );
    wait_for("the program", || marks.exists()).await;
    assert_eq!(fs::read_to_string(&marks).unwrap(), "x\n");
    assert_eq!(noded.host.tasks().await.len(), 1);
    noded.host.stop_task(&id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_supervisor_ends_first_is_lost() {
    let noded = Noded::start().await;
    let (id, program) = noded.waiting().await;
    kill(noded.supervisor(&id), Signal::SIGTERM).unwrap();
    wait_for("the program", || !is_alive(program)).await;
    let result = noded.dir(&id).join("result.json");
    wait_for("the result", || result.exists()).await;
    let lost = noded.host.task_status(&id).await;
    assert_eq!(lost.state, TaskState::Lost);
    assert!(lost.reason.unwrap().contains("told to end"));

    let (id, program) = noded.waiting().await;
    kill(noded.supervisor(&id), Signal::SIGKILL).unwrap();
    let record = noded.dir(&id).join("record.json");
    let is_free = || fs::File::open(&record).unwrap().try_lock().is_ok();
    wait_for("the supervisor", is_free).await;
    let lost = noded.host.task_status(&id).await;
    assert_eq!((lost.state, lost.reason), (TaskState::Lost, None));
    // What it wrote until then is there.
    let log = noded.host.task_log(&id, TaskUntil::Follow).await;
    assert_eq!(log.stdout, format!("{program}\n").as_bytes());
    // Nothing else ends it here. In a control group, it would have ended.
    let _ = kill(program, Signal::SIGKILL);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_the_whole_process_group_and_can_be_repeated() {
    let noded = Noded::start().await;
    // Both ignore the first signal, and the child keeps the output open.
    let script = "trap '' TERM; sleep 300 & echo $!; echo $$; wait; sleep 300";
    let id = noded.host.task(&["sh", "-c", script], b"").await;
    let file = noded.dir(&id).join("stdout.0");
    let shown = || fs::read_to_string(&file).unwrap_or_default();
    wait_for("both IDs", || shown().lines().count() == 2).await;
    let processes: Vec<_> = shown()
        .lines()
        .map(|line| Pid::from_raw(line.parse().unwrap()))
        .collect();
    let begun = std::time::Instant::now();
    tokio::join!(noded.host.stop_task(&id), noded.host.stop_task(&id));
    let taken = begun.elapsed().as_secs();
    assert!((10..20).contains(&taken), "{taken} s");
    wait_for("the end", || !processes.iter().any(|it| is_alive(*it))).await;
    assert_eq!(ended(&noded.host.task_status(&id).await), Some(137));
    noded.host.stop_task(&id).await;

    // One that ends when it is told to has the status of the signal, or its own.
    let (id, _) = noded.waiting().await;
    noded.host.stop_task(&id).await;
    assert_eq!(ended(&noded.host.task_status(&id).await), Some(143));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_task_that_is_over_can_be_removed() {
    let noded = Noded::start().await;
    let (id, _) = noded.waiting().await;
    let remove = || NodeRequest::TaskRemove { task: id.clone() };
    let refused = noded.host.about_task(remove()).await.last;
    let reason = "the task runs; kleya task stop ends it".to_owned();
    assert_eq!(refused, NodeFrame::Invalid { reason });
    noded.host.stop_task(&id).await;
    let removed = noded.host.about_task(remove()).await.last;
    assert_eq!(removed, NodeFrame::finished(0));
    assert!(!noded.dir(&id).exists());
    let until = TaskUntil::Now;
    for request in [
        remove(),
        NodeRequest::TaskStop { task: id.clone() },
        NodeRequest::TaskLog {
            task: id.clone(),
            until,
        },
    ] {
        let last = noded.host.about_task(request).await.last;
        let reason = NO_SUCH_TASK.to_owned();
        assert_eq!(last, NodeFrame::Invalid { reason });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_number_of_running_tasks_is_limited() {
    let noded = Noded::start().await;
    let mut ids = Vec::new();
    for _ in 0..TASKS_RUNNING_MAX {
        ids.push(noded.host.task(&["sleep", "300"], b"").await);
    }
    let (_, last) = noded.host.try_task(&["sleep", "300"], b"").await;
    let NodeFrame::Invalid { reason } = last else {
        panic!("expected a refusal, got {last:?}");
    };
    assert!(reason.contains("32 tasks run"), "{reason}");
    assert_eq!(noded.host.tasks().await.len(), TASKS_RUNNING_MAX);
    noded.host.stop_task(&ids[0]).await;
    noded.host.task(&["true"], b"").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_has_the_beginning_and_the_end_of_much_output() {
    let noded = Noded::start().await;
    let count = 3_000_000;
    let script = format!("seq 1 {count}; echo done >&2");
    let id = noded.host.task(&["sh", "-c", &script], b"").await;
    let followed = noded.host.task_log(&id, TaskUntil::Follow).await;
    let written: usize = (1..=count).map(|n: i32| n.to_string().len() + 1).sum();
    let output = followed.tasks[1].stdout.unwrap();
    assert_eq!(output.bytes, written as u64);
    assert!(output.dropped.is_multiple_of(TASK_LOG_SEGMENT_BYTES) && output.dropped > 0);
    assert_eq!(followed.stderr, b"done\n");
    // Whoever follows gets what there is, and sees from the number of bytes what is missing.
    assert!(followed.stdout.len() as u64 >= output.bytes - output.dropped);

    let kept = noded.host.task_log(&id, TaskUntil::Now).await.stdout;
    assert_eq!(kept.len() as u64, output.bytes - output.dropped);
    assert!(kept.len() as u64 <= TASK_LOG_BYTES_MAX);
    assert!(kept.starts_with(b"1\n2\n") && kept.ends_with(b"2999999\n3000000\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_log_of_a_running_task_ends_and_leaves_it_running() {
    let noded = Noded::start().await;
    let (id, program) = noded.waiting().await;
    let log = noded.host.task_log(&id, TaskUntil::Now).await;
    assert_eq!(log.stdout, format!("{program}\n").as_bytes());
    assert!(log
        .tasks
        .iter()
        .all(|task| task.state == TaskState::Running));
    assert!(is_alive(program));
    noded.host.stop_task(&id).await;
}

/// Every file below `dir`, with its content.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found.extend(files(&entry.path()));
        } else if kind.is_file() {
            found.push((entry.path(), fs::read(entry.path()).unwrap()));
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn input_and_environment_are_in_no_file_or_argument() {
    let noded = Noded::start().await;
    let host = &noded.host;
    host.configure(r#"{"version":1,"env":{"PLACE":"marker-in-env"}}"#)
        .await;
    let script = "read line; echo \"${#line} ${#PLACE}\"; exec sleep 300";
    let id = host.task(&["sh", "-c", script], b"marker-in-input\n").await;
    let shown = noded.dir(&id).join("stdout.0");
    wait_for("the output", || {
        fs::read(&shown).is_ok_and(|text| text == b"15 13\n")
    })
    .await;
    let holds = |bytes: &[u8], marker: &str| {
        bytes
            .windows(marker.len())
            .any(|part| part == marker.as_bytes())
    };
    let kept = files(&noded.dir(&id));
    assert!(kept.len() >= 4, "{kept:?}");
    for (path, bytes) in &kept {
        assert!(!holds(bytes, "marker-in"), "{}", path.display());
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    }
    let mode = fs::metadata(noded.dir(&id)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    if cfg!(target_os = "linux") {
        let supervisor = PathBuf::from(format!("/proc/{}", noded.supervisor(&id)));
        let line = fs::read(supervisor.join("cmdline")).unwrap();
        assert!(holds(&line, id.as_str()) && !holds(&line, "marker-in"));
        // Nor can another program of the same user read its memory or its environment.
        assert!(fs::read(supervisor.join("environ")).is_err());
    }
    host.stop_task(&id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_not_ready_only_starts_no_task() {
    let mut noded = Noded::start().await;
    let (id, _) = noded.waiting().await;
    noded.kill().await;
    let config = noded.host.path("noded.json");
    let state = noded.host.path("state");
    let probe = r#"{"kind":"command","argv":["/usr/bin/false"]}"#;
    let text = format!(
        r#"{{"readiness":{probe},"state_dir":"{}"}}"#,
        state.display()
    );
    fs::write(&config, text).unwrap();
    noded.daemon = spawn(&noded.host, &["--config", config.to_str().unwrap()]);
    noded.host.wait_until_registered(true).await;

    assert_eq!(noded.host.task_status(&id).await.state, TaskState::Running);
    noded.host.task_log(&id, TaskUntil::Now).await;
    noded.host.stop_task(&id).await;
    let task = id.clone();
    let removed = noded.host.about_task(NodeRequest::TaskRemove { task });
    assert_eq!(removed.await.last, NodeFrame::finished(0));

    let (_connection, mut tx, mut rx) = noded.host.task_session().await;
    let start = NodeFrame::Start {
        id: op_id_of(&noded.host.next_task()),
        request: task_request(&["true"], b""),
        ignore_readiness: true,
    };
    kleya_ipc::write_frame(&mut tx, &start).await.unwrap();
    let answer: kleya_core::Result<NodeFrame> = kleya_ipc::read_frame(&mut rx).await;
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!(noded.host.tasks().await, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_ends_all_tasks_and_keeps_their_output() {
    let noded = Noded::start().await;
    let host = &noded.host;
    let mut running = Vec::new();
    for _ in 0..3 {
        running.push(noded.waiting().await);
    }
    let session = host.task_session().await;
    host.revoke();
    for (id, program) in &running {
        wait_for("the program", || !is_alive(*program)).await;
        let result = noded.dir(id).join("result.json");
        wait_for("the result", || result.exists()).await;
        assert_eq!(ended(&host.task_status(id).await), Some(143));
        assert!(noded.dir(id).join("stdout.0").exists());
    }
    // A session from before can start nothing more. One of a new pairing can.
    let id = host.next_task();
    let request = task_request(&["sleep", "300"], b"");
    let refused = ask_tasks_in(session, op_id_of(&id), request, b"")
        .await
        .last;
    let reason = "the controller of this Node has revoked it".to_owned();
    assert_eq!(refused, NodeFrame::Failed { reason });
    assert!(!noded.dir(&id).exists());
    let id = host.task(&["sleep", "300"], b"").await;
    host.stop_task(&id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_during_a_start_leaves_nothing_running() {
    let noded = Noded::start().await;
    let host = &noded.host;
    for pause in [0, 5, 20, 40, 80] {
        let id = host.next_task();
        let request = task_request(&["sleep", "300"], b"");
        let session = host.task_session().await;
        let revoke = async {
            tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
            host.revoke();
        };
        let ask = ask_tasks_in(session, op_id_of(&id), request, b"");
        let _ = tokio::join!(ask, revoke);
        let dir = noded.dir(&id);
        wait_for("the end", || {
            !dir.exists() || dir.join("result.json").exists()
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_of_another_revision_is_named_and_can_be_ended_by_hand() {
    let noded = Noded::start().await;
    let (id, program) = noded.waiting().await;
    let record = noded.dir(&id).join("record.json");
    let supervisor = noded.supervisor(&id);
    let other = format!(r#"{{"format":2,"supervisor":{supervisor},"later":true}}"#);
    fs::write(&record, other).unwrap();
    assert_eq!(noded.host.tasks().await, [TaskStatus::unknown(id.clone())]);
    let task = id.clone();
    let stop = noded.host.about_task(NodeRequest::TaskStop { task }).await;
    let NodeFrame::Failed { reason } = stop.last else {
        panic!("expected a failure, got {:?}", stop.last);
    };
    let by_hand = format!("run on the Node: kill {supervisor}");
    assert!(reason.ends_with(&by_hand), "{reason}");
    assert!(is_alive(program));
    kill(supervisor, Signal::SIGTERM).unwrap();
    wait_for("the program", || !is_alive(program)).await;
}

#[tokio::test]
async fn a_supervisor_without_a_start_ends_at_once() {
    let run = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = tokio::process::Command::new(noded());
    command
        .args([
            "task",
            "--run-dir",
            run.path().to_str().unwrap(),
            "3fa91c02",
        ])
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let ended = tokio::time::timeout(support::STEP_LIMIT / 2, command.output()).await;
    let output = ended.expect("it waits").unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(log.contains("no start waits for this task"), "{log}");
    assert_eq!(fs::read_dir(run.path()).unwrap().count(), 0);
}

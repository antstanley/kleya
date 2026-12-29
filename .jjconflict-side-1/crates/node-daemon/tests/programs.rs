//! Programs that the binary `kleya-noded` starts through itself.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod support;

use node_core::{NodeFrame, TerminalSize};
use std::{fs, path::Path, process::Stdio};
use support::{noded, terminal_request, wait_for, Host};

struct Noded {
    host: Host,
    // Only Linux has a score that says whom the kernel ends first.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    daemon: tokio::process::Child,
}

impl Noded {
    /// Start `executable` with an `oom_score_adj` of at least `score`.
    async fn start(executable: &Path, score: i32) -> Self {
        let host = Host::start().await;
        // Raising needs no right. Where the file is missing, there is nothing to test.
        let script = "test \"$(cat /proc/self/oom_score_adj)\" -ge \"$0\" ||
            echo \"$0\" >/proc/self/oom_score_adj; exec \"$@\"";
        let daemon = tokio::process::Command::new("/bin/sh")
            .args(["-c", script, &score.to_string()])
            .arg(executable)
            .args(host.serve_arguments())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        host.wait_until_registered(true).await;
        Self { host, daemon }
    }
}

fn finished(status: i32) -> NodeFrame {
    NodeFrame::finished(status)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_notices_nothing_of_its_start() {
    let noded = Noded::start(noded(), 0).await;
    let host = &noded.host;
    // The arguments look like options of the helper, or need quotes in a shell.
    let given = ["--group", "/x", "--", "", "a b", "$HOME", "é\n"];
    let ended = host
        .run(&[&["/usr/bin/printf", "<%s>"], &given[..]].concat())
        .await;
    assert_eq!(ended.stdout, given.map(|arg| format!("<{arg}>")).concat());
    assert_eq!((ended.frame, ended.stderr), (finished(0), String::new()));

    // `PATH` is that of the session. The daemon has another one.
    let ended = host.run(&["env"]).await;
    let home = host.path("home");
    let expected = format!("HOME={}\n", home.display());
    assert!(ended.stdout.contains(&expected), "{}", ended.stdout);

    // A status is passed on, also one with which the helper reports.
    for status in [0, 3, 126, 127, 255] {
        let ended = host.sh(&format!("exit {status}")).await;
        assert_eq!(ended.frame, finished(status));
    }
    // Also if the file in which the helper would have reported is gone.
    let remove = format!("rm -f '{}'/start-*; exit 127", host.path("state").display());
    assert_eq!(host.sh(&remove).await.frame, finished(127));
    // Rust programs ignore SIGPIPE, but those that they start must not.
    for (signal, status) in [("PIPE", 141), ("TERM", 143), ("KILL", 137)] {
        let ended = host.sh(&format!("kill -{signal} $$; sleep 9")).await;
        assert_eq!(ended.frame, finished(status), "{signal}");
    }
    let state = fs::read_dir(host.path("state")).unwrap();
    let names = state.map(|entry| entry.unwrap().file_name());
    assert_eq!(names.collect::<Vec<_>>(), ["machine.lock"]);
}

/// The beginning of the reason. The directories that were searched follow, which a frame can cut.
const NO_SUCH_PROGRAM: &str = "program 'kleya-no-such-program' not found in /";

fn assert_failed(frame: &NodeFrame, beginning: &str) {
    let NodeFrame::Failed { reason } = frame else {
        panic!("expected a failure, got {frame:?}");
    };
    assert!(reason.starts_with(beginning), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_cannot_start_is_named() {
    let noded = Noded::start(noded(), 0).await;
    let host = &noded.host;
    fs::write(host.path("home/text"), "not a program").unwrap();
    let size = TerminalSize { rows: 24, cols: 80 };
    for (program, reason) in [
        ("kleya-no-such-program", NO_SUCH_PROGRAM),
        ("/no/such/program", "program '/no/such/program' not found"),
        ("./text", "program './text' is not executable"),
    ] {
        let ended = host.run(&[program]).await;
        assert_failed(&ended.frame, reason);
        assert_eq!((ended.stdout, ended.stderr), <(String, String)>::default());
    }
    let request = terminal_request(&["kleya-no-such-program"], size);
    let ended = host.begin(request).await.ended().await;
    assert_eq!(ended.stdout, "");
    assert_failed(&ended.frame, NO_SUCH_PROGRAM);
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_start_after_the_file_of_the_daemon_was_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("kleya-noded");
    fs::copy(noded(), &executable).unwrap();
    let noded = Noded::start(&executable, 0).await;
    // As an update does it: a rename, and the old file is gone.
    let next = dir.path().join("next");
    fs::write(&next, "another revision").unwrap();
    fs::rename(&next, &executable).unwrap();

    let size = TerminalSize { rows: 31, cols: 97 };
    let request = terminal_request(&["stty", "size"], size);
    let ended = noded.host.begin(request).await.ended().await;
    assert_eq!(ended.stdout.trim_end(), "31 97");
    assert_eq!(ended.frame, finished(0));
    let ended = noded.host.run(&["kleya-no-such-program"]).await;
    assert_failed(&ended.frame, NO_SUCH_PROGRAM);

    let adapter = r#"{"version":1,"terminal":
        {"name":"t","launch":["/usr/bin/printf","%s\n"],"result":"line"}}"#;
    assert_eq!(noded.host.configure(adapter).await, finished(0));
    let reference = "session:1".to_owned();
    let created = noded.host.terminal(&["session:1"]).await;
    assert_eq!(created, NodeFrame::Created { reference });
    let adapter = adapter.replace("/usr/bin/printf", "/no/such/program");
    assert_eq!(noded.host.configure(&adapter).await, finished(0));
    let refused = noded.host.terminal(&["session:1"]).await;
    assert_failed(&refused, "program '/no/such/program' not found");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_program_is_ended_with_those_it_started() {
    let noded = Noded::start(noded(), 0).await;
    let host = &noded.host;
    let marker = host.path("home/pids");
    let script = "sleep 60 & echo $$ $! >pids; wait";
    let running = host.begin_run(&["/bin/sh", "-c", script]).await;
    wait_for("the program", || {
        fs::read_to_string(&marker).is_ok_and(|t| t.ends_with('\n'))
    })
    .await;
    drop(running);
    let pids = fs::read_to_string(&marker).unwrap();
    let ended = |pid: &str| {
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output();
        let state = String::from_utf8(ps.unwrap().stdout).unwrap();
        // A zombie has ended.
        state.trim().is_empty() || state.starts_with('Z')
    };
    wait_for("the end", || pids.split_whitespace().all(ended)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn the_kernel_ends_a_program_before_a_daemon() {
    let score = |pid: &str| {
        let text = fs::read_to_string(format!("/proc/{pid}/oom_score_adj"));
        text.unwrap().trim().parse::<i32>().unwrap()
    };
    let own = score("self");
    for wanted in [0, 499, 500, 501, 700] {
        let noded = Noded::start(noded(), wanted).await;
        let daemon = noded.daemon.id().unwrap().to_string();
        let ended = noded.host.run(&["cat", "/proc/self/oom_score_adj"]).await;
        let of_program: i32 = ended.stdout.trim().parse().unwrap();
        assert_eq!(score(&daemon), own.max(wanted));
        assert_eq!(of_program, own.max(wanted).max(500), "{wanted}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_control_groups_a_limit_is_refused_and_nothing_starts() {
    let noded = Noded::start(noded(), 0).await;
    let host = &noded.host;
    let reason = "this Node cannot limit memory: ";
    let is_refused = |frame: &NodeFrame| match frame {
        NodeFrame::Invalid { reason: said } => said.starts_with(reason),
        _ => false,
    };
    let begun = host.path("home/begun");

    let ended = host.limited("touch begun", "64MiB").await;
    assert!(is_refused(&ended.frame), "{ended:?}");
    assert_eq!((ended.stdout, ended.stderr), <(String, String)>::default());
    let answer = host.apply(&[&["touch", "begun"]], Some("64MiB")).await;
    assert!(is_refused(&answer), "{answer:?}");

    // Settings with a limit change nothing, not even what else is in them.
    let settings = r#"{"version":1,"env":{"A":"new"},"memory":"64MiB"}"#;
    let answer = host.configure(settings).await;
    assert!(is_refused(&answer), "{answer:?}");
    let ended = host.sh("test -z \"$A\"").await;
    assert_eq!(ended.frame, finished(0));
    assert!(!begun.exists());

    let settings = r#"{"version":1,"env":{"A":"new"},"memory":null}"#;
    assert_eq!(host.configure(settings).await, finished(0));
    let ended = host.sh("touch begun; echo $A").await;
    assert_eq!((ended.stdout.as_str(), ended.frame), ("new\n", finished(0)));
    assert!(begun.exists());
}

/// The disk can be too full for a report.
#[test]
fn without_a_report_a_failed_start_is_told_like_in_a_shell() {
    for (program, status) in [("/no/such/program", 127), ("/", 126)] {
        let mut command = std::process::Command::new(noded());
        let ended = command.args(["enter", "--", program]).output().unwrap();
        assert_eq!(ended.status.code(), Some(status), "{program}");
        let said = String::from_utf8(ended.stderr).unwrap();
        assert!(said.starts_with("kleya-noded: the program was not started: "));
        assert_eq!((said.lines().count(), ended.stdout), (1, vec![]), "{said}");
    }
}

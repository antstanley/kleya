//! What a lack of memory does to the sessions of a real `kleya-noded` in control groups of the
//! kernel.
//!
//! systemd starts the daemon in a transient slice of 128 MiB, like the units of a launched Node.
//! That needs `sudo` without a password. Without it, tests fail in CI, and skip and say so
//! elsewhere. No test can use up the memory of the machine.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    missing_docs
)]

mod support;

use node_core::{MemoryShortage, NodeFrame, NodeRequest, ShortageScope, TerminalSize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};
use support::{noded, terminal_request, wait_for, Host};

const MIB: u64 = 1 << 20;
const SLICE_BYTES: u64 = 128 * MIB;
/// One session may use 80 % of that, in whole pages.
const SESSION_BYTES: u64 = SLICE_BYTES / 100 * 80 / 4096 * 4096;
/// Uses 300 MiB in one process if nothing stops it, and says how that process ended. The memory
/// of `tail` or `sort` would depend on whose tools these are.
const GROW: &str = "python3 -c 'print(len(bytearray(300 << 20)))'; echo $?";

fn sudo(args: &[&str]) -> bool {
    let mut command = Command::new("sudo");
    command.arg("-n").args(args).stdin(Stdio::null());
    command.stdout(Stdio::null()).status().unwrap().success()
}

/// Whether this host has what the tests need.
fn has_groups() -> bool {
    let able = Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
        && Path::new("/run/systemd/system").exists()
        && Command::new("sudo")
            .args(["-n", "systemd-run", "--version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    if !able {
        let on_ci = std::env::var_os("CI").is_some();
        assert!(!on_ci, "CI lacks passwordless sudo, systemd or cgroup v2");
        eprintln!("skipping: no passwordless sudo, systemd or cgroup v2");
    }
    able
}

/// `kleya-noded` as a service in a slice of its own.
struct Service {
    host: Host,
    slice: String,
    unit: String,
}

impl Drop for Service {
    fn drop(&mut self) {
        // Everything in the slice ends with it.
        sudo(&["systemctl", "stop", &self.slice]);
    }
}

/// Settings with which a launched Node runs `kleya-noded`.
const DELEGATED: [&str; 2] = ["Delegate=memory", "OOMPolicy=continue"];

impl Service {
    async fn start() -> Self {
        Self::start_with(&DELEGATED).await
    }

    async fn start_with(settings: &[&str]) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("kleyatest{}x{number}", std::process::id());
        let service = Self {
            host: Host::start().await,
            slice: format!("{name}.slice"),
            unit: format!("{name}.service"),
        };
        let manager = "org.freedesktop.systemd1";
        let (object, bytes) = ("/org/freedesktop/systemd1", SLICE_BYTES.to_string());
        let interface = format!("{manager}.Manager");
        let call = ["busctl", "call", manager, object, &interface];
        let start = [
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &service.slice,
            "fail",
        ];
        // Swap would only make the tests slow.
        let limits = [
            "2",
            "MemoryMax",
            "t",
            &bytes,
            "MemorySwapMax",
            "t",
            "0",
            "0",
        ];
        assert!(sudo(&[&call[..], &start, &limits].concat()));
        service.start_unit(settings);
        service.host.wait_until_registered(true).await;
        service
    }

    fn start_unit(&self, settings: &[&str]) {
        let (uid, gid) = (rustix::process::getuid(), rustix::process::getgid());
        let mut command = Command::new("sudo");
        command
            .args([
                "-n",
                "systemd-run",
                "--quiet",
                "--collect",
                "--unit",
                &self.unit,
            ])
            .args(["--slice", &self.slice])
            .args([
                format!("--uid={}", uid.as_raw()),
                format!("--gid={}", gid.as_raw()),
            ])
            .args(settings.iter().flat_map(|setting| ["-p", setting]))
            .args(["-p", "Restart=on-failure", "-p", "RestartSec=200ms"]);
        // Where coverage is measured, the daemon writes its counts to this file.
        if let Ok(file) = std::env::var("LLVM_PROFILE_FILE") {
            command.arg(format!("--setenv=LLVM_PROFILE_FILE={file}"));
        }
        command.arg(noded()).args(self.host.serve_arguments());
        assert!(command.status().unwrap().success());
    }

    fn group(&self) -> PathBuf {
        let root = Path::new("/sys/fs/cgroup");
        root.join(&self.slice).join(&self.unit)
    }

    /// Names of the groups of sessions.
    fn sessions(&self) -> Vec<String> {
        let entries = fs::read_dir(self.group()).unwrap().flatten();
        let names = entries.map(|entry| entry.file_name().into_string().unwrap());
        names.filter(|name| name.starts_with("session-")).collect()
    }

    fn main_process(&self) -> String {
        let args = ["show", "-p", "MainPID", "--value", &self.unit];
        let shown = Command::new("systemctl").args(args).output().unwrap();
        String::from_utf8(shown.stdout).unwrap().trim().to_owned()
    }
}

/// A file that goes when the test ends, also if that fails.
struct RemovedFile(String);

impl Drop for RemovedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn finished(status: i32) -> NodeFrame {
    NodeFrame::finished(status)
}

/// The end of a session that lost one process at `limit`.
fn lost_one(status: i32, scope: ShortageScope, limit: u64) -> NodeFrame {
    let memory = Some(MemoryShortage {
        ended: 1,
        scope,
        limit_bytes: Some(limit),
    });
    NodeFrame::Finished { status, memory }
}

/// The same at the limit that a session has without a setting.
fn lost_at_usual_limit(status: i32) -> NodeFrame {
    lost_one(status, ShortageScope::Session, SESSION_BYTES)
}

const BASH: [&str; 2] = ["/bin/bash", "-c"];

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_grows_loses_a_process_and_the_others_go_on() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let daemon = service.main_process();
    let mut other = host.begin_run(&["cat"]).await;
    wait_for("the session", || service.sessions().len() == 1).await;

    let ended = host.sh("cat /proc/self/cgroup").await;
    let group = ended.stdout.trim().strip_prefix("0::/").unwrap().to_owned();
    assert!(
        group.contains(&format!("{}/session-", service.unit)),
        "{group}"
    );
    let limit: u64 = host.sh(SHOW_LIMIT).await.stdout.trim().parse().unwrap();
    assert_eq!(limit, SESSION_BYTES);

    // The kernel ends the process that grows, and the shell that started it can say so.
    let ended = host.run(&[BASH[0], BASH[1], GROW]).await;
    let survived = lost_at_usual_limit(0);
    assert_eq!((ended.stdout.trim(), ended.frame), ("137", survived));
    // A program that is itself the one that grows.
    let direct = format!("exec python3 -c 'print(len(bytearray({})))'", 300 * MIB);
    let ended = host.sh(&direct).await;
    assert_eq!(
        (ended.stdout.as_str(), ended.frame),
        ("", lost_at_usual_limit(137))
    );

    let sessions = service.sessions();
    assert_eq!(sessions.len(), 1, "empty groups are removed: {sessions:?}");
    tokio::io::AsyncWriteExt::write_all(&mut other.input, b"still here")
        .await
        .unwrap();
    let ended = other.ended().await;
    assert_eq!(
        (ended.stdout.as_str(), ended.frame),
        ("still here", finished(0))
    );
    assert_eq!(service.main_process(), daemon);
    let of_daemon = fs::read_to_string(service.group().join("daemon/cgroup.procs"));
    assert_eq!(of_daemon.unwrap().trim(), daemon);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_reports_the_loss_of_an_earlier_step() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let grow = [BASH[0], BASH[1], GROW];
    let failed = host
        .apply(&[&grow, &["/bin/sh", "-c", "exit 3"]], None)
        .await;
    assert_eq!(failed, lost_at_usual_limit(3));
    let coped = host.apply(&[&grow, &["true"]], None).await;
    assert_eq!(coped, lost_at_usual_limit(0));
    assert_eq!(host.apply(&[&["true"]], None).await, finished(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_gets_the_limit_that_it_or_the_machine_settings_ask_for() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let other = host.begin_run(&["cat"]).await;
    let session = |status, mib| lost_one(status, ShortageScope::Session, mib * MIB);
    let fail = format!("{GROW}; exit 3");
    let ended = host.limited(&fail, "64MiB").await;
    assert_eq!((ended.stdout.trim(), ended.frame), ("137", session(3, 64)));
    let grow = [BASH[0], BASH[1], GROW];
    assert_eq!(host.apply(&[&grow], Some("65MiB")).await, session(0, 65));

    // For every session that has no limit of its own.
    let settings = r#"{"version":1,"memory":"70MiB"}"#;
    assert_eq!(host.configure(settings).await, finished(0));
    assert_eq!(host.run(&grow).await.frame, session(0, 70));
    assert_eq!(host.apply(&[&grow], None).await, session(0, 70));
    assert_eq!(host.limited(GROW, "80MiB").await.frame, session(0, 80));
    assert_eq!(host.apply(&[&grow], Some("80MiB")).await, session(0, 80));
    // Above the common limit, only that counts.
    let common = lost_one(0, ShortageScope::Node, SLICE_BYTES);
    assert_eq!(host.limited(GROW, "1GiB").await.frame, common);

    let usual = r#"{"version":1,"memory":null}"#;
    assert_eq!(host.configure(usual).await, finished(0));
    assert_eq!(host.run(&grow).await.frame, lost_at_usual_limit(0));
    assert_eq!(other.ended().await.frame, finished(0));
}

/// Prints the limit of the session that it runs in.
const SHOW_LIMIT: &str = "cat \"/sys/fs/cgroup/$(cut -d/ -f2- /proc/self/cgroup)/memory.max\"";

#[tokio::test(flavor = "multi_thread")]
async fn a_login_shell_and_a_terminal_server_get_their_limit() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let settings = r#"{"version":1,"memory":"70MiB","terminal":
        {"name":"t","launch":["/bin/bash","-c"],"result":"line"}}"#;
    assert_eq!(host.configure(settings).await, finished(0));
    let reference = (70 * MIB).to_string();
    let created = host.terminal(&[SHOW_LIMIT]).await;
    assert_eq!(created, NodeFrame::Created { reference });

    // Whichever shell this host has, it ends before it asks anything.
    for profile in [".zprofile", ".bash_profile", ".profile"] {
        let path = host.path("home").join(profile);
        fs::write(path, format!("echo \"limit $({SHOW_LIMIT})\"\nexit 0\n")).unwrap();
    }
    for (memory, mib) in [(None, 70), (Some("65MiB".parse().unwrap()), 65)] {
        let size = TerminalSize { rows: 24, cols: 80 };
        let term = None;
        let ended = host
            .begin(NodeRequest::Shell {
                size,
                term,
                memory,
                credentials: None,
            })
            .await;
        let ended = ended.ended().await;
        assert_eq!(ended.frame, finished(0));
        // The files of the system can print more, before and after it.
        let expected = format!("limit {}", mib * MIB);
        let mut lines = ended.stdout.lines().map(str::trim);
        assert!(lines.any(|line| line == expected), "{}", ended.stdout);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_after_a_loss_names_both() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let loss = "the kernel had ended 1 process of this session for lack of memory";
    let failed = |reason: &str| NodeFrame::Failed {
        reason: format!("{reason} ({loss})"),
    };
    // The first step lost its compiler and hid that, so the second has no program to run.
    let grow = [BASH[0], BASH[1], GROW];
    let answer = host.apply(&[&grow, &["./built"]], None).await;
    assert_eq!(answer, failed("program './built' not found"));

    let adapter = r#"{"version":1,"terminal":
        {"name":"t","launch":["/bin/bash","-c"],"result":"line"}}"#;
    assert_eq!(host.configure(adapter).await, finished(0));
    let answer = host.terminal(&[&format!("{GROW}; exit 1")]).await;
    let malformed = "terminal adapter returned an invalid session reference";
    assert_eq!(answer, failed(malformed));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loss_in_a_group_that_a_program_made_counts_for_its_session() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    // As container tools do it: every process moves down, and the groups below get the memory.
    let divide = "own=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); mkdir $own/a $own/b
        echo $$ >$own/a/cgroup.procs; echo +memory >$own/cgroup.subtree_control || exit 9";
    let ended = host.sh(&format!("{divide}\n{GROW}")).await;
    assert_eq!(
        (ended.stdout.trim(), ended.frame),
        ("137", lost_at_usual_limit(0))
    );
    // A limit that the program has set itself is not that of the session.
    let own_limit = "echo 33554432 >$own/b/memory.max
        sh -c 'echo $$ >'$own'/b/cgroup.procs; exec python3 -c \"bytearray(300 << 20)\"'; echo $?";
    let ended = host.sh(&format!("{divide}\n{own_limit}")).await;
    let memory = Some(MemoryShortage {
        ended: 1,
        scope: ShortageScope::Session,
        limit_bytes: None,
    });
    let lost = NodeFrame::Finished { status: 0, memory };
    assert_eq!((ended.stdout.trim(), ended.frame), ("137", lost));
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_and_jobs_run_in_a_group_too() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let in_a_group = |text: &str| text.contains(&format!("{}/session-", service.unit));

    let size = TerminalSize {
        rows: 24,
        cols: 200,
    };
    let request = terminal_request(&["cat", "/proc/self/cgroup"], size);
    let ended = host.begin(request).await.ended().await;
    assert!(in_a_group(&ended.stdout), "{ended:?}");

    let adapter = r#"{"version":1,"terminal":
        {"name":"t","launch":["/usr/bin/cut","-d:","-f3"],"result":"line"}}"#;
    assert_eq!(host.configure(adapter).await, finished(0));
    let created = host.terminal(&["/proc/self/cgroup"]).await;
    assert!(
        matches!(&created, NodeFrame::Created { reference } if in_a_group(reference)),
        "{created:?}"
    );

    let copies = ["one", "two"].map(|to| ["cp", "/proc/self/cgroup", to]);
    let steps: [&[&str]; 2] = [&copies[0], &copies[1]];
    assert_eq!(host.apply(&steps, None).await, finished(0));
    let [one, two] = ["home/one", "home/two"].map(|f| fs::read_to_string(host.path(f)).unwrap());
    assert!(in_a_group(&one) && one == two, "{one} {two}");
    assert_eq!(service.sessions(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_in_memory_count_for_the_session_that_writes_them() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let other = service.host.begin_run(&["cat"]).await;
    let file = format!("/dev/shm/{}", service.unit);
    let _removed = RemovedFile(file.clone());
    let command = format!("dd if=/dev/zero of={file} bs=1M count=200 2>/dev/null; echo $?");
    let ended = service.host.sh(&command).await;
    let size = fs::metadata(&file).unwrap().len();
    // The files stay when `dd` is gone, so the kernel can end the shell too.
    let NodeFrame::Finished { status, memory } = ended.frame else {
        panic!("{ended:?}");
    };
    assert!(ended.stdout.trim() == "137" || status == 137, "{status}");
    let memory = memory.expect("a loss");
    assert_eq!(memory.scope, ShortageScope::Session);
    assert_eq!(memory.limit_bytes, Some(SESSION_BYTES));
    assert!(size < SLICE_BYTES, "{size}");
    assert_eq!(other.ended().await.frame, finished(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn at_the_common_limit_only_the_session_that_lost_a_process_hears_of_it() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    // Together with the other one it reaches the limit of the slice, and it is the smaller one.
    let hold = format!(
        "import sys; held = bytearray({}); print(1, flush=True); open('held', 'w'); \
         sys.stdin.read()",
        40 * MIB
    );
    let smaller = host.begin_run(&["python3", "-c", &hold]).await;
    let ready = host.path("home/held");
    wait_for("the memory", || ready.exists()).await;
    let ended = host.run(&[BASH[0], BASH[1], GROW]).await;
    let lost = lost_one(0, ShortageScope::Node, SLICE_BYTES);
    assert_eq!((ended.stdout.trim(), ended.frame), ("137", lost));
    assert_eq!(smaller.ended().await.frame, finished(0));

    // The common limit was reached before this session began, so its own is named.
    let ended = host.run(&[BASH[0], BASH[1], GROW]).await;
    assert_eq!(ended.frame, lost_at_usual_limit(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_leaves_its_process_group_stays_in_the_control_group() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let pid = host.path("home/pid");
    let leave = "setsid sh -c 'echo $$ >pid; exec sleep 60' </dev/null >/dev/null 2>&1 &
        while ! test -s pid; do sleep 0.01; done";
    assert_eq!(host.sh(leave).await.frame, finished(0));
    let pid = fs::read_to_string(pid).unwrap().trim().to_owned();
    let sessions = service.sessions();
    assert_eq!(sessions.len(), 1);
    let group = service.group().join(&sessions[0]);
    let processes = || fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
    assert_eq!(processes().trim(), pid);

    // It keeps the group while others come and go, and the next one after it removes that.
    assert_eq!(host.sh("true").await.frame, finished(0));
    assert_eq!(service.sessions(), sessions);
    assert_eq!(host.sh(&format!("kill {pid}")).await.frame, finished(0));
    wait_for("the end", || processes().is_empty()).await;
    assert_eq!(host.sh("true").await.frame, finished(0));
    assert_eq!(service.sessions(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn groups_that_a_program_makes_are_removed_with_that_of_its_session() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    // As container tools do it, and one program goes on in there.
    let divide = "own=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup); mkdir -p $own/a/b $own/c
        setsid sh -c 'echo $$ >'$own'/a/b/cgroup.procs; echo $$ >pid; exec sleep 60' \
            </dev/null >/dev/null 2>&1 &
        while ! test -s pid; do sleep 0.01; done";
    assert_eq!(host.sh(divide).await.frame, finished(0));
    let sessions = service.sessions();
    assert_eq!(sessions.len(), 1);
    let group = service.group().join(&sessions[0]);

    // While it runs, nothing is taken from it, not even an empty group.
    assert_eq!(host.sh("true").await.frame, finished(0));
    assert_eq!(service.sessions(), sessions);
    assert!(group.join("c").exists());

    assert_eq!(host.sh("kill $(cat pid)").await.frame, finished(0));
    let events = || fs::read_to_string(group.join("cgroup.events")).unwrap_or_default();
    wait_for("the end", || !events().contains("populated 1")).await;
    assert_eq!(host.sh("true").await.frame, finished(0));
    assert_eq!(service.sessions(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_operation_does_not_run_outside_of_a_group() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    // The second request passes the check of its ID while the first still waits for its input.
    let waiting = host.announce(&["touch", "started"]).await;
    let running = host.begin_repeated(&["cat"]).await;
    wait_for("the session", || service.sessions().len() == 1).await;
    let reason = "another session has the same operation ID".to_owned();
    assert_eq!(waiting.answer().await, NodeFrame::Failed { reason });
    assert!(!host.path("home/started").exists());
    // The refusal leaves the group to the session that has it.
    assert_eq!(service.sessions().len(), 1);
    assert_eq!(running.ended().await.frame, finished(0));
}

/// Nodes from before the slice and the delegation, whose binary alone was updated.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_with_the_old_settings_starts_programs_beside_itself() {
    if !has_groups() {
        return;
    }
    let service = Service::start_with(&[]).await;
    let ended = service.host.sh("cat /proc/self/cgroup").await;
    let expected = format!("0::/{}/{}\n", service.slice, service.unit);
    assert_eq!((ended.stdout, ended.frame), (expected, finished(0)));
    let entries = fs::read_dir(service.group()).unwrap().flatten();
    let below = entries.filter(|entry| entry.file_type().unwrap().is_dir());
    assert_eq!(below.count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_that_is_killed_or_restarted_begins_again() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    let restart = ["systemctl", "restart", &service.unit];
    let kill = [
        "systemctl",
        "kill",
        "-s",
        "KILL",
        "--kill-who=main",
        &service.unit,
    ];
    for end in [&restart[..], &kill[..]] {
        let daemon = service.main_process();
        let leave = "setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!; exec sleep 60";
        let running = host.begin_run(&["/bin/sh", "-c", leave]).await;
        wait_for("the session", || service.sessions().len() == 1).await;
        let group = service.group().join(&service.sessions()[0]);
        wait_for("its programs", || {
            fs::read_to_string(group.join("cgroup.procs")).is_ok_and(|p| p.lines().count() == 2)
        })
        .await;
        assert!(sudo(end));
        // systemd ends what is left, and starts the daemon in an empty group.
        wait_for("another daemon", || {
            let now = service.main_process();
            now != "0" && now != daemon && service.group().join("daemon").exists()
        })
        .await;
        assert_eq!(service.sessions(), Vec::<String>::new());
        drop(running);
        host.wait_until_registered(true).await;
        let ended = host.run(&[BASH[0], BASH[1], GROW]).await;
        assert_eq!(ended.frame, lost_at_usual_limit(0));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_sessions_at_once_each_have_a_group() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let host = &service.host;
    for _ in 0..2 {
        let running = (0..20).map(|_| host.begin_run(&["cat"]));
        let mut all = Vec::new();
        for start in running {
            all.push(start.await);
        }
        wait_for("all sessions", || service.sessions().len() == 20).await;
        for running in all {
            assert_eq!(running.ended().await.frame, finished(0));
        }
        wait_for("their end", || service.sessions().is_empty()).await;
    }
}

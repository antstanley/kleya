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

use node_core::{MemoryShortage, NodeFrame, ShortageScope};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};
use support::{noded, wait_for, Host};

const MIB: u64 = 1 << 20;
const SLICE_BYTES: u64 = 128 * MIB;
/// One session may use 80 % of that, in whole pages.
const SESSION_BYTES: u64 = SLICE_BYTES / 100 * 80 / 4096 * 4096;
/// Uses 300 MiB in one process if nothing stops it, and says how that process ended.
const GROW: &str = "head -c 300M /dev/zero | tail -n1 >/dev/null; echo \"${PIPESTATUS[1]}\"";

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

impl Service {
    async fn start() -> Self {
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
        service.start_unit();
        service.host.wait_until_registered(true).await;
        service
    }

    fn start_unit(&self) {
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
            .args(["-p", "Delegate=memory", "-p", "OOMPolicy=continue"])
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
    let show = "cat \"/sys/fs/cgroup/$(cut -d/ -f2- /proc/self/cgroup)/memory.max\"";
    let limit: u64 = host.sh(show).await.stdout.trim().parse().unwrap();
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
    // Above the common limit, only that counts.
    let common = lost_one(0, ShortageScope::Node, SLICE_BYTES);
    assert_eq!(host.limited(GROW, "1GiB").await.frame, common);

    let usual = r#"{"version":1,"memory":null}"#;
    assert_eq!(host.configure(usual).await, finished(0));
    assert_eq!(host.run(&grow).await.frame, lost_at_usual_limit(0));
    assert_eq!(other.ended().await.frame, finished(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_in_memory_count_for_the_session_that_writes_them() {
    if !has_groups() {
        return;
    }
    let service = Service::start().await;
    let other = service.host.begin_run(&["cat"]).await;
    let file = format!("/dev/shm/{}", service.unit);
    let command = format!("dd if=/dev/zero of={file} bs=1M count=200 2>/dev/null; echo $?");
    let ended = service.host.sh(&command).await;
    let size = fs::metadata(&file).unwrap().len();
    fs::remove_file(&file).unwrap();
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

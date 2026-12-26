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

use node_core::NodeFrame;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};
use support::{noded, wait_for, Host};

const MIB: u64 = 1 << 20;
const SLICE_BYTES: u64 = 128 * MIB;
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
    NodeFrame::Finished { status }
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

    // One session may use 80 % of the slice.
    let ended = host.sh("cat /proc/self/cgroup").await;
    let group = ended.stdout.trim().strip_prefix("0::/").unwrap().to_owned();
    assert!(
        group.contains(&format!("{}/session-", service.unit)),
        "{group}"
    );
    let show = "cat \"/sys/fs/cgroup/$(cut -d/ -f2- /proc/self/cgroup)/memory.max\"";
    let limit: u64 = host.sh(show).await.stdout.trim().parse().unwrap();
    assert_eq!(limit, SLICE_BYTES / 100 * 80 / 4096 * 4096);

    // The kernel ends the process that grows, and the shell that started it can say so.
    let ended = host.run(&[BASH[0], BASH[1], GROW]).await;
    assert_eq!((ended.stdout.trim(), ended.frame), ("137", finished(0)));
    // A program that is itself the one that grows.
    let direct = format!("exec python3 -c 'print(len(bytearray({})))'", 300 * MIB);
    let ended = host.sh(&direct).await;
    assert_eq!((ended.stdout.as_str(), ended.frame), ("", finished(137)));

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
    let lost = ended.stdout.trim() == "137" || ended.frame == finished(137);
    assert!(lost, "{ended:?}");
    assert!(size < SLICE_BYTES, "{size}");
    assert_eq!(other.ended().await.frame, finished(0));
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
        assert_eq!((ended.stdout.trim(), ended.frame), ("137", finished(0)));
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

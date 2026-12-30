//! Tasks whose supervisors are units of systemd, as on a launched Node.
//!
//! A script in the place of `systemctl` starts the binary `kleya-noded` in a transient unit with
//! the settings of `kleya-taskd@.service`, so that nothing is installed on this host. That needs
//! `sudo` without a password. Without it, tests fail in CI, and skip and say so elsewhere.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    missing_docs
)]

mod support;

use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use node_core::{NodeFrame, NodeReadinessProbe, NodeRequest, TaskId, TaskState, TaskUntil};
use node_daemon::{
    bus::{run_node_daemon, NodeDaemonOptions},
    tasks::launch::TaskStarter,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};
use support::{noded, op_id_of, task_request, wait_for, Host};
use tokio_util::sync::CancellationToken;

fn sudo(args: &[&str]) -> bool {
    let mut command = Command::new("sudo");
    command.arg("-n").args(args).stdin(Stdio::null());
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether this host has what the tests need.
fn has_units() -> bool {
    let able = Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
        && Path::new("/run/systemd/system").exists()
        && sudo(&["systemd-run", "--version"]);
    if !able {
        let on_ci = std::env::var_os("CI").is_some();
        assert!(!on_ci, "CI lacks passwordless sudo, systemd or cgroup v2");
        eprintln!("skipping: no passwordless sudo, systemd or cgroup v2");
    }
    able
}

/// A Node that starts its supervisors as units.
struct Node {
    host: Host,
    name: String,
    cancel: CancellationToken,
    /// A small file system for the state, if there is one.
    mounted: Option<PathBuf>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Everything in the slice ends with it.
        sudo(&["systemctl", "stop", &format!("{}.slice", self.name)]);
        if let Some(place) = &self.mounted {
            sudo(&["umount", "-l", place.to_str().unwrap()]);
        }
    }
}

impl Node {
    async fn start(state_size: Option<&str>) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let node = Self {
            host: Host::start().await,
            name: format!("kleyatask{}x{number}", std::process::id()),
            cancel: CancellationToken::new(),
            mounted: None,
        };
        node.serve(state_size, "loaded").await
    }

    /// Serve with a `systemctl` to which `load_state` is that of every unit.
    async fn serve(mut self, state_size: Option<&str>, load_state: &str) -> Self {
        let state = self.host.path("state");
        if let Some(size) = state_size {
            let ids = (rustix::process::getuid(), rustix::process::getgid());
            let (uid, gid) = (ids.0.as_raw(), ids.1.as_raw());
            let options = format!("size={size},uid={uid},gid={gid},mode=0700");
            let place = state.to_str().unwrap();
            self.mounted = Some(state.clone());
            let mount = ["mount", "-t", "tmpfs", "-o", &options, "tmpfs", place];
            assert!(sudo(&mount));
        }
        let options = NodeDaemonOptions {
            readiness: NodeReadinessProbe::Immediate,
            state_dir: state,
            home_dir: self.host.path("home"),
            kleyad_socket: None,
            run_dir: Some(self.host.path("run")),
            system_node: false,
            helper: Some(noded().into()),
            task_starter: TaskStarter::Unit(self.systemctl(load_state)),
        };
        tokio::spawn(run_node_daemon(options, self.cancel.clone()));
        self.host.wait_until_registered(true).await;
        self
    }

    /// A program that does what `systemctl` does for `kleya-noded`.
    fn systemctl(&self, load_state: &str) -> PathBuf {
        let (uid, gid) = (rustix::process::getuid(), rustix::process::getgid());
        let coverage = std::env::var("LLVM_PROFILE_FILE").map_or_else(
            |_| String::new(),
            |file| format!("--setenv='LLVM_PROFILE_FILE={file}'"),
        );
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = show ]; then echo {load_state}; exit; fi\n\
             [ \"$1 $2\" = 'restart --' ] || exit 1\n\
             id=${{3#kleya-taskd@}}; id=${{id%.service}}\n\
             exec systemd-run --quiet --collect --unit \"{name}-$id\" --slice {name}.slice \\\n\
             --uid={} --gid={} {coverage} -p Delegate=memory -p OOMPolicy=continue \\\n\
             -p KillMode=mixed -p TimeoutStopSec=15s \\\n\
             '{}' task --run-dir '{}' \"$id\"\n",
            uid.as_raw(),
            gid.as_raw(),
            noded().display(),
            self.host.path("run").display(),
            name = self.name,
        );
        let file = self.host.path("systemctl");
        fs::write(&file, script).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        file
    }

    fn unit(&self, id: &TaskId) -> String {
        format!("{}-{id}.service", self.name)
    }

    fn group(&self, id: &TaskId) -> PathBuf {
        let slice = format!("/sys/fs/cgroup/{}.slice", self.name);
        Path::new(&slice).join(self.unit(id))
    }

    fn shown(&self, id: &TaskId) -> String {
        let file = self.host.path("state/tasks").join(id.as_str());
        fs::read_to_string(file.join("stdout.0")).unwrap_or_default()
    }

    /// Start a program that starts another one, which leaves its session and its process group.
    async fn with_runaway(&self) -> (TaskId, Vec<Pid>) {
        let script = "setsid sleep 300 >/dev/null 2>&1 & \
            sleep 0.2; pgrep -f 'sleep 300' -s \"$(pgrep -P $$ sleep | head -1)\"; \
            echo $$; exec sleep 300";
        let id = self.host.task(&["bash", "-c", script], b"").await;
        wait_for("both programs", || self.shown(&id).lines().count() == 2).await;
        let shown = self.shown(&id);
        let ids = shown.lines().map(|line| line.trim().parse().unwrap());
        (id, ids.map(Pid::from_raw).collect())
    }
}

fn is_alive(process: Pid) -> bool {
    kill(process, None).is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_what_has_left_the_process_group() {
    if !has_units() {
        return;
    }
    let node = Node::start(None).await;
    let (id, programs) = node.with_runaway().await;
    let group = node.group(&id);
    let session = group.join(format!("session-{}", op_id_of(&id)));
    let inside = |dir: &str| fs::read_to_string(group.join(dir).join("cgroup.procs")).unwrap();
    assert_eq!(inside("daemon").lines().count(), 1);
    for program in &programs {
        let line = program.to_string();
        assert!(fs::read_to_string(session.join("cgroup.procs"))
            .unwrap()
            .lines()
            .any(|it| it == line));
    }
    node.host.stop_task(&id).await;
    assert!(!programs.iter().any(|it| is_alive(*it)));
    assert_eq!(node.host.task_status(&id).await.status, Some(143));
    wait_for("the unit", || !group.exists()).await;
    assert!(!node.host.path("run/tasks").join(id.as_str()).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_left_of_a_task_that_is_lost() {
    if !has_units() {
        return;
    }
    let node = Node::start(None).await;
    let (id, programs) = node.with_runaway().await;
    let supervisor = fs::read_to_string(node.group(&id).join("daemon/cgroup.procs"));
    let supervisor = Pid::from_raw(supervisor.unwrap().trim().parse().unwrap());
    kill(supervisor, Signal::SIGKILL).unwrap();
    wait_for("the programs", || !programs.iter().any(|it| is_alive(*it))).await;
    let lost = node.host.task_status(&id).await;
    assert_eq!((lost.state, lost.reason), (TaskState::Lost, None));

    let (id, programs) = node.with_runaway().await;
    assert!(sudo(&["systemctl", "stop", &node.unit(&id)]));
    assert!(!programs.iter().any(|it| is_alive(*it)));
    let lost = node.host.task_status(&id).await;
    assert_eq!(lost.state, TaskState::Lost);
    assert!(lost.reason.unwrap().contains("told to end"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_has_the_memory_limit_that_it_asks_for() {
    if !has_units() {
        return;
    }
    let node = Node::start(None).await;
    let grow = "python3 -c 'print(len(bytearray(300 << 20)))'";
    let request = |limit: &str| {
        let mut request = task_request(&["bash", "-c", grow], b"");
        let NodeRequest::TaskStart { memory, .. } = &mut request else {
            unreachable!("it starts a task");
        };
        *memory = Some(limit.parse().unwrap());
        request
    };
    for (limit, status) in [("64MiB", 137), ("1GiB", 0)] {
        let id = node.host.next_task();
        let asked = node.host.ask_tasks(op_id_of(&id), request(limit), b"");
        assert_eq!(asked.await.last, NodeFrame::finished(0));
        let log = node.host.task_log(&id, TaskUntil::Follow).await;
        let last = &log.tasks[1];
        assert_eq!(last.status, Some(status), "{limit}");
        let shortage = last.memory.map(|memory| memory.limit_bytes);
        assert_eq!(shortage, (status != 0).then_some(Some(64 << 20)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_costs_output_and_nothing_else() {
    if !has_units() {
        return;
    }
    let node = Node::start(Some("3m")).await;
    let gate = node.host.path("gate");
    let script = format!(
        "head -c 6000000 /dev/zero; while [ ! -e {} ]; do sleep 0.05; done; echo last; exit 3",
        gate.display()
    );
    let id = node.host.task(&["sh", "-c", &script], b"").await;
    let dir = node.host.path("state/tasks").join(id.as_str());
    let kept = || {
        let sizes = [0, 1, 2].map(|part| fs::metadata(dir.join(format!("stdout.{part}"))));
        sizes
            .into_iter()
            .flatten()
            .map(|meta| meta.len())
            .sum::<u64>()
    };
    let mut output = node.host.task_status(&id).await.stdout.unwrap();
    for _ in 0..100 {
        if output.bytes == 6_000_000 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        output = node.host.task_status(&id).await.stdout.unwrap();
    }
    assert_eq!(output.bytes, 6_000_000);
    assert!(output.dropped > 2_000_000);
    assert_eq!(output.bytes - output.dropped, kept());
    fs::write(&gate, "").unwrap();
    let log = node.host.task_log(&id, TaskUntil::Follow).await;
    let last = &log.tasks[1];
    assert_eq!((last.state, last.status), (TaskState::Ended, Some(3)));
    let output = last.stdout.unwrap();
    assert_eq!(output.bytes, 6_000_005);
    assert_eq!(log.stdout.len() as u64, output.bytes - output.dropped);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_the_unit_refuses_a_task_and_says_where_to_get_it() {
    let node = Node {
        host: Host::start().await,
        name: format!("kleyatask{}none", std::process::id()),
        cancel: CancellationToken::new(),
        mounted: None,
    };
    let node = node.serve(None, "not-found").await;
    let (_, last) = node.host.try_task(&["true"], b"").await;
    let NodeFrame::Invalid { reason } = last else {
        panic!("expected a refusal, got {last:?}");
    };
    assert!(reason.starts_with("the unit kleya-taskd@.service is not installed"));
    assert!(reason.ends_with("has the command"), "{reason}");
    assert_eq!(node.host.tasks().await, []);
}

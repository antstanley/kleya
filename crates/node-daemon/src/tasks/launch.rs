//! How the supervisor of a task is started: as a unit of its own where systemd runs
//! `kleya-noded`, and as a process in a session of its own elsewhere.
//!
//! Everything in the control group of a service ends when that is restarted, so a supervisor that
//! `kleya-noded` starts itself would not outlive an update there.

use crate::{failure, invalid};
use kleya_core::{limits::UNIT_OUTPUT_BYTES_MAX, Result};
use node_core::TaskId;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncReadExt as _, process::Command};

/// Name of the subcommand of `kleya-noded` that supervises one task.
pub const TASK_COMMAND: &str = "task";
/// `systemctl` as the sudo rule of a launched Node names it.
const SYSTEMCTL: &str = "/usr/bin/systemctl";
/// Set by systemd for the main process of a service, since version 248.
const SERVICE_PROCESS_VARIABLE: &str = "SYSTEMD_EXEC_PID";
/// Set by systemd for everything in a service.
const INVOCATION_VARIABLE: &str = "INVOCATION_ID";

const NOT_INSTALLED: &str = "the unit kleya-taskd@.service is not installed on this Node; the \
    section 'Agents that go on without you' of docs/nodes.md has the command";

/// How supervisors are started on this host.
#[derive(Debug, Clone)]
pub enum TaskStarter {
    /// As `kleya-taskd@<ID>.service`, with this `systemctl`.
    Unit(PathBuf),
    /// As a process, with this executable of `kleya-noded`.
    Process(PathBuf),
}

/// Name of the unit of the task `id`.
pub(crate) fn unit(id: &TaskId) -> String {
    format!("kleya-taskd@{id}.service")
}

impl TaskStarter {
    /// What fits this process. `executable` is that of `kleya-noded`.
    #[must_use]
    pub fn detect(executable: PathBuf) -> Self {
        let variable = |name: &str| std::env::var(name).ok();
        let own = std::process::id().to_string();
        let named = variable(SERVICE_PROCESS_VARIABLE);
        let parent = rustix::process::getppid();
        let below_first = parent.is_some_and(rustix::process::Pid::is_init);
        let in_service = variable(INVOCATION_VARIABLE).is_some();
        if is_service(named.as_deref(), &own, in_service && below_first) {
            Self::Unit(SYSTEMCTL.into())
        } else {
            Self::Process(executable)
        }
    }

    /// Start the supervisor of the task `id`, which listens below `run_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if systemd does not know the unit, and
    /// another error if the supervisor cannot be started.
    pub(crate) async fn start(&self, run_dir: &Path, id: &TaskId) -> Result<()> {
        match self {
            Self::Unit(systemctl) => start_unit(systemctl, &unit(id)).await,
            Self::Process(executable) => start_process(executable, run_dir, id),
        }
    }

    /// What ends the task `id` by hand, whose supervisor has the process ID `supervisor`.
    pub(crate) fn by_hand(&self, id: &TaskId, supervisor: Option<u32>) -> String {
        match (self, supervisor) {
            (Self::Unit(_), _) => format!("sudo systemctl stop {}", unit(id)),
            (Self::Process(_), Some(process)) => format!("kill {process}"),
            (Self::Process(_), None) => format!("pkill -f 'kleya-noded.* {id}'"),
        }
    }
}

/// Whether systemd started this process, and not only one above it. An older one does not name
/// the process, and is then recognised by being its parent.
fn is_service(named: Option<&str>, own: &str, below_systemd: bool) -> bool {
    named.map_or(below_systemd, |named| named == own)
}

/// Start `unit`. A `restart` is what the sudo rule of a launched Node allows, and it starts a unit
/// that does not run.
async fn start_unit(systemctl: &Path, unit: &str) -> Result<()> {
    let mut show = Command::new(systemctl);
    show.args(["show", "--property=LoadState", "--value", "--", unit]);
    let (known, state) = said(show, false).await?;
    if known && state.trim() == "not-found" {
        return Err(invalid(NOT_INSTALLED));
    }
    let mut restart = if rustix::process::geteuid().is_root() {
        Command::new(systemctl)
    } else {
        let mut sudo = Command::new("sudo");
        sudo.args(["-n", "--"]).arg(systemctl);
        sudo
    };
    restart.args(["restart", "--", unit]);
    let (started, reason) = said(restart, true).await?;
    if started {
        return Ok(());
    }
    let reason = reason.lines().map(str::trim).find(|line| !line.is_empty());
    let reason = reason.unwrap_or("systemctl gave no reason");
    Err(failure(&format!("cannot start {unit}: {reason}")))
}

/// Run `command` to its end. Returns whether it succeeded, and the beginning of its stderr or
/// stdout.
async fn said(mut command: Command, stderr: bool) -> Result<(bool, String)> {
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(if stderr {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| failure(&format!("systemctl cannot be run: {}", error.kind())))?;
    let mut text = Vec::new();
    if let Some(stream) = child.stderr.take() {
        let mut stream = stream.take(UNIT_OUTPUT_BYTES_MAX);
        stream.read_to_end(&mut text).await?;
    } else if let Some(stream) = child.stdout.take() {
        let mut stream = stream.take(UNIT_OUTPUT_BYTES_MAX);
        stream.read_to_end(&mut text).await?;
    }
    let success = child.wait().await?.success();
    Ok((success, String::from_utf8_lossy(&text).into_owned()))
}

/// Start the supervisor from here. It leaves this session by itself, and gets nothing of the
/// environment of `kleya-noded` but the filter of the log.
fn start_process(executable: &Path, run_dir: &Path, id: &TaskId) -> Result<()> {
    let mut command = Command::new(executable);
    command
        .arg(TASK_COMMAND)
        .arg("--run-dir")
        .arg(run_dir)
        .arg(id.as_str())
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(filter) = std::env::var_os("RUST_LOG") {
        command.env("RUST_LOG", filter);
    }
    // Not killed when it is dropped. The runtime reaps it if it ends before this process.
    let started = command.spawn();
    let error = |e: std::io::Error| format!("the supervisor cannot be started: {}", e.kind());
    started.map(drop).map_err(|e| failure(&error(e)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_main_process_of_a_service_is_one() {
        for (named, below, expected) in [
            (Some("7"), false, true),
            (Some("7"), true, true),
            // A shell in a service has started it.
            (Some("6"), false, false),
            (Some("6"), true, false),
            (None, true, true),
            (None, false, false),
        ] {
            assert_eq!(is_service(named, "7", below), expected, "{named:?}");
        }
    }

    #[test]
    fn a_task_can_be_ended_by_hand() {
        let id = TaskId::new("3fa91c02").unwrap();
        let unit = TaskStarter::Unit(SYSTEMCTL.into());
        let stop = "sudo systemctl stop kleya-taskd@3fa91c02.service";
        assert_eq!(unit.by_hand(&id, Some(7)), stop);
        let process = TaskStarter::Process("kleya-noded".into());
        assert_eq!(process.by_hand(&id, Some(7)), "kill 7");
        assert!(process.by_hand(&id, None).contains("3fa91c02"));
    }
}

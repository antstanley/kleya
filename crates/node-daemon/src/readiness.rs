//! Pluggable Node readiness probes (`cloud-init`, `immediate`, `command`).

mod cloud_init;
mod ssh;

use node_core::NodeReadinessProbe;
use rustix::process::{kill_process_group, Pid, Signal};
use std::{io, os::unix::process::ExitStatusExt as _, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Maximum execution time for a custom `command` readiness probe (5 seconds).
pub const COMMAND_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Added to the number of a signal that ended a program, as shells do.
const SIGNAL_STATUS_BASE: i32 = 128;

/// Why a Node is not ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotReady {
    /// The first check that failed. It can quote a file of any content.
    pub reason: String,
    /// Whether the result cannot change without an operator.
    pub is_final: bool,
}

impl NotReady {
    /// A finding that can end by itself.
    fn yet(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            is_final: false,
        }
    }

    /// A finding that stays.
    fn for_good(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            is_final: true,
        }
    }
}

/// Evaluate a [`NodeReadinessProbe`].
///
/// # Errors
///
/// Returns the finding of the first check that failed if the Node is not ready.
pub async fn evaluate(probe: &NodeReadinessProbe) -> Result<(), NotReady> {
    match probe {
        NodeReadinessProbe::Immediate => Ok(()),
        NodeReadinessProbe::CloudInit => {
            cloud_init::check(Path::new(cloud_init::STATUS_FILE))?;
            ssh::SshCheck::default().run().await
        }
        NodeReadinessProbe::Command { argv } => check_command(argv.as_slice()).await,
    }
}

/// How a program ended that has [`COMMAND_PROBE_TIMEOUT`].
enum Ended {
    With(i32),
    TooLate,
    NotStarted(io::Error),
}

/// Kills a program and all that it has started, unless it ended by itself. Without this, each
/// question to a Node whose readiness command hangs in a shell would leave a process there.
struct ProbeGroup(Option<Pid>);

impl Drop for ProbeGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            // It fails if they have just ended.
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

/// Run a program without input or output, and kill it at the limit or if nobody waits any more.
async fn ended_in_time(command: &mut Command) -> Ended {
    let started = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(error) => return Ended::NotStarted(error),
    };
    let id = child.id().and_then(|id| i32::try_from(id).ok());
    // Dropped before `child`, so that the number still belongs to it.
    let mut group = ProbeGroup(id.and_then(Pid::from_raw));
    match tokio::time::timeout(COMMAND_PROBE_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => {
            group.0 = None;
            let signal = || SIGNAL_STATUS_BASE + status.signal().unwrap_or_default();
            Ended::With(status.code().unwrap_or_else(signal))
        }
        Ok(Err(error)) => Ended::NotStarted(error),
        Err(_) => Ended::TooLate,
    }
}

async fn check_command(argv: &[String]) -> Result<(), NotReady> {
    let Some((program, rest)) = argv.split_first() else {
        let why = "the readiness command cannot be started: it is empty";
        return Err(NotReady::yet(why));
    };
    let reason = match ended_in_time(Command::new(program).args(rest)).await {
        Ended::With(0) => return Ok(()),
        Ended::With(status) => format!("the readiness command ended with status {status}"),
        Ended::TooLate => format!(
            "the readiness command did not end within {} s",
            COMMAND_PROBE_TIMEOUT.as_secs()
        ),
        Ended::NotStarted(why) => format!("the readiness command cannot be started: {why}"),
    };
    Err(NotReady::yet(reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::RemoteArgv;

    async fn command(argv: &[&str]) -> Result<(), NotReady> {
        let argv = argv.iter().map(|arg| (*arg).to_owned()).collect();
        let argv = RemoteArgv::new(argv).unwrap();
        evaluate(&NodeReadinessProbe::Command { argv }).await
    }

    #[tokio::test]
    async fn immediate_and_command_probes_work() {
        assert_eq!(evaluate(&NodeReadinessProbe::Immediate).await, Ok(()));
        assert_eq!(command(&["/bin/sh", "-c", "exit 0"]).await, Ok(()));
        for (script, expected) in [
            ("exit 3", "the readiness command ended with status 3"),
            ("kill -9 $$", "the readiness command ended with status 137"),
        ] {
            let refused = command(&["/bin/sh", "-c", script]).await;
            assert_eq!(refused, Err(NotReady::yet(expected)));
        }
        let missing = command(&["/nonexistent/kleya-probe-bin"])
            .await
            .unwrap_err();
        let expected = "the readiness command cannot be started: No such file or directory";
        assert!(missing.reason.starts_with(expected), "{}", missing.reason);
        assert!(!missing.is_final);
    }

    #[tokio::test]
    async fn a_command_that_is_given_up_leaves_no_process() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let script = format!(
            "sleep 600 & echo $! > '{0}.new'; mv '{0}.new' '{0}'; wait",
            file.display()
        );
        let argv = ["/bin/sh", "-c", script.as_str()];
        let started = async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = command(&argv) => panic!("it ended"),
            () = started => {}
        }
        let id: i32 = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let id = Pid::from_raw(id).unwrap();
        // One that has ended and that nobody has reaped yet still has its number.
        let runs = || {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", id.as_raw_nonzero()));
            let is_zombie = stat.is_ok_and(|stat| stat.contains(") Z "));
            !is_zombie && rustix::process::test_kill_process(id).is_ok()
        };
        let begun = std::time::Instant::now();
        while runs() {
            assert!(begun.elapsed() < Duration::from_secs(10), "it still runs");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_command_that_does_not_end_is_no_reason_to_give_up() {
        let refused = command(&["/bin/sleep", "60"]).await;
        let expected = "the readiness command did not end within 5 s";
        assert_eq!(refused, Err(NotReady::yet(expected)));
    }
}

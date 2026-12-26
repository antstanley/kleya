//! Pluggable Node readiness probes (`cloud-init`, `immediate`, `command`).

mod cloud_init;
mod ssh;

use node_core::NodeReadinessProbe;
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

/// Run a program without input or output, and kill it at the limit.
async fn ended_in_time(command: &mut Command) -> Ended {
    let run = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(COMMAND_PROBE_TIMEOUT, run).await {
        Ok(Ok(status)) => {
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
    async fn a_command_that_does_not_end_is_no_reason_to_give_up() {
        let refused = command(&["/bin/sleep", "60"]).await;
        let expected = "the readiness command did not end within 5 s";
        assert_eq!(refused, Err(NotReady::yet(expected)));
    }
}

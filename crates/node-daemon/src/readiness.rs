//! Pluggable Node readiness probes (`cloud-init`, `immediate`, `command`).

use node_core::NodeReadinessProbe;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Maximum execution time for a custom `command` readiness probe (5 seconds).
pub const COMMAND_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const CHECK_SSH_SCRIPT: &str = "/usr/local/libexec/kleya-check-ssh";

/// Evaluate a [`NodeReadinessProbe`] and return whether the Node is ready.
pub async fn evaluate(probe: &NodeReadinessProbe) -> bool {
    match probe {
        NodeReadinessProbe::Immediate => true,
        NodeReadinessProbe::CloudInit => check_cloud_init_and_ssh().await,
        NodeReadinessProbe::Command { argv } => check_command(argv.as_slice()).await,
    }
}

async fn check_cloud_init_and_ssh() -> bool {
    let cloud_ok = tokio::time::timeout(
        COMMAND_PROBE_TIMEOUT,
        Command::new("cloud-init")
            .arg("status")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .is_ok_and(|res| res.is_ok_and(|s| s.success()));

    if !cloud_ok {
        return false;
    }

    if Path::new(CHECK_SSH_SCRIPT).exists() {
        return tokio::time::timeout(
            COMMAND_PROBE_TIMEOUT,
            Command::new(CHECK_SSH_SCRIPT)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .is_ok_and(|res| res.is_ok_and(|s| s.success()));
    }

    true
}

async fn check_command(argv: &[String]) -> bool {
    let Some((program, rest)) = argv.split_first() else {
        return false;
    };
    tokio::time::timeout(
        COMMAND_PROBE_TIMEOUT,
        Command::new(program)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .is_ok_and(|res| res.is_ok_and(|s| s.success()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::RemoteArgv;

    #[tokio::test]
    async fn immediate_and_command_probes_work() {
        assert!(evaluate(&NodeReadinessProbe::Immediate).await);

        let ok_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]).unwrap(),
        };
        assert!(evaluate(&ok_probe).await);

        let fail_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/bin/sh".into(), "-c".into(), "exit 1".into()]).unwrap(),
        };
        assert!(!evaluate(&fail_probe).await);

        let missing_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/nonexistent/kleya-probe-bin".into()]).unwrap(),
        };
        assert!(!evaluate(&missing_probe).await);
    }
}

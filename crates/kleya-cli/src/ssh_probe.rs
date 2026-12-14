//! TCP-level SSH readiness probe — connect to port 22 with backoff until the
//! deadline. Exhaustion returns `Error::SshNotReady`. See `.specs/06-launch-and-connect.md`.

use std::time::{Duration, Instant};

use kleya_core::limits::{
    SSH_PROBE_INTERVAL_SECONDS, SSH_PROBE_PORT, SSH_PROBE_TCP_TIMEOUT_MS, SSH_PROBE_TIMEOUT_SECONDS,
};
use kleya_core::model::instance::InstanceId;
use kleya_core::{Error, Result};

pub async fn probe_ssh_ready(
    endpoint: &str,
    instance: &InstanceId,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    const { assert!(SSH_PROBE_INTERVAL_SECONDS > 0, "ssh probe interval is 0") };
    assert!(!endpoint.is_empty(), "ssh probe endpoint empty");
    let timeout = Duration::from_secs(u64::from(SSH_PROBE_TIMEOUT_SECONDS));
    let interval = Duration::from_secs(u64::from(SSH_PROBE_INTERVAL_SECONDS));
    let tcp_timeout = Duration::from_millis(u64::from(SSH_PROBE_TCP_TIMEOUT_MS));
    let addr = format!("{endpoint}:{SSH_PROBE_PORT}");
    let start = Instant::now();
    loop {
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(u64::from(u32::MAX)));
        if elapsed >= timeout {
            return Err(Error::SshNotReady {
                instance: instance.clone(),
                elapsed_seconds: u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX),
            });
        }
        let probe = tokio::time::timeout(tcp_timeout, tokio::net::TcpStream::connect(&addr)).await;
        if matches!(probe, Ok(Ok(_))) {
            return Ok(());
        }
        if kleya_core::util::wait_or_cancel(interval, Some(cancel)).await {
            return Err(Error::Cancelled {
                instance: instance.clone(),
            });
        }
    }
}

/// Wait for bootstrap with a bounded child lifetime and cooperative cancellation.
pub async fn wait_cloud_init_cancellable(
    key_path: &std::path::Path,
    ssh_user: &str,
    endpoint: &str,
    instance: &InstanceId,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::Cancelled { instance: instance.clone() }),
        result = wait_cloud_init(key_path, ssh_user, endpoint) => result,
    }
}

pub async fn wait_cloud_init(
    key_path: &std::path::Path,
    ssh_user: &str,
    endpoint: &str,
) -> Result<()> {
    let mut child = tokio::process::Command::new("ssh");
    child
        .kill_on_drop(true)
        .env_remove("KLEYA_SESSION")
        .args([
            "-o",
            "ForwardAgent=no",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlPath=none",
        ])
        .arg("-i")
        .arg(key_path)
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg("ConnectTimeout=10")
        .arg(format!("{ssh_user}@{endpoint}"))
        .arg("cloud-init")
        .arg("status")
        .arg("--wait");
    wait_for_status(child.status()).await
}

async fn wait_for_status(
    status: impl std::future::Future<Output = std::io::Result<std::process::ExitStatus>>,
) -> Result<()> {
    let budget = Duration::from_secs(kleya_core::limits::CLOUD_INIT_TIMEOUT_SECONDS);
    let status =
        tokio::time::timeout(budget, status)
            .await
            .map_err(|_| Error::CloudInitFailed {
                status: format!("timed out after {} seconds", budget.as_secs()),
            })??;
    if !status.success() {
        return Err(Error::CloudInitFailed {
            status: status.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test(start_paused = true)]
    async fn stalled_bootstrap_times_out_at_the_budget() {
        let start = tokio::time::Instant::now();
        let result = wait_for_status(std::future::pending()).await;
        assert!(matches!(result, Err(Error::CloudInitFailed { .. })));
        assert_eq!(
            start.elapsed().as_secs(),
            kleya_core::limits::CLOUD_INIT_TIMEOUT_SECONDS
        );
    }

    #[tokio::test]
    async fn cancelled_bootstrap_does_not_start_ssh() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let id = InstanceId::new("i-cafe0001").unwrap();
        let result = wait_cloud_init_cancellable(
            std::path::Path::new("unused"),
            "test",
            "invalid",
            &id,
            &cancel,
        )
        .await;
        assert!(matches!(result, Err(Error::Cancelled { instance }) if instance == id));
    }

    #[tokio::test]
    async fn returns_cancelled_when_token_pre_cancelled() {
        let tok = CancellationToken::new();
        tok.cancel();
        let id = InstanceId::new("i-cafe0001").unwrap();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            probe_ssh_ready("no-such-host.invalid", &id, &tok),
        )
        .await
        .expect("test should not exceed 5s wall clock");
        match res {
            Err(Error::Cancelled { instance }) => assert_eq!(instance.as_str(), "i-cafe0001"),
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }
}

//! Programs that run before the start and after the end of a unit, such as `kleyad-restore`.

use super::{account::Account, log::Log};
use crate::push::within;
use kleya_core::limits::SUPERVISE_HOOK_SECONDS_MAX;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(SUPERVISE_HOOK_SECONDS_MAX);

/// Run `program` to its end as `account`. The error says why it did not succeed.
pub(super) async fn run(program: &str, account: &Account, log: &Log) -> Result<(), String> {
    let mut command = account.command(program);
    let (stdout, stderr) = log.streams().map_err(|e| format!("{program}: {e}"))?;
    command.stdout(stdout).stderr(stderr).kill_on_drop(true);
    let status = async { command.spawn()?.wait().await };
    match within(LIMIT, status).await {
        Some(Ok(status)) if status.success() => Ok(()),
        Some(Ok(status)) => Err(format!("{program} ended with {status}")),
        Some(Err(e)) => Err(format!("{program} cannot be started: {e}")),
        None => Err(format!(
            "{program} did not end within {} s",
            LIMIT.as_secs()
        )),
    }
}

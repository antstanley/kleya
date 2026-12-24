//! `kleya space exec`: run a command in a workspace for as long as this host may write to it.

use super::{map_space_ipc_error, parse_space_name, parse_ws_name, send_local_space_ipc};
use crate::output;
use kleya_core::{Error, Result};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use space_core::{
    limits::{EXEC_LEASE_POLL_SECONDS, EXEC_STOP_GRACE_SECONDS, IPC_VERSION_V1},
    model::{SpaceIpcRequest, SpaceIpcResponse, SpaceName, WorkspaceLeaseState, WorkspaceName},
};
use std::{collections::BTreeMap, io, process::ExitStatus, time::Duration};
use tokio::process::{Child, Command};

const LEASE_POLL: Duration = Duration::from_secs(EXEC_LEASE_POLL_SECONDS);
const STOP_GRACE: Duration = Duration::from_secs(EXEC_STOP_GRACE_SECONDS);

/// Workspace in which a command runs.
struct Target {
    space: SpaceName,
    workspace: WorkspaceName,
}

/// Why the command may not go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    Paused,
    Fenced,
}

impl Lost {
    const fn reason(self) -> &'static str {
        match self {
            Self::Paused => {
                "its lease could not be checked for as long as strict mode allows; its edits stay \
                 on this host, and it can be written to again once the bucket is reached"
            }
            Self::Fenced => {
                "another host has taken it; edits that are not in the bucket go to \
                 ws/.quarantine/ of the mount"
            }
        }
    }
}

/// Dispatch `kleya space exec NAME --ws WS -- COMMAND...`.
///
/// Exits with the status of the command, or fails with `LeaseFenced` after stopping it.
pub(super) async fn run_space_exec(name: &str, ws: &str, command: &[String]) -> Result<i32> {
    let target = Target {
        space: parse_space_name(name)?,
        workspace: parse_ws_name(ws)?,
    };
    let (program, args) = command.split_first().ok_or_else(|| Error::ConfigInvalid {
        reason: "exec requires a command".into(),
    })?;
    let env = target.exec_env().await?;
    if let Some(lost) = target.lost().await {
        return Err(target.refusal(lost, "not started"));
    }
    let mut child = Command::new(program).args(args).envs(env).spawn()?;
    // `biased`, so that a command which has ended by itself is never reported as stopped.
    let lost = tokio::select! {
        biased;
        status = child.wait() => return Ok(exit_code(status?)),
        lost = target.wait_until_lost() => lost,
    };
    output::hint(format_args!(
        "stopping the command, because workspace '{}' of space '{}' is {}",
        target.workspace,
        target.space,
        match lost {
            Lost::Paused => "paused",
            Lost::Fenced => "fenced",
        }
    ));
    stop(&mut child).await?;
    Err(target.refusal(lost, "stopped"))
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// End the command, which gets some time to do so itself.
///
/// Only the command itself is signaled. Moving it to a process group of its own would take the
/// terminal from it.
async fn stop(child: &mut Child) -> Result<()> {
    let Some(pid) = child.id() else {
        return Ok(());
    };
    let pid = Pid::from_raw(i32::try_from(pid).map_err(io::Error::other)?);
    // It is not waited for yet, so the number still belongs to it.
    kill(pid, Signal::SIGTERM).map_err(io::Error::from)?;
    if let Ok(ended) = tokio::time::timeout(STOP_GRACE, child.wait()).await {
        ended?;
        return Ok(());
    }
    child.kill().await?;
    Ok(())
}

impl Target {
    async fn exec_env(&self) -> Result<BTreeMap<String, String>> {
        let request = SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: self.workspace.clone(),
        };
        match send_local_space_ipc(self.space.as_str(), &request).await? {
            SpaceIpcResponse::ExecEnv { env } => Ok(env),
            SpaceIpcResponse::Error { code, reason } => {
                let (space, workspace) = (self.space.as_str(), self.workspace.as_str());
                Err(map_space_ipc_error(code, space, Some(workspace), reason))
            }
            _ => Err(Error::Io(io::Error::other("unexpected ExecEnv reply"))),
        }
    }

    /// Whether the command may not go on. A daemon that does not answer is no reason: it may be
    /// restarting, and still hold the lease afterwards.
    async fn lost(&self) -> Option<Lost> {
        let request = SpaceIpcRequest::WsLease {
            ipc_version: IPC_VERSION_V1,
            workspace: self.workspace.clone(),
        };
        let answer = send_local_space_ipc(self.space.as_str(), &request).await;
        match answer {
            Ok(SpaceIpcResponse::WsLease { state }) => match state {
                WorkspaceLeaseState::Paused => Some(Lost::Paused),
                WorkspaceLeaseState::Fenced => Some(Lost::Fenced),
                WorkspaceLeaseState::Held | WorkspaceLeaseState::Absent => None,
            },
            _ => None,
        }
    }

    async fn wait_until_lost(&self) -> Lost {
        loop {
            tokio::time::sleep(LEASE_POLL).await;
            if let Some(lost) = self.lost().await {
                return lost;
            }
        }
    }

    fn refusal(&self, lost: Lost, outcome: &str) -> Error {
        Error::LeaseFenced {
            space: self.space.to_string(),
            workspace: self.workspace.to_string(),
            reason: format!("the command was {outcome}: {}", lost.reason()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt as _, process::Stdio};
    use tokio::{
        io::{AsyncBufReadExt as _, BufReader},
        time::Instant,
    };

    /// The clock stands still until nothing else is to be done, so the grace takes no time.
    #[tokio::test(start_paused = true)]
    async fn a_program_that_ignores_the_signal_is_killed_after_the_grace() {
        let script = "trap '' TERM; echo runs; while :; do sleep 0.05; done";
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(line, "runs\n");

        let asked = Instant::now();
        stop(&mut child).await.unwrap();
        assert!(asked.elapsed() >= STOP_GRACE);
        let ended = child.wait().await.unwrap();
        assert_eq!(ended.signal(), Some(Signal::SIGKILL as i32));
        // One that has ended already is no failure.
        stop(&mut child).await.unwrap();
    }
}

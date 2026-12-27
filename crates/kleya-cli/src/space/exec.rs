//! `kleya space exec`: run a command in a workspace for as long as this host may write to it.

use super::{
    ask_local_space, author, enter, map_space_ipc_error, parse_space_name, parse_ws_name,
    send_local_space_ipc, sign_commit, start::is_absent,
};
use crate::caller::Kleya;
use crate::output;
use kleya_core::{secrets::other_logins, Error, Result};
use kleya_ipc::hide_memory;
use nix::{
    sys::{
        signal::{kill, SigSet, SigmaskHow, Signal},
        termios::{tcgetattr, tcsetattr, SetArg, Termios},
    },
    unistd::{getpgrp, tcgetpgrp, tcsetpgrp, Pid},
};
use space_core::{
    limits::{EXEC_LEASE_POLL_SECONDS, EXEC_STOP_GRACE_SECONDS, IPC_VERSION_V1},
    model::{
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName, WorkspaceLeaseState,
        WorkspaceName,
    },
};
use std::{
    collections::BTreeMap, io, os::unix::process::CommandExt as _, path::PathBuf,
    process::ExitStatus, time::Duration,
};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

const LEASE_POLL: Duration = Duration::from_secs(EXEC_LEASE_POLL_SECONDS);
const STOP_GRACE: Duration = Duration::from_secs(EXEC_STOP_GRACE_SECONDS);

/// How a `kleya-spaced` from before `sign_program` begins its answer to `exec-env`.
///
/// `kleya update` leaves the daemon of a mounted Space running, so this is what follows one.
const OLD_DAEMON_REFUSAL: &str = "invalid SpaceIpcRequest JSON: unknown field `sign_program`";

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
                "another host has taken it; edits that are not in the bucket go to quarantine, or \
                 stay in the files of a local copy"
            }
        }
    }
}

/// The terminal as it was before the command, which cannot restore it itself if it is killed.
pub(super) struct Terminal(Termios);

impl Terminal {
    /// `None` without a terminal, or in the background of its shell, which then uses it itself.
    pub(super) fn read() -> Option<Self> {
        let stdin = io::stdin();
        let modes = tcgetattr(&stdin).ok()?;
        // A terminal that does not control this session has no foreground.
        let others = tcgetpgrp(&stdin).is_ok_and(|foreground| foreground != getpgrp());
        (!others).then_some(Self(modes))
    }

    pub(super) fn restore(&self) {
        let stdin = io::stdin();
        // The command may have made another group the foreground, and changing a terminal from the
        // background stops the program that does it.
        let mut stops = SigSet::empty();
        stops.add(Signal::SIGTTOU);
        let blocked = stops.thread_swap_mask(SigmaskHow::SIG_BLOCK);
        let _ = tcsetpgrp(&stdin, getpgrp());
        let _ = tcsetattr(&stdin, SetArg::TCSANOW, &self.0);
        if let Ok(before) = blocked {
            let _ = before.thread_set_mask();
        }
    }
}

/// Dispatch `kleya space exec NAME --ws WS [--no-watch] [-- COMMAND...]`.
///
/// Exits with the status of the command, or fails with `LeaseFenced` after stopping it. Without
/// `is_watched`, this process becomes the command. `own_variables` of this process win over those
/// of the Space.
pub(super) async fn run_space_exec(
    (name, ws): (&str, &str),
    own_variables: &[String],
    command: &[String],
    is_watched: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let target = Target {
        space: parse_space_name(name)?,
        workspace: parse_ws_name(ws)?,
    };
    // Credentials of the program pass through this process. The limit that other commands set would
    // also hold for the program, and this ends when it is started.
    hide_memory()?;
    let command = target.command(own_variables, command, cancel).await?;
    let lost = tokio::select! {
        biased;
        lost = target.lost() => lost,
        () = cancel.cancelled() => return Err(Error::UserAborted),
    };
    if let Some(lost) = lost {
        return Err(target.refusal(lost, "not started"));
    }
    if is_watched {
        return target.watch(command).await;
    }
    // Whoever started this process so signals the program itself, and sees how it ended.
    Err(Error::Io(command.into_std().exec()))
}

/// What has become of a command. One that runs as another user cannot always be stopped, and that
/// its workspace is lost is still what counts.
fn outcome(stopped: io::Result<()>) -> String {
    match stopped {
        Ok(()) => "stopped".to_owned(),
        Err(err) => format!("not stopped and may still run ({err})"),
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// End the command, which gets some time to do so itself.
///
/// Only the command itself is signaled. Moving it to a process group of its own would take the
/// terminal from it.
async fn stop(child: &mut Child) -> io::Result<()> {
    let Some(pid) = child.id() else {
        return Ok(());
    };
    let pid = Pid::from_raw(i32::try_from(pid).map_err(io::Error::other)?);
    // It is not waited for yet, so the number still belongs to it.
    kill(pid, Signal::SIGTERM)?;
    if let Ok(ended) = tokio::time::timeout(STOP_GRACE, child.wait()).await {
        ended?;
        return Ok(());
    }
    child.kill().await
}

impl Target {
    /// The process for `argv`, with the environment of the workspace and in its directory.
    async fn command(
        &self,
        own: &[String],
        asked: &[String],
        cancel: &CancellationToken,
    ) -> Result<Command> {
        let (mut env, mountpoint) = self.exec_env(cancel).await?;
        let Some(mountpoint) = mountpoint else {
            return Err(enter::not_mounted(&self.space, &self.workspace));
        };
        let current = std::env::current_dir().ok();
        let dir = enter::start_dir(&mountpoint, &self.space, &self.workspace, current)?;
        if let Some(hint) = author::invented_hint(&env, &self.space, &self.workspace) {
            output::hint(hint);
        }
        enter::keep_own(&mut env, own, |name| std::env::var(name).ok())?;
        let shell = if asked.is_empty() {
            enter::login_shell()
        } else {
            Vec::new()
        };
        // One of them is empty.
        let mut words = asked.iter().chain(&shell);
        let program = words.next().ok_or_else(|| Error::ConfigInvalid {
            reason: "exec requires a command".into(),
        })?;
        let mut command = Command::new(program);
        for name in other_logins(&env) {
            command.env_remove(name);
        }
        command.args(words).envs(env);
        command.current_dir(&dir).env("PWD", &dir);
        Ok(command)
    }

    /// Run `command`, and stop it if this host loses the workspace.
    async fn watch(&self, mut command: Command) -> Result<i32> {
        let terminal = Terminal::read();
        let mut child = command.spawn()?;
        // `biased`, so that a command which has ended by itself is never reported as stopped.
        let lost = tokio::select! {
            biased;
            status = child.wait() => return Ok(exit_code(status?)),
            lost = self.wait_until_lost() => lost,
        };
        output::hint(format_args!(
            "stopping the command, because workspace '{}' of space '{}' is {}",
            self.workspace,
            self.space,
            match lost {
                Lost::Paused => "paused",
                Lost::Fenced => "fenced",
            }
        ));
        let stopped = stop(&mut child).await;
        if let Some(terminal) = terminal {
            terminal.restore();
        }
        Err(self.refusal(lost, &outcome(stopped)))
    }

    /// The variables for a program, and where the Space is mounted, if it is.
    async fn exec_env(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(BTreeMap<String, String>, Option<PathBuf>)> {
        let request = SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: self.workspace.clone(),
            sign_program: sign_commit::program()?,
            host_files: false,
        };
        let not_mounted = || enter::not_mounted(&self.space, &self.workspace);
        let answer = match ask_local_space(&self.space, &request, cancel).await {
            // No daemon runs for the Space.
            Err(Error::Io(err)) if is_absent(&err) => return Err(not_mounted()),
            answer => answer?,
        };
        match answer {
            SpaceIpcResponse::ExecEnv {
                env, mountpoint, ..
            } => Ok((env, mountpoint.map(PathBuf::from))),
            // The daemon runs, and has not been given the Space.
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::NotFound,
                ..
            } => Err(not_mounted()),
            SpaceIpcResponse::Error { reason, .. } if reason.starts_with(OLD_DAEMON_REFUSAL) => {
                Err(self.old_daemon())
            }
            SpaceIpcResponse::Error { code, reason } => {
                let (space, workspace) = (self.space.as_str(), self.workspace.as_str());
                Err(map_space_ipc_error(code, space, Some(workspace), reason))
            }
            _ => Err(Error::Io(io::Error::other("unexpected ExecEnv reply"))),
        }
    }

    fn old_daemon(&self) -> Error {
        let space = &self.space;
        Error::ConfigInvalid {
            reason: format!(
                "the kleya-spaced that serves space '{space}' is older than this kleya; run \
                 `{Kleya} space unmount {space}` and mount the space again"
            ),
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

    #[test]
    fn a_command_that_cannot_be_stopped_still_ends_with_the_loss_of_the_lease() {
        let target = Target {
            space: SpaceName::new("demo").unwrap(),
            workspace: WorkspaceName::new("main").unwrap(),
        };
        for (stopped, told) in [
            (Ok(()), "the command was stopped: "),
            (
                Err(io::ErrorKind::PermissionDenied.into()),
                "the command was not stopped and may still run (permission denied): ",
            ),
        ] {
            let refusal = target.refusal(Lost::Fenced, &outcome(stopped));
            assert!(matches!(&refusal, Error::LeaseFenced { reason, .. }
                if reason.starts_with(told)));
        }
    }
}

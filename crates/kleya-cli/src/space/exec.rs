//! `kleya space exec`: run a command in a workspace for as long as this host may write to it.

use super::{
    author, enter, host_env, jj_config, map_space_ipc_error, parse_space_name, parse_ws_name,
    send_local_space_ipc, sign_commit, start::is_absent,
};
use crate::{caller::Kleya, exit_code, interrupt, output};
use kleya_core::{secrets::other_logins, Error, Result};
use kleya_ipc::hide_memory;
use nix::{
    sys::{
        signal::{kill, SigSet, SigmaskHow, Signal},
        termios::{tcgetattr, tcsetattr, SetArg, Termios},
    },
    unistd::{getpgrp, getsid, tcgetpgrp, tcsetpgrp, Pid},
};
use space_core::{
    limits::{
        EXEC_LEASE_POLL_SECONDS, EXEC_STOP_GRACE_SECONDS, EXEC_STUCK_LOOK_SECONDS, IPC_VERSION_V1,
    },
    model::{
        HostFilesPlace, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName,
        WorkspaceLeaseState, WorkspaceName,
    },
};
use std::{
    collections::BTreeMap, io, os::unix::process::CommandExt as _, path::PathBuf, time::Duration,
};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

mod stuck;

const LEASE_POLL: Duration = Duration::from_secs(EXEC_LEASE_POLL_SECONDS);
/// Checks of the lease from one look for a build that waits for itself to the next.
const POLLS_PER_LOOK: u64 = EXEC_STUCK_LOOK_SECONDS / EXEC_LEASE_POLL_SECONDS;
const STOP_GRACE: Duration = Duration::from_secs(EXEC_STOP_GRACE_SECONDS);

/// How a `kleya-spaced` from before `sign_program` begins its answer to `exec-env`.
///
/// `kleya update` leaves the daemon of a mounted Space running, so this is what follows one.
const OLD_DAEMON_REFUSAL: &str = "invalid SpaceIpcRequest JSON: unknown field `sign_program`";
/// How one from before `host_files` does.
const NO_HOST_FILES_REFUSAL: &str = "invalid SpaceIpcRequest JSON: unknown field `host_files`";

/// Workspace in which a command runs.
struct Target {
    space: SpaceName,
    workspace: WorkspaceName,
    /// Whether tools keep their files outside the mount.
    has_host_files: bool,
}

/// The answer of the daemon to `exec-env`.
struct Environment {
    variables: BTreeMap<String, String>,
    mountpoint: Option<PathBuf>,
    host_files: Option<HostFilesPlace>,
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
pub(crate) struct Terminal(Termios);

impl Terminal {
    /// `None` without a terminal, or in the background of its shell, which then uses it itself.
    pub(crate) fn read() -> Option<Self> {
        let stdin = io::stdin();
        let modes = tcgetattr(&stdin).ok()?;
        // A terminal that does not control this session has no foreground.
        let others = tcgetpgrp(&stdin).is_ok_and(|foreground| foreground != getpgrp());
        (!others).then_some(Self(modes))
    }

    /// Does nothing if the shell has the terminal again, because the command went on in the
    /// background. It would take the terminal away from the shell, which would then be stopped.
    pub(crate) fn restore(&self) {
        let stdin = io::stdin();
        let front = tcgetpgrp(&stdin).ok();
        let is_shell = front.is_some() && front == getsid(None).ok();
        if is_shell && front != Some(getpgrp()) {
            return;
        }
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

/// Dispatch `kleya space exec NAME --ws WS [--no-watch] [--no-host-files] [-- COMMAND...]`.
///
/// Exits with the status of the command, or fails with `LeaseFenced` after stopping it. Without
/// `is_watched`, this process becomes the command. `own_variables` of this process win over those
/// of the Space.
pub(super) async fn run_space_exec(
    (name, ws): (&str, &str),
    own_variables: &[String],
    command: &[String],
    (is_watched, has_host_files): (bool, bool),
    cancel: &CancellationToken,
) -> Result<i32> {
    let target = Target {
        space: parse_space_name(name)?,
        workspace: parse_ws_name(ws)?,
        has_host_files,
    };
    // Credentials of the program pass through this process. The limit that other commands set would
    // also hold for the program, and this ends when it is started.
    hide_memory()?;
    let ready = async {
        let ready = target.command(own_variables, command).await?;
        match target.lost().await {
            Some(lost) => Err(target.refusal(lost, "not started")),
            None => Ok(ready),
        }
    };
    // Once the program runs, an interrupt is a matter between it and the terminal.
    let (command, builds) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        ready = ready => ready?,
    };
    if is_watched {
        interrupt::leave_to_program();
        return target.watch(command, builds).await;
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
    /// The process for `argv`, with the environment of the workspace and in its directory, and
    /// where Cargo keeps its build files if that is outside the mount.
    async fn command(
        &self,
        own: &[String],
        asked: &[String],
    ) -> Result<(Command, Option<PathBuf>)> {
        let Environment {
            variables: mut env,
            mountpoint,
            host_files,
        } = self.exec_env().await?;
        let Some(mountpoint) = mountpoint else {
            return Err(enter::not_mounted(&self.space, &self.workspace));
        };
        let current = std::env::current_dir().ok();
        let dir = enter::start_dir(&mountpoint, &self.space, &self.workspace, current)?;
        let of_process = |name: &str| std::env::var(name).ok();
        enter::keep_own(&mut env, own, of_process)?;
        let of_program = |name: &str| env.get(name).cloned().or_else(|| of_process(name));
        if let Some(hint) = author::invented_hint(of_program, &self.space, &self.workspace) {
            output::hint(hint);
        }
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
        command.args(words).envs(&env);
        let site = host_env::Site {
            space: &self.space,
            workspace: &self.workspace,
            mountpoint: &mountpoint,
            start: &dir,
        };
        let edits = host_env::prepare(host_files, &site, &env).await;
        let builds = host_env::cargo_builds(&edits);
        for (name, value) in edits {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command.current_dir(&dir).env("PWD", &dir);
        jj_config::set(&mut command, &env, (&self.space, &self.workspace)).await;
        Ok((command, builds))
    }

    /// Run `command`, and stop it if this host loses the workspace. `builds` is where Cargo has its
    /// build files if that is outside the mount.
    async fn watch(&self, mut command: Command, builds: Option<PathBuf>) -> Result<i32> {
        let terminal = Terminal::read();
        let mut child = command.spawn()?;
        let builds = builds.zip(child.id());
        let builds = builds.map(|(builds, program)| stuck::Watch::new(builds, program));
        // `biased`, so that a command which has ended by itself is never reported as stopped.
        let lost = tokio::select! {
            biased;
            status = child.wait() => return Ok(exit_code::of_program(status?)),
            lost = self.wait_until_lost(builds) => lost,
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
    async fn exec_env(&self) -> Result<Environment> {
        let mut answer = self.ask_exec_env(self.has_host_files).await?;
        let is_old = matches!(&answer, SpaceIpcResponse::Error { reason, .. }
            if reason.starts_with(NO_HOST_FILES_REFUSAL));
        if is_old {
            output::hint(format_args!(
                "packages and build files go into the mount, because the kleya-spaced that serves \
                 space '{space}' is older than this kleya; to change that, run \
                 `{Kleya} space unmount {space}` and mount the space again",
                space = self.space
            ));
            answer = self.ask_exec_env(false).await?;
        }
        match answer {
            SpaceIpcResponse::ExecEnv {
                env,
                mountpoint,
                host_files,
            } => Ok(Environment {
                variables: env,
                mountpoint: mountpoint.map(PathBuf::from),
                host_files,
            }),
            // The daemon runs, and has not been given the Space.
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::NotFound,
                ..
            } => Err(enter::not_mounted(&self.space, &self.workspace)),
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

    async fn ask_exec_env(&self, host_files: bool) -> Result<SpaceIpcResponse> {
        let request = SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: self.workspace.clone(),
            sign_program: sign_commit::program()?,
            host_files,
        };
        match send_local_space_ipc(self.space.as_str(), &request).await {
            // No daemon runs for the Space.
            Err(Error::Io(err)) if is_absent(&err) => {
                Err(enter::not_mounted(&self.space, &self.workspace))
            }
            answer => answer,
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

    /// Also tells of a build that waits for itself, which takes one more file to read.
    async fn wait_until_lost(&self, mut builds: Option<stuck::Watch>) -> Lost {
        let mut polls = 0_u64;
        loop {
            tokio::time::sleep(LEASE_POLL).await;
            polls = polls.wrapping_add(1);
            if let Some(lost) = self.lost().await {
                return lost;
            }
            let is_due = polls.is_multiple_of(POLLS_PER_LOOK);
            if let Some(told) = builds
                .as_mut()
                .filter(|_| is_due)
                .and_then(stuck::Watch::look)
            {
                output::hint(told);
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
            has_host_files: true,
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

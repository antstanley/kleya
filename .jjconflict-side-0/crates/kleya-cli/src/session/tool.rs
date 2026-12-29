//! Private, bounded subprocess transport. No shell interpolation or error output.
use super::{invalid, io, Result};
use crate::interrupt::until_interrupt;
use rustix::process::{kill_process_group, Pid, Signal};
use std::{
    future::Future,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

pub(super) const LIMIT: u64 = 128 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

// Attachment is synchronous and can run inside the CLI current-thread runtime.
// Keep SDK and pipe deadlines independent of the caller's executor, and so the end at an interrupt.
pub(super) fn run<T: Send>(future: impl Future<Output = Result<T>> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                // RUST_LOG may enable verbose SDK traces. Only our redacted
                // diagnostics should escape the isolated provider worker.
                let _guard = tracing::dispatcher::set_default(&tracing::Dispatch::none());
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| io("provider runtime"))?;
                runtime.block_on(async {
                    let future = until_interrupt(future);
                    tokio::time::timeout(TIMEOUT + Duration::from_secs(2), future)
                        .await
                        .map_err(|_| io("session provider timed out"))?
                })
            })
            .join()
            .map_err(|_| io("session provider worker failed"))?
    })
}

pub(super) fn local(program: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args).env_clear();
    for key in [
        "HOME",
        "PATH",
        "USER",
        "TMPDIR",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "SSH_AUTH_SOCK",
        "GH_CONFIG_DIR",
        "CLOUDSDK_CONFIG",
        "AZURE_CONFIG_DIR",
        "WSL_INTEROP",
        "WSL_DISTRO_NAME",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
        .env("NO_COLOR", "1");
    cmd
}

pub(super) fn capture(command: Command, input: &[u8]) -> Result<Vec<u8>> {
    run(exchange(command, input, TIMEOUT, false))
}

pub(super) fn bridge_capture(command: Command, input: &[u8]) -> Result<Vec<u8>> {
    run(exchange(command, input, TIMEOUT, true))
}

/// Ends a helper with all its descendants, unless it has succeeded. Also if nobody waits for it
/// any more.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

async fn exchange(
    command: Command,
    input: &[u8],
    timeout: Duration,
    bridge: bool,
) -> Result<Vec<u8>> {
    let failure = || io("session helper transport failed");
    let mut child = tokio::process::Command::from(command)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| io("cannot start session helper"))?;
    let id = child.id().and_then(|id| i32::try_from(id).ok());
    let mut group = Group(id.and_then(Pid::from_raw));
    let mut stdout = child.stdout.take().ok_or_else(failure)?.take(LIMIT + 1);
    let result = tokio::time::timeout(timeout, async {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input).await.map_err(|_| failure())?;
        }
        let mut data = Vec::new();
        stdout.read_to_end(&mut data).await.map_err(|_| failure())?;
        if data.len() as u64 > LIMIT {
            return Err(io("oversized provider output"));
        }
        let status = child.wait().await.map_err(|_| failure())?;
        if bridge && status.code() == Some(74) {
            return Err(failure());
        }
        if !status.success() {
            return Err(invalid("session authorization unavailable"));
        }
        Ok(data)
    })
    .await
    .unwrap_or_else(|_| Err(io("session helper timed out")));
    if result.is_ok() {
        group.0 = None;
    } else {
        drop(group);
        let _ = child.kill().await;
    }
    result
}

pub(super) fn text(cmd: Command) -> Result<String> {
    String::from_utf8(capture(cmd, &[])?)
        .map(|mut s| {
            if s.ends_with('\n') {
                s.pop();
            }
            s
        })
        .map_err(|_| invalid("invalid provider response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounds_output_and_descendant_lifetime() {
        for script in ["yes x", "sleep 60 & wait"] {
            let result = exchange(
                local("sh", &["-c", script]),
                &[],
                Duration::from_millis(250),
                false,
            )
            .await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn bridge_transport_status_is_distinct_from_refusal() {
        let cmd = || local("sh", &["-c", "exit 74"]);
        assert!(matches!(
            bridge_capture(cmd(), &[]),
            Err(super::super::Error::Io(_))
        ));
        assert!(matches!(
            capture(cmd(), &[]),
            Err(super::super::Error::ConfigInvalid { .. })
        ));
    }
}

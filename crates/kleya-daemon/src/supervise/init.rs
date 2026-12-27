//! Process 1 of a container.
//!
//! The kernel gives process 1 every process whose parent has ended, and ignores signals for it
//! that it does not handle. Here it does only these two things: it collects the status of what has
//! ended, and passes a stop signal on to the supervisor, which is its child. Collecting in the
//! supervisor itself could take the status of a unit away from it.

use super::{refuse, StopSignals};
use kleya_core::Result;
use rustix::process::{kill_process, wait, Pid, Signal, WaitOptions, WaitStatus};
use std::process::Command;
use tokio::signal::unix::{signal, SignalKind};

/// Added to the number of a signal that ended a program, as shells do.
const SIGNAL_STATUS_BASE: i32 = 128;

/// Run this program again as a child with the same arguments, and return its exit status when it
/// has ended. The kernel then ends every process that is left in the container.
pub async fn run_as_init() -> Result<u8> {
    let mut stop = StopSignals::take()?;
    let mut ended = signal(SignalKind::child())?;
    let program = std::env::current_exe()?;
    let child = Command::new(program)
        .args(std::env::args_os().skip(1))
        .spawn()
        .map_err(|e| refuse(format!("cannot start the supervisor: {e}")))?;
    let supervisor = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let supervisor = supervisor.ok_or_else(|| refuse("the supervisor has no process ID"))?;
    loop {
        tokio::select! {
            () = stop.recv() => {
                if let Err(error) = kill_process(supervisor, Signal::TERM) {
                    tracing::error!("cannot pass a signal on to the supervisor: {error}");
                }
            }
            _ = ended.recv() => {
                if let Some(status) = collect(supervisor) {
                    return Ok(exit_code(status));
                }
            }
        }
    }
}

/// Collect every process that has ended, of any process group. Returns the status of `supervisor`
/// if it is one of them.
fn collect(supervisor: Pid) -> Option<WaitStatus> {
    let mut found = None;
    while let Ok(Some((process, status))) = wait(WaitOptions::NOHANG) {
        if process == supervisor {
            found = Some(status);
        }
    }
    found
}

fn exit_code(status: WaitStatus) -> u8 {
    let signal = status.terminating_signal().unwrap_or_default();
    let code = status.exit_status().unwrap_or(SIGNAL_STATUS_BASE + signal);
    u8::try_from(code).unwrap_or(u8::MAX)
}

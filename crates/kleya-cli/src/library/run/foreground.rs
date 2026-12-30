//! Runs a harness in the place of `kleya`: with its terminal, its signals and its status.

use crate::{exit_code, interrupt, space::Terminal};
use kleya_core::{Error, Result};
use nix::{
    sys::signal::{kill, Signal},
    unistd::{getpgrp, tcgetpgrp, Pid},
};
use rustix::process::{waitid, WaitId, WaitIdOptions};
use std::{fs::File, future::poll_fn, io, task::Poll, time::Duration};
use tokio::{
    process::{Child, Command},
    signal::unix::{signal, SignalKind},
};

/// Signals that somebody sends to `kleya` and means for the harness.
const PASSED_ON: [Signal; 6] = [
    Signal::SIGHUP,
    Signal::SIGINT,
    Signal::SIGQUIT,
    Signal::SIGTERM,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
];

/// After the shell continues a job, its processes go on one after another. This is how long the
/// harness may take.
const CONTINUE_WAIT: Duration = Duration::from_millis(50);

/// The signals that `status`, which is `/proc/self/status`, says are ignored, one bit for each.
fn ignored_in(status: &str) -> u64 {
    let mut lines = status.lines();
    let mask = lines.find_map(|line| line.strip_prefix("SigIgn:"));
    let mask = mask.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
    mask.unwrap_or(0)
}

/// Whether whoever started this process has it ignore `kind`, as `nohup` does. Only Linux says so.
fn is_ignored(kind: Signal, ignored: u64) -> bool {
    ignored >> (kind as i32 - 1) & 1 == 1
}

struct Signals(Vec<(Signal, tokio::signal::unix::Signal)>);

impl Signals {
    /// Catch each of them from now on. One that is ignored stays so, and the harness inherits that.
    fn catch() -> io::Result<Self> {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let ignored = ignored_in(&status);
        let all = PASSED_ON.iter().filter(|kind| !is_ignored(**kind, ignored));
        let all = all.map(|kind| Ok((*kind, signal(SignalKind::from_raw(*kind as i32))?)));
        all.collect::<io::Result<_>>().map(Self)
    }

    async fn next(&mut self) -> Signal {
        poll_fn(|context| {
            for (kind, stream) in &mut self.0 {
                if let Poll::Ready(Some(())) = stream.poll_recv(context) {
                    return Poll::Ready(*kind);
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// Whether the keys of a terminal send their signals to this process, and so to the harness too.
fn is_in_foreground() -> bool {
    let terminal = File::open("/dev/tty");
    terminal.is_ok_and(|terminal| tcgetpgrp(&terminal).is_ok_and(|group| group == getpgrp()))
}

/// Give `kind` to the harness, unless the terminal has done that. A second Ctrl-C ends some of
/// them.
fn pass_on(kind: Signal, child: &Child) {
    let is_key = matches!(kind, Signal::SIGINT | Signal::SIGQUIT);
    if is_key && is_in_foreground() {
        return;
    }
    send(kind, child);
}

fn send(kind: Signal, child: &Child) {
    // It is not waited for yet, so the number still belongs to it.
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    if let Some(pid) = pid {
        if let Err(error) = kill(Pid::from_raw(pid), kind) {
            tracing::warn!(%error, "the harness did not get {kind}");
        }
    }
}

fn is_stopped(child: &Child) -> bool {
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    let pid = pid.and_then(rustix::process::Pid::from_raw);
    // Only looks, and never at an end, which `Child` has to see.
    let options = WaitIdOptions::STOPPED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    pid.is_some_and(|pid| matches!(waitid(WaitId::Pid(pid), options), Ok(Some(_))))
}

/// If the harness has stopped only itself, stop this process too. The shell waits for this one, and
/// would otherwise not give the terminal back. Go on with the harness when the shell says so.
async fn stop_with(child: &Child) {
    if !is_stopped(child) || !is_in_foreground() {
        return;
    }
    tokio::time::sleep(CONTINUE_WAIT).await;
    if !is_stopped(child) {
        return;
    }
    if let Err(error) = kill(Pid::this(), Signal::SIGSTOP) {
        tracing::warn!(%error, "kleya cannot stop with the harness");
        return;
    }
    send(Signal::SIGCONT, child);
}

/// Run `command` to its end, and return its status as a shell does.
pub(super) async fn run(mut command: Command) -> Result<i32> {
    let mut signals = Signals::catch()?;
    let mut changed = signal(SignalKind::child())?;
    interrupt::leave_to_program();
    let terminal = Terminal::read();
    let mut child = command.spawn().map_err(|error| {
        let name = command.as_std().get_program().display();
        Error::Io(io::Error::new(
            error.kind(),
            format!("{name} cannot be started: {error}"),
        ))
    })?;
    // It can have credentials for the harness, which this process needs no more.
    drop(command);
    let ended = loop {
        tokio::select! {
            biased;
            ended = child.wait() => break ended?,
            kind = signals.next() => pass_on(kind, &child),
            _ = changed.recv() => stop_with(&child).await,
        }
    };
    if let Some(terminal) = terminal.filter(|_| ended.code().is_none()) {
        // It could not do that itself.
        terminal.restore();
    }
    Ok(exit_code::of_program(ended))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ignored_signal_is_one_bit_of_the_status() {
        let status = "Name:\tkleya\nSigBlk:\t0000000000000002\nSigIgn:\t0000000000001001\n";
        let ignored = ignored_in(status);
        assert_eq!(ignored, 0x1001);
        assert!(is_ignored(Signal::SIGHUP, ignored) && is_ignored(Signal::SIGPIPE, ignored));
        assert!(!is_ignored(Signal::SIGINT, ignored) && !is_ignored(Signal::SIGTERM, ignored));
        for unknown in ["", "SigIgn:", "SigIgn:\tx"] {
            assert_eq!(ignored_in(unknown), 0, "{unknown}");
        }
    }
}

//! Runs a harness in the place of `kleya`: with its terminal, its signals and its status.

use crate::{exit_code, space::Terminal};
use kleya_core::{Error, Result};
use nix::{
    sys::signal::{kill, Signal},
    unistd::{getpgrp, tcgetpgrp, Pid},
};
use std::{fs::File, future::poll_fn, io, task::Poll};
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

struct Signals(Vec<(Signal, tokio::signal::unix::Signal)>);

impl Signals {
    /// Catch each of them from now on.
    fn catch() -> io::Result<Self> {
        let all = PASSED_ON.iter();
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
    // It is not waited for yet, so the number still belongs to it.
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    if let Some(pid) = pid {
        if let Err(error) = kill(Pid::from_raw(pid), kind) {
            tracing::warn!(%error, "the harness did not get {kind}");
        }
    }
}

/// Run `command` to its end, and return its status as a shell does.
pub(super) async fn run(mut command: Command) -> Result<i32> {
    let mut signals = Signals::catch()?;
    let terminal = Terminal::read();
    let mut child = command.spawn().map_err(|error| {
        let name = command.as_std().get_program().display();
        Error::Io(io::Error::new(
            error.kind(),
            format!("{name} cannot be started: {error}"),
        ))
    })?;
    let ended = loop {
        tokio::select! {
            biased;
            ended = child.wait() => break ended?,
            kind = signals.next() => pass_on(kind, &child),
        }
    };
    if let Some(terminal) = terminal.filter(|_| ended.code().is_none()) {
        // It could not do that itself.
        terminal.restore();
    }
    Ok(exit_code::of_program(ended))
}

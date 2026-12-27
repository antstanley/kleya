//! `kleya` unified CLI entry point.

use clap::Parser as _;
use std::{ffi::OsString, process::ExitCode};
use tokio_util::sync::CancellationToken;

use kleya_cli::{clap_args, dispatch, exit_code, logging, output, space};
use kleya_core::display_text;

fn main() -> ExitCode {
    display_text::escape_panics(logging::log_writer);
    let arguments = space::with_shim_command(std::env::args_os().collect());
    let can_hold_secret = can_hold_secret(&arguments);
    let cli = match clap_args::Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(answer) => return show_usage(&answer, can_hold_secret),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => {
            let status = runtime.block_on(run(cli));
            // A read of stdin or a write to a full pipe cannot be cancelled. Do not wait until
            // somebody presses a key or reads on. A copy of an artifact has had time to end.
            runtime.shutdown_background();
            status
        }
        Err(e) => {
            output::hint(format_args!("cannot start the async runtime: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// Whether somebody could have typed a secret into this command line, where it does not belong.
fn can_hold_secret(arguments: &[OsString]) -> bool {
    arguments.iter().any(|argument| {
        let argument = argument.as_encoded_bytes();
        argument == b"creds"
            || [&b"--preset"[..], b"--var"]
                .iter()
                .any(|it| argument.starts_with(it))
    })
}

/// Print help, a version or a usage error, and return clap's status for it.
fn show_usage(answer: &clap::Error, can_hold_secret: bool) -> ExitCode {
    let shown = if can_hold_secret && answer.use_stderr() {
        output::usage_without_input(answer)
    } else {
        output::usage(answer)
    };
    let status = match shown {
        Ok(()) => answer.exit_code(),
        Err(e) => {
            output::hint(&e);
            exit_code::code_for(&e)
        }
    };
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

async fn run(cli: clap_args::Cli) -> ExitCode {
    logging::init(
        cli.verbose,
        matches!(cli.log_format, clap_args::LogFormat::Json),
    );
    match dispatch::run(cli, cancelled_by_interrupt()).await {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
        Err(e) => {
            tracing::error!(error = %e);
            ExitCode::from(u8::try_from(exit_code::code_for(&e)).unwrap_or(1))
        }
    }
}

/// Token that SIGINT cancels from now on.
///
/// The signal is caught before this returns. A question can be on the terminal before any task
/// has run, and an interrupt would then kill the process.
fn cancelled_by_interrupt() -> CancellationToken {
    let cancel = CancellationToken::new();
    let interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    let Ok(mut interrupt) = interrupt else {
        return cancel;
    };
    let cancel_for_signal = cancel.clone();
    tokio::spawn(async move {
        if interrupt.recv().await.is_some() {
            tracing::warn!("SIGINT received; cancelling outstanding work");
            cancel_for_signal.cancel();
        }
    });
    cancel
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{raise, Signal};

    #[tokio::test]
    async fn an_interrupt_cancels_before_any_task_has_run() {
        let cancel = cancelled_by_interrupt();
        raise(Signal::SIGINT).unwrap();
        let limit = std::time::Duration::from_secs(10);
        let cancelled = tokio::time::timeout(limit, cancel.cancelled()).await;
        assert!(cancelled.is_ok());
    }
}

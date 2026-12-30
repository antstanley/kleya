//! `kleya` unified CLI entry point.

use std::{ffi::OsString, process::ExitCode};
use tokio_util::sync::CancellationToken;

use kleya_cli::{clap_args, dispatch, exit_code, logging, output, space};
use kleya_core::{display_text, Error};
use nix::sys::signal::{SigSet, SigmaskHow, Signal};

fn main() -> ExitCode {
    let held = HeldInterrupt::new();
    display_text::escape_panics(logging::log_writer);
    let arguments = space::with_shim_command(std::env::args_os().collect());
    let can_hold_secret = can_hold_secret(&arguments);
    let (cli, lacks_yes) = match clap_args::Cli::parse_line(arguments) {
        Ok(parsed) => parsed,
        Err(answer) => {
            // It can wait for a reader, and nothing catches an interrupt.
            drop(held);
            return show_usage(&answer, can_hold_secret);
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => {
            let status = runtime.block_on(run(cli, lacks_yes, held));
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

async fn run(cli: clap_args::Cli, lacks_yes: bool, held: HeldInterrupt) -> ExitCode {
    logging::init(
        cli.verbose,
        matches!(cli.log_format, clap_args::LogFormat::Json),
    );
    let cancel = cancelled_by_interrupt(held);
    match dispatch::run(cli, cancel.clone()).await {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
        Err(e) => {
            let could_agree = lacks_yes && !cancel.is_cancelled();
            tracing::error!(error = %what_failed(&e, could_agree));
            ExitCode::from(u8::try_from(exit_code::code_for(&e)).unwrap_or(1))
        }
    }
}

/// The message for `error`. A command that was not told to go on, but `could_agree` with `--yes`,
/// names that option.
fn what_failed(error: &Error, could_agree: bool) -> String {
    match error {
        Error::UserAborted if could_agree => format!("{error} (pass --yes to confirm)"),
        _ => error.to_string(),
    }
}

/// Keeps SIGINT waiting while this process starts, until its handler is there.
///
/// Before that, an interrupt would end the process by the signal and not with a status. The time
/// until then is longer on some systems, and for a long command line. Only this thread runs so
/// far, and it has to drop this before it starts another thread or program, which would inherit it.
struct HeldInterrupt(Option<SigSet>);

impl HeldInterrupt {
    fn new() -> Self {
        let mut held = SigSet::empty();
        held.add(Signal::SIGINT);
        Self(held.thread_swap_mask(SigmaskHow::SIG_BLOCK).ok())
    }
}

impl Drop for HeldInterrupt {
    /// A SIGINT that has come meanwhile arrives before this returns.
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            let _ = before.thread_set_mask();
        }
    }
}

/// Token that SIGINT cancels from now on, also one that was `held` until now.
///
/// The signal is caught before this returns. A question can be on the terminal before any task
/// has run, and an interrupt would then kill the process.
fn cancelled_by_interrupt(held: HeldInterrupt) -> CancellationToken {
    let cancel = CancellationToken::new();
    let interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    let Ok(mut interrupt) = interrupt else {
        return cancel;
    };
    drop(held);
    let cancel_for_signal = cancel.clone();
    tokio::spawn(async move {
        if interrupt.recv().await.is_some() && !kleya_cli::interrupt::is_left_to_program() {
            tracing::warn!("SIGINT received; cancelling outstanding work");
            cancel_for_signal.cancel();
        }
    });
    cancel
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::raise;

    #[test]
    fn only_a_command_that_has_yes_names_it() {
        for (line, lacks_yes) in [
            ("terminate dev", true),
            ("terminate dev --yes", false),
            ("terminate dev --discard-unflushed", true),
            ("update", true),
            ("update -y", false),
            ("space unmount work --discard", true),
            ("space unmount work --discard --yes", false),
            ("space rotate-keys work", true),
            ("space quarantine delete work main@epoch-3", true),
            ("space creds sync work --preset git", false),
            ("space recover work --ws main", false),
            ("creds store npm --variable NPM_TOKEN", false),
            ("node enroll dev --fingerprint 00", false),
            ("list", false),
        ] {
            let words = std::iter::once("kleya").chain(line.split(' '));
            let parsed = clap_args::Cli::parse_line(words.map(OsString::from).collect());
            assert_eq!(parsed.unwrap().1, lacks_yes, "{line}");
        }
        let said = |error: &Error, could_agree| what_failed(error, could_agree);
        assert_eq!(said(&Error::UserAborted, false), "aborted by user");
        let named = "aborted by user (pass --yes to confirm)";
        assert_eq!(said(&Error::UserAborted, true), named);
        let other = Error::CloudInitFailed {
            status: "failed".into(),
        };
        assert_eq!(said(&other, true), "failed");
    }

    #[tokio::test]
    async fn an_interrupt_cancels_before_any_task_has_run() {
        let cancel = cancelled_by_interrupt(HeldInterrupt::new());
        raise(Signal::SIGINT).unwrap();
        let limit = std::time::Duration::from_secs(10);
        let cancelled = tokio::time::timeout(limit, cancel.cancelled()).await;
        assert!(cancelled.is_ok());
    }

    #[tokio::test]
    async fn an_interrupt_before_there_is_a_handler_waits_for_it() {
        let held = HeldInterrupt::new();
        // This would end the process.
        raise(Signal::SIGINT).unwrap();
        let cancel = cancelled_by_interrupt(held);
        let limit = std::time::Duration::from_secs(10);
        let cancelled = tokio::time::timeout(limit, cancel.cancelled()).await;
        assert!(cancelled.is_ok());
        let mask = SigSet::thread_get_mask().unwrap();
        assert!(!mask.contains(Signal::SIGINT), "programs would inherit it");
    }
}

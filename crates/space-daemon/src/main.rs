//! `kleya-spaced` binary entry point.
//!
//! Closes inherited file descriptors before building the Tokio runtime so child
//! credentials or stray pipe handles from the caller are never leaked into the
//! daemon or its `git` child processes.

use clap::{Parser, Subcommand};
use kleya_core::display_text::{escape_panics, EscapedWriter};
use kleya_ipc::{close_inherited_fds, resolve_runtime_dir};
use space_core::{model::SpaceName, ports::SystemClock, SpaceError};
use space_daemon::{
    bus::KleyadSockets,
    limits::DAEMON_REVISION,
    os_mount::SystemMounts,
    run::{default_state_dir, run},
    service::{DaemonOptions, DEFAULT_SIGN_PROGRAM},
    worker::run_stdio_worker,
};
use std::{io::Write as _, path::PathBuf, process::ExitCode, sync::Arc};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "kleya-spaced", version, about = "Per-Space Kleya daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve one Space over an owner-only `NFSv3` mount, kleyad capability routing, and local IPC.
    Serve {
        /// Space handle (`^[a-z0-9][a-z0-9-]{0,31}$`).
        #[arg(long)]
        space: String,
        /// Override the `kleyad` runtime directory containing `kleyad.sock`.
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// Override the persistent/ephemeral local Space state directory.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Use system-wide paths (`/run/kleya` and `/var/lib/kleya/spaces`).
        #[arg(long)]
        system_node: bool,
        /// Program invoked by Git `gpg.ssh.program` inside `kleya space exec`.
        #[arg(long, default_value = DEFAULT_SIGN_PROGRAM)]
        sign_program: String,
    },
    /// Execute one unmounted S3 operation (`init`, `gc`, `recover`, `members`, `revoke`,
    /// `rotate-keys`, `verify-commit`) over JSON.
    Worker,
    /// Print the daemon revision string and exit.
    Revision,
}

/// The log on stderr. An event can quote another host, so each is written as one escaped line.
#[allow(clippy::disallowed_methods)] // The writer escapes what reaches stderr.
fn log_writer() -> EscapedWriter<std::io::Stderr> {
    EscapedWriter::new(std::io::stderr())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(log_writer)
        .log_internal_errors(false)
        .with_ansi(false)
        .try_init();
}

async fn wait_for_shutdown_signal(cancel: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            () = cancel.cancelled() => {}
            _ = tokio::signal::ctrl_c() => cancel.cancel(),
            () = async {
                if let Some(s) = sigterm.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => cancel.cancel(),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            () = cancel.cancelled() => {}
            _ = tokio::signal::ctrl_c() => cancel.cancel(),
        }
    }
}

/// Print the revision that is part of this program.
#[allow(clippy::print_stdout)] // It holds nothing that needs an escape.
fn print_revision() {
    println!("{DAEMON_REVISION}");
}

/// Tell whoever runs this program what failed. The text can quote another host.
fn show_error(text: impl std::fmt::Display) {
    // The exit status says that something failed, also if this cannot be written.
    let _ = writeln!(log_writer(), "{text}");
}

fn main() -> ExitCode {
    close_inherited_fds();
    escape_panics(log_writer);
    let cli = Cli::parse();
    if matches!(cli.command, Command::Revision) {
        print_revision();
        return ExitCode::SUCCESS;
    }

    init_tracing();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            show_error(format_args!(
                "kleya-spaced: failed to initialize tokio runtime: {e}"
            ));
            return ExitCode::from(u8::try_from(SpaceError::Io(e).exit_code().code()).unwrap_or(1));
        }
    };

    let result = runtime.block_on(async move {
        match cli.command {
            Command::Serve {
                space,
                run_dir,
                state_dir,
                system_node,
                sign_program,
            } => {
                let run_dir = resolve_runtime_dir(run_dir.as_deref(), system_node)
                    .map_err(|e| SpaceError::Io(std::io::Error::other(e.to_string())))?;
                let state_dir = state_dir.unwrap_or_else(|| default_state_dir(system_node));
                let sockets = KleyadSockets::in_run_dir(&run_dir);
                let opts = DaemonOptions {
                    space: SpaceName::new(space)?,
                    run_dir,
                    state_dir,
                    sockets,
                    object_store_override: None,
                    cache_max_bytes_override: None,
                    sign_program,
                    os_mounts: Arc::new(SystemMounts),
                    clock: Arc::new(SystemClock),
                };
                let shutdown = CancellationToken::new();
                let sig_task = tokio::spawn(wait_for_shutdown_signal(shutdown.clone()));
                let res = run(opts, shutdown).await;
                sig_task.abort();
                res
            }
            Command::Worker => run_stdio_worker().await,
            Command::Revision => Ok(()),
        }
    });
    // A thread that writes back to a mount or runs a mount command can be stuck in the kernel.
    runtime.shutdown_background();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            show_error(format_args!("kleya-spaced: {e}"));
            ExitCode::from(u8::try_from(e.exit_code().code()).unwrap_or(1))
        }
    }
}

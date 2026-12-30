//! `kleya-spaced` binary entry point.
//!
//! Closes inherited file descriptors before building the Tokio runtime so child
//! credentials or stray pipe handles from the caller are never leaked into the
//! daemon or its `git` child processes.

use clap::{Parser, Subcommand};
use kleya_core::display_text::{escape_panics, EscapedWriter};
use kleya_ipc::{
    close_inherited_fds, forbid_core_dumps, keep_own_search_path, resolve_runtime_dir,
    spaces_state_dir,
};
use space_core::{limits::SPACE_FORMAT, model::SpaceName, ports::SystemClock, SpaceError};
use space_daemon::{
    bus::KleyadSockets,
    limits::{DAEMON_REVISION, LAST_WRITE_BACK_TIMEOUT},
    os_mount::SystemMounts,
    run::run,
    service::DaemonOptions,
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
        /// Override the local Space state directory. For tests.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Use system-wide paths (`/run/kleya` and `/var/lib/kleya/spaces`).
        #[arg(long)]
        system_node: bool,
    },
    /// Execute one unmounted S3 operation (`init`, `gc`, `recover`, `members`, `revoke`,
    /// `rotate-keys`, `verify-commit`) over JSON.
    Worker,
    /// Print the daemon revision string and exit.
    Revision,
}

/// The directory that an environment variable of the user names, if it is an absolute path.
fn directory_in(variable: &str) -> Option<PathBuf> {
    let dir = std::env::var_os(variable).map(PathBuf::from);
    dir.filter(|dir| dir.is_absolute())
}

/// Directory for caches of this user, below which host files are.
fn cache_home() -> Option<PathBuf> {
    directory_in("XDG_CACHE_HOME").or_else(|| Some(directory_in("HOME")?.join(".cache")))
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
    // It holds the keys of a Space and the credentials of its programs.
    if let Err(e) = forbid_core_dumps() {
        show_error(format_args!("kleya-spaced: cannot forbid core dumps: {e}"));
        return ExitCode::FAILURE;
    }

    if matches!(cli.command, Command::Serve { .. }) {
        // It starts programs by name for as long as it runs.
        keep_own_search_path(directory_in("HOME"));
    }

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
            } => {
                let run_dir = resolve_runtime_dir(run_dir.as_deref(), system_node)
                    .map_err(|e| SpaceError::Io(std::io::Error::other(e.to_string())))?;
                let state_dir = match state_dir {
                    Some(dir) => dir,
                    None => {
                        spaces_state_dir(system_node).map_err(|err| SpaceError::Validation {
                            reason: err.to_string(),
                        })?
                    }
                };
                let sockets = KleyadSockets::in_run_dir(&run_dir);
                serve(DaemonOptions {
                    space: SpaceName::new(space)?,
                    run_dir,
                    state_dir,
                    home_dir: directory_in("HOME"),
                    cache_home: cache_home(),
                    config_home: directory_in("XDG_CONFIG_HOME"),
                    sockets,
                    object_store_override: None,
                    cache_max_bytes_override: None,
                    last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
                    os_mounts: Arc::new(SystemMounts),
                    clock: Arc::new(SystemClock),
                    heartbeats_on_request: false,
                    flushes_in_background: true,
                    follows_contributions: true,
                    space_format: SPACE_FORMAT,
                })
                .await
            }
            Command::Worker => run_stdio_worker().await.map(|()| None),
            Command::Revision => Ok(None),
        }
    });
    // A thread that writes back to a mount or runs a mount command can be stuck in the kernel.
    runtime.shutdown_background();

    exit_code(result)
}

/// Run the daemon until it ends or is told to. Returns the path of the local store if it is kept.
async fn serve(opts: DaemonOptions) -> Result<Option<PathBuf>, SpaceError> {
    let shutdown = CancellationToken::new();
    let sig_task = tokio::spawn(wait_for_shutdown_signal(shutdown.clone()));
    let ended = run(opts, shutdown).await;
    sig_task.abort();
    ended
}

/// Say on stderr how the daemon ended, unless there is nothing left to do.
fn exit_code(ended: Result<Option<PathBuf>, SpaceError>) -> ExitCode {
    match ended {
        Ok(None) => ExitCode::SUCCESS,
        // On a Node, systemd then starts the daemon again, so that it can still be asked about
        // the store.
        Ok(Some(store)) => {
            let store = store.display();
            show_error(format_args!(
                "kleya-spaced: the local store at '{store}' is kept; mount the Space again to go \
                 on with it"
            ));
            ExitCode::FAILURE
        }
        Err(e) => {
            show_error(format_args!("kleya-spaced: {e}"));
            ExitCode::from(u8::try_from(e.exit_code().code()).unwrap_or(1))
        }
    }
}

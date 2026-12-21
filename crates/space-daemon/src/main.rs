//! `kleya-spaced` binary entry point.
//!
//! Closes inherited file descriptors before building the Tokio runtime so child
//! credentials or stray pipe handles from the caller are never leaked into the
//! daemon or its `git` child processes.

use clap::{Parser, Subcommand};
use kleya_ipc::{close_inherited_fds, resolve_runtime_dir};
use space_core::{model::SpaceName, ports::SystemClock, SpaceError};
use space_daemon::{
    bus::KleyadSockets,
    limits::DAEMON_REVISION,
    run::run,
    service::{DaemonOptions, DEFAULT_SIGN_PROGRAM},
    worker::run_stdio_worker,
};
use std::{path::PathBuf, process::ExitCode, sync::Arc};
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
    /// Serve one Space over loopback `NFSv3`, kleyad capability routing, and local IPC.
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
    /// Execute one unmounted S3 operation (`init`, `gc`, `verify-commit`) over stdio JSON.
    Worker,
    /// Print the daemon revision string and exit.
    Revision,
}

fn default_state_dir(system_node: bool) -> PathBuf {
    if system_node {
        return PathBuf::from("/var/lib/kleya/spaces");
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("kleya").join("spaces");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("kleya")
                .join("spaces");
        }
    }
    PathBuf::from("/tmp/kleya-spaces")
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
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

fn main() -> ExitCode {
    close_inherited_fds();
    let cli = Cli::parse();
    if matches!(cli.command, Command::Revision) {
        println!("{DAEMON_REVISION}");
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
            eprintln!("kleya-spaced: failed to initialize tokio runtime: {e}");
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
                let space = SpaceName::new(space)?;
                let run_dir = resolve_runtime_dir(run_dir.as_deref(), system_node)
                    .map_err(|e| SpaceError::Io(std::io::Error::other(e.to_string())))?;
                let state_dir = state_dir.unwrap_or_else(|| default_state_dir(system_node));
                let sockets = KleyadSockets::in_run_dir(&run_dir);
                let opts = DaemonOptions {
                    space,
                    run_dir,
                    state_dir,
                    sockets,
                    object_store_override: None,
                    cache_max_bytes_override: None,
                    sign_program,
                    allow_os_mount: true,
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

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kleya-spaced: {e}");
            ExitCode::from(u8::try_from(e.exit_code().code()).unwrap_or(1))
        }
    }
}

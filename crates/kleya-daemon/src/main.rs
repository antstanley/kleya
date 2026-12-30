//! `kleyad` binary entry point.
//!
//! Closes every inherited descriptor above stderr (`fd > 2`) before constructing
//! the `current_thread` Tokio runtime when entering `serve`.

use clap::{Parser, Subcommand};
use kleya_core::display_text::{escape_panics, EscapedWriter};
use kleya_daemon::{serve, LOCAL_REVISION};
use std::{io::Write as _, path::PathBuf, process::ExitCode};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "kleyad",
    version,
    about = "Kleya headless Core networking daemon"
)]
struct Cli {
    /// Increase diagnostic verbosity (`-v`, `-vv`).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Emit JSON-formatted tracing logs to stderr.
    #[arg(long, global = true)]
    json_logs: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the headless Core daemon owning the host iroh Endpoint and capability bus.
    Serve {
        /// Override persistent state directory (`identity`, `pqc_identity`, `lock`).
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Override Unix-socket runtime directory (`kleyad.sock`, `kleyad-streams.sock`).
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// Override trusted binary directory for capability and enrollment helpers.
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        /// Run in Linux Node service mode (`/var/lib/kleya`, `/run/kleya`).
        #[arg(long)]
        system_node: bool,
        /// Bind loopback-only `iroh` endpoint (testing / offline mode).
        #[arg(long)]
        loopback_only: bool,
    },
    /// Print the durable composite BLAKE3 host fingerprint (`kleya 2026-12-21 host fingerprint v3`).
    Fingerprint {
        /// Override persistent state directory.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Read from Linux Node default state directory (`/var/lib/kleya`).
        #[arg(long)]
        system_node: bool,
    },
    /// Print this binary's build revision, as checked before an update.
    Revision,
}

/// Print the revision that is part of this program.
#[allow(clippy::print_stdout)] // It holds nothing that needs an escape.
fn print_revision() {
    println!("{LOCAL_REVISION}");
}

/// Tell whoever runs this program what failed. The text can quote another host.
fn show_error(text: impl std::fmt::Display) {
    // The exit status says that something failed, also if this cannot be written.
    let _ = writeln!(log_writer(), "{text}");
}

fn main() -> ExitCode {
    escape_panics(log_writer);
    let cli = Cli::parse();
    if matches!(cli.command, Command::Revision) {
        print_revision();
        return ExitCode::SUCCESS;
    }
    if matches!(cli.command, Command::Serve { .. }) {
        // Close inherited descriptors before opening any sockets or building Tokio.
        kleya_ipc::close_inherited_fds();
        // Secrets for the programs of a Node pass through this process.
        if let Err(e) = kleya_ipc::hide_memory() {
            show_error(format_args!("cannot hide the memory of kleyad: {e}"));
            return ExitCode::FAILURE;
        }
        // The plugin of a provider can start a program that gives it a login.
        kleya_ipc::keep_own_search_path(std::env::var_os("HOME").map(PathBuf::from));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(rt) => rt.block_on(run(cli)),
        Err(e) => {
            show_error(format_args!("cannot start async runtime: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// The log on stderr. An event can quote another host, so each is written as one escaped line.
#[allow(clippy::disallowed_methods)] // The writer escapes what reaches stderr.
fn log_writer() -> EscapedWriter<std::io::Stderr> {
    EscapedWriter::new(std::io::stderr())
}

fn init_logging(verbose: u8, json: bool) {
    let default_filter = match verbose {
        0 => "kleyad=info,kleya_daemon=info,kleya_net=info,warn",
        1 => "kleyad=debug,kleya_daemon=debug,kleya_net=debug,info",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(log_writer)
        .log_internal_errors(false)
        .with_ansi(false)
        .with_target(false);
    if json {
        let _ = builder.json().try_init();
    } else {
        let _ = builder.try_init();
    }
}

async fn run(cli: Cli) -> ExitCode {
    init_logging(cli.verbose, cli.json_logs);
    match cli.command {
        Command::Revision => ExitCode::SUCCESS,
        Command::Fingerprint {
            state_dir,
            system_node,
        } => match serve::print_fingerprint(state_dir.as_deref(), system_node) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                show_error(format_args!("fingerprint error: {e}"));
                ExitCode::FAILURE
            }
        },
        Command::Serve {
            state_dir,
            run_dir,
            bin_dir,
            system_node,
            loopback_only,
        } => {
            let cancel = CancellationToken::new();
            let cancel_sig = cancel.clone();
            tokio::spawn(async move {
                let ctrl_c = tokio::signal::ctrl_c();
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = ctrl_c => {}
                    () = async {
                        if let Some(ref mut s) = term {
                            s.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {}
                }
                cancel_sig.cancel();
            });
            let restart_args: Vec<String> = std::env::args().skip(1).collect();
            let opts = serve::ServeOptions {
                state_dir,
                run_dir,
                bin_dir,
                system_node,
                loopback_only,
                idle_timeout_override: None,
                restart_args,
            };
            match serve::run_daemon(opts, cancel).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!(error = %e, "kleyad exited with error");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

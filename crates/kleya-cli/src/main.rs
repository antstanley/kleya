//! kleya binary entry point.

use clap::Parser as _;
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;

use kleya_cli::{clap_args, dispatch, exit_code, logging};

fn main() -> ExitCode {
    let cli = clap_args::Cli::parse();
    if matches!(
        cli.command,
        clap_args::Cmd::Daemon {
            action: clap_args::DaemonCommand::Serve
        }
    ) {
        // Nothing of the daemon's own is open yet, not even the runtime.
        kleya_cli::remote::broker::close_inherited();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => runtime.block_on(run(cli)),
        Err(e) => {
            eprintln!("cannot start the async runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: clap_args::Cli) -> ExitCode {
    logging::init(
        cli.verbose,
        matches!(cli.log_format, clap_args::LogFormat::Json),
    );
    let cancel = CancellationToken::new();
    kleya_cli::remote::timing::start();
    let cancel_for_signal = cancel.clone();
    tokio::spawn(async move {
        if let Ok(()) = tokio::signal::ctrl_c().await {
            tracing::warn!("SIGINT received; cancelling outstanding work");
            cancel_for_signal.cancel();
        }
    });
    match dispatch::run(cli, cancel).await {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
        Err(e) => {
            tracing::error!(error = %e);
            ExitCode::from(u8::try_from(exit_code::code_for(&e)).unwrap_or(1))
        }
    }
}

//! `kleya-node-aws` binary entry point.
//!
//! Speaks line-delimited UTF-8 JSON-RPC (`node-provider/v1`) over stdin/stdout;
//! writes all diagnostics exclusively to stderr. Run with the single argument
//! `--version` it prints its name and version and exits without reading stdin.

use kleya_core::display_text::{escape_panics, EscapedWriter};
use kleya_node_aws::rpc::{serve_rpc, AwsBackend};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// The log on stderr. An event can quote another host, so each is written as one escaped line.
#[allow(clippy::disallowed_methods)] // The writer escapes what reaches stderr.
fn log_writer() -> EscapedWriter<std::io::Stderr> {
    EscapedWriter::new(std::io::stderr())
}

/// Print the name and version that are part of this program.
#[allow(clippy::print_stdout)] // They hold nothing that needs an escape.
fn print_version() {
    println!("kleya-node-aws {}", env!("CARGO_PKG_VERSION"));
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    escape_panics(log_writer);
    let args: Vec<_> = std::env::args_os().skip(1).take(2).collect();
    if matches!(args.as_slice(), [only] if only == "--version") {
        print_version();
        return std::process::ExitCode::SUCCESS;
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_writer(log_writer)
        .log_internal_errors(false)
        .with_env_filter(filter)
        .json()
        .init();

    let shutdown = CancellationToken::new();
    let sig_cancel = shutdown.clone();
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
        sig_cancel.cancel();
    });

    let backend = Arc::new(AwsBackend::default());
    let stdin = BufReader::new(tokio::io::stdin());
    #[allow(clippy::disallowed_methods)] // The RPC replies, which kleya reads.
    let stdout = tokio::io::stdout();

    match serve_rpc(backend, stdin, stdout, shutdown).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "kleya-node-aws stdio RPC loop failed");
            std::process::ExitCode::FAILURE
        }
    }
}

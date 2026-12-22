//! `kleya-node-aws` binary entry point.
//!
//! Speaks line-delimited UTF-8 JSON-RPC (`node-provider/v1`) over stdin/stdout;
//! writes all diagnostics exclusively to stderr. Run with the single argument
//! `--version` it prints its name and version and exits without reading stdin.

use kleya_node_aws::rpc::{serve_rpc, AwsBackend};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).take(2).collect();
    if matches!(args.as_slice(), [only] if only == "--version") {
        println!("kleya-node-aws {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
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

    let backend = Arc::new(AwsBackend);
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();

    match serve_rpc(backend, stdin, stdout, shutdown).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "kleya-node-aws stdio RPC loop failed");
            std::process::ExitCode::FAILURE
        }
    }
}

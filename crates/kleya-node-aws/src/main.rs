//! `kleya-node-aws` binary entry point.
//!
//! Speaks line-delimited UTF-8 JSON-RPC (`node-provider/v1`) over stdin/stdout;
//! writes all diagnostics exclusively to stderr.

use kleya_node_aws::rpc::{serve_rpc, AwsBackend};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .json()
        .init();

    let shutdown = CancellationToken::new();
    let sig_cancel = shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            sig_cancel.cancel();
        }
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

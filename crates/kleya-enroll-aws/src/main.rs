//! `kleya-enroll-aws` one-shot `enroll-provider/v1` binary entry point.
//!
//! Run with the single argument `--version` it prints its name and version and
//! exits without reading stdin.

use kleya_enroll_aws::{
    handle_json_line, EnrollOpenResponse, LiveAwsWorkloadBackend, REQUEST_BYTES_MAX,
};
use std::process::ExitCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

#[allow(clippy::print_stdout, clippy::print_stderr)] // Own version, and an operating system error.
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).take(2).collect();
    if matches!(args.as_slice(), [only] if only == "--version") {
        println!("kleya-enroll-aws {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(rt) => rt.block_on(run()),
        Err(e) => {
            eprintln!("cannot start async runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> ExitCode {
    let mut raw = Vec::new();
    let mut stdin = tokio::io::stdin().take((REQUEST_BYTES_MAX + 1) as u64);
    if stdin.read_to_end(&mut raw).await.is_err() || raw.len() > REQUEST_BYTES_MAX {
        let _ = write_response(&EnrollOpenResponse::Error {
            reason: "stdin request unreadable or exceeded 64 KiB".into(),
        })
        .await;
        return ExitCode::SUCCESS;
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        let _ = write_response(&EnrollOpenResponse::Error {
            reason: "stdin request is not valid UTF-8".into(),
        })
        .await;
        return ExitCode::SUCCESS;
    };
    let mut lines = text.lines().filter(|l| !l.is_empty());
    let line = lines.next().unwrap_or("");
    if lines.next().is_some() {
        let _ = write_response(&EnrollOpenResponse::Error {
            reason: "enroll-provider/v1 expects a single JSON request line".into(),
        })
        .await;
        return ExitCode::SUCCESS;
    }
    let backend = LiveAwsWorkloadBackend;
    let response = handle_json_line(line, &backend).await;
    if write_response(&response).await.is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[allow(clippy::disallowed_methods)] // The reply, which kleyad reads.
async fn write_response(response: &EnrollOpenResponse) -> std::io::Result<()> {
    let mut encoded = Zeroizing::new(
        serde_json::to_vec(response)
            .unwrap_or_else(|_| br#"{"kind":"error","reason":"serialization failed"}"#.to_vec()),
    );
    encoded.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(&encoded).await?;
    stdout.flush().await
}

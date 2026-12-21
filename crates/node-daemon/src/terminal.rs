//! Remote `TerminalAdapter` literal launcher and bounded output parsing.

use crate::failure;
use kleya_core::Result;
use node_core::{AdapterResult, TerminalAdapter, FRAME_MAX};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);

fn malformed() -> kleya_core::Error {
    failure("terminal adapter returned an invalid session reference")
}

fn parse_reference(data: Vec<u8>, format: AdapterResult) -> Result<String> {
    let reference = match format {
        AdapterResult::Line => {
            let mut line = String::from_utf8(data).map_err(|_| malformed())?;
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            line
        }
        AdapterResult::RexJson => {
            #[derive(serde::Deserialize)]
            struct Created {
                session_id: String,
            }
            serde_json::from_slice::<Created>(&data)
                .map_err(|_| malformed())?
                .session_id
        }
    };
    if reference.trim().is_empty() || reference.chars().any(char::is_control) {
        return Err(malformed());
    }
    Ok(reference)
}

/// Build the trusted adapter `Command` separately from literal child arguments.
///
/// # Errors
///
/// Returns an error if the adapter launch argv is empty.
pub fn build_command(adapter: &TerminalAdapter) -> Result<Command> {
    let (program, args) = adapter
        .launch
        .as_slice()
        .split_first()
        .ok_or_else(malformed)?;
    let mut cmd = Command::new(program);
    cmd.args(args);
    Ok(cmd)
}

/// Execute `command` within a 30-second bound, reading at most `64 KiB` of stdout
/// and parsing a control-free session reference.
///
/// # Errors
///
/// Returns an error on timeout, non-zero exit, oversized output, or malformed reference.
pub async fn launch(mut command: Command, format: AdapterResult) -> Result<String> {
    tokio::time::timeout(LAUNCH_TIMEOUT, async {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut output = Vec::new();
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(malformed)?
            .take(FRAME_MAX as u64 + 1);
        let status = {
            let read = stdout.read_to_end(&mut output);
            tokio::pin!(read);
            tokio::select! {
                result = &mut read => {
                    result?;
                    child.wait().await?
                }
                status = child.wait() => {
                    let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, &mut read).await;
                    status?
                }
            }
        };
        if output.len() > FRAME_MAX || !status.success() {
            return Err(malformed());
        }
        parse_reference(output, format)
    })
    .await
    .map_err(|_| failure("terminal adapter creation timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn literal_adapter_line_and_rex_json() -> Result<()> {
        let adapter = TerminalAdapter::parse(
            br#"{"name":"test","launch":["/usr/bin/printf","%s\\n"],"result":"line"}"#,
        )?;
        let mut cmd = build_command(&adapter)?;
        cmd.arg("$HOME");
        assert_eq!(launch(cmd, adapter.result).await?, "$HOME");

        assert_eq!(
            parse_reference(
                br#"{"session_id":"session:123","initial_windows":[]}"#.to_vec(),
                AdapterResult::RexJson
            )?,
            "session:123"
        );
        for bad in ["", "one\ntwo", "\x1b[0m"] {
            assert!(parse_reference(bad.as_bytes().to_vec(), AdapterResult::Line).is_err());
        }
        Ok(())
    }
}

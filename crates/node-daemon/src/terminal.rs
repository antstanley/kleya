//! Remote `TerminalAdapter` literal launcher and bounded output parsing.

use crate::{failure, process::Settings, programs::Program};
use kleya_core::Result;
use node_core::{AdapterResult, TerminalAdapter, FRAME_MAX};
use std::{os::unix::process::ExitStatusExt as _, process::Stdio, time::Duration};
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

/// The command line of the trusted `adapter`, followed by literal child arguments.
#[must_use]
pub fn command_line(adapter: &TerminalAdapter, argv: &[String]) -> Vec<String> {
    [adapter.launch.as_slice(), argv].concat()
}

/// Execute `program` within a 30-second bound, reading at most `64 KiB` of stdout
/// and parsing a control-free session reference.
///
/// # Errors
///
/// Returns an error on timeout, non-zero exit, oversized output, or malformed reference.
pub async fn launch(
    program: &Program,
    settings: &Settings,
    format: AdapterResult,
) -> Result<String> {
    let mut command = Command::new(program.executable());
    settings.configure(&mut command);
    command.args(program.arguments());
    tokio::time::timeout(LAUNCH_TIMEOUT, async {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| program.start_error(error, settings))?;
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
        let signalled = || 128 + status.signal().unwrap_or(0);
        program.outcome(status.code().unwrap_or_else(signalled), settings)?;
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
    use crate::programs::Programs;
    use node_core::RemoteMachine;
    use std::path::Path;

    #[tokio::test]
    async fn literal_adapter_line_and_rex_json() -> Result<()> {
        let adapter = TerminalAdapter::parse(
            br#"{"name":"test","launch":["/usr/bin/printf","%s\\n"],"result":"line"}"#,
        )?;
        let home = tempfile::tempdir()?;
        let machine = RemoteMachine::parse(br#"{"version":1}"#)?;
        let settings = Settings::resolve(home.path(), Path::new("/run"), &machine, None)?;
        let session = Programs::prepare(None, home.path()).begin(&"a".repeat(64), None)?;
        let program = session.program(&command_line(&adapter, &["$HOME".into()]))?;
        let reference = launch(&program, &settings, adapter.result).await?;
        assert_eq!(reference, "$HOME");

        assert_eq!(
            parse_reference(
                br#"{"session_id":"session:123","initial_windows":[]}"#.to_vec(),
                AdapterResult::RexJson
            )?,
            "session:123"
        );
        let missing =
            TerminalAdapter::parse(br#"{"name":"test","launch":["no-adapter"],"result":"line"}"#)?;
        let machine = RemoteMachine::parse(br#"{"version":1,"env":{"PATH":"/none"}}"#)?;
        let settings = Settings::resolve(home.path(), Path::new("/run"), &machine, None)?;
        let program = session.program(&command_line(&missing, &[]))?;
        let reason = launch(&program, &settings, missing.result).await.err();
        let reason = reason.map_or_default(|e| e.to_string());
        assert!(
            reason.ends_with("program 'no-adapter' not found in /none"),
            "{reason}"
        );

        for bad in ["", "one\ntwo", "\x1b[0m"] {
            assert!(parse_reference(bad.as_bytes().to_vec(), AdapterResult::Line).is_err());
        }
        Ok(())
    }
}

//! Terminal launch adapters and local terminal restoration.
use super::{failure, invalid, wire::Size};
use kleya_core::{
    remote::{AdapterResult, TerminalAdapter, FRAME_MAX},
    Result,
};
use nix::sys::termios::{self, SetArg, Termios};
use portable_pty::PtySize;
use std::{
    io::{self, IsTerminal},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

impl From<Size> for PtySize {
    fn from(size: Size) -> Self {
        Self {
            rows: size.rows,
            cols: size.cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

pub struct RawTerminal(Termios);
impl RawTerminal {
    pub fn enter() -> Result<Self> {
        let original = termios::tcgetattr(io::stdin()).map_err(io::Error::from)?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        Ok(Self(original))
    }
}
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

pub fn dimensions() -> Result<Size> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(invalid(
            "a local terminal is required for interactive sessions",
        ));
    }
    let size = rustix::termios::tcgetwinsize(io::stdin()).map_err(io::Error::from)?;
    Ok(Size {
        rows: size.ws_row,
        cols: size.ws_col,
    })
}

fn malformed() -> kleya_core::Error {
    failure("terminal adapter returned an invalid session reference")
}

fn parse(data: Vec<u8>, format: AdapterResult) -> Result<String> {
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

/// Build the trusted adapter command separately from the literal child argv.
pub fn command(adapter: &TerminalAdapter) -> Result<Command> {
    let (program, args) = adapter.launch.split_first().ok_or_else(malformed)?;
    let mut command = Command::new(program);
    command.args(args);
    Ok(command)
}

pub async fn launch(mut command: Command, format: AdapterResult) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(30), async {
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
                    // A launcher may leave a session daemon holding its
                    // stdout. Its own exit completes the creation result.
                    let _ = tokio::time::timeout(Duration::from_millis(500), &mut read).await;
                    status?
                }
            }
        };
        if output.len() > FRAME_MAX || !status.success() {
            return Err(malformed());
        }
        parse(output, format)
    })
    .await
    .map_err(|_| failure("terminal adapter creation timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn literal_adapter() -> Result<()> {
        let adapter = TerminalAdapter::parse(
            br#"{"name":"test","launch":["/usr/bin/printf","%s\\n"],"result":"line"}"#,
        )?;
        let mut cmd = command(&adapter)?;
        cmd.arg("$HOME");
        assert_eq!(launch(cmd, adapter.result).await?, "$HOME");
        assert_eq!(
            parse(
                br#"{"session_id":"session:123","initial_windows":[]}"#.to_vec(),
                AdapterResult::RexJson
            )?,
            "session:123"
        );
        // The launcher exits while a background process keeps its stdout open.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo detached; sleep 20 &"]);
        let started = std::time::Instant::now();
        assert_eq!(launch(cmd, AdapterResult::Line).await?, "detached");
        assert!(started.elapsed() < Duration::from_secs(10));
        for bad in ["", "one\ntwo", "\x1b[0m"] {
            assert!(parse(bad.as_bytes().to_vec(), AdapterResult::Line).is_err());
        }
        Ok(())
    }
}

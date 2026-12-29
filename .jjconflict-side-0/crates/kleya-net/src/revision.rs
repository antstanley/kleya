//! Frozen 1-byte length + printable ASCII revision announcement on `kleya/core/1`.

use kleya_core::{Error, Result};
use kleya_ipc::protocol::REVISION_BYTES_MAX;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Shown when a remote peer's revision announcement cannot be parsed.
pub const UNKNOWN: &str = "unknown";

/// Application close code used when a controller refuses a revision mismatch.
pub const REFUSED: u32 = 3;

const OVERRIDE_ENV: &str = "KLEYA_ALLOW_REVISION_MISMATCH";

fn protocol_err(msg: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, msg))
}

fn is_valid_revision(bytes: &[u8]) -> bool {
    (1..=REVISION_BYTES_MAX).contains(&bytes.len()) && bytes.iter().all(u8::is_ascii_graphic)
}

/// Write the frozen revision announcement (`1-byte length + ASCII bytes`) in one write.
pub async fn send<W: AsyncWrite + Unpin>(writer: &mut W, revision: &str) -> Result<()> {
    if !is_valid_revision(revision.as_bytes()) {
        return Err(protocol_err("invalid revision announcement"));
    }
    let len = u8::try_from(revision.len()).map_err(|_| protocol_err("revision length overflow"))?;
    let mut buf = Vec::with_capacity(1 + revision.len());
    buf.push(len);
    buf.extend_from_slice(revision.as_bytes());
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a frozen revision announcement (`Ok(None)` if not a valid announcement).
pub async fn receive<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let len = usize::from(reader.read_u8().await?);
    if len == 0 || len > REVISION_BYTES_MAX {
        return Ok(None);
    }
    let mut bytes = vec![0u8; len];
    reader.read_exact(&mut bytes).await?;
    if !is_valid_revision(&bytes) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Whether `KLEYA_ALLOW_REVISION_MISMATCH=1` is set in the environment.
#[must_use]
pub fn mismatch_allowed() -> bool {
    std::env::var_os(OVERRIDE_ENV).is_some_and(|v| v == "1")
}

/// Decision for a dialer announcing a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Same revision and matched greeting.
    Proceed,
    /// Mismatched revision explicitly allowed by operator override.
    Allowed,
    /// Unrelated dialer; ignore and keep waiting.
    Ignore,
    /// Matched or paired dialer with incompatible revision; refuse connection.
    Refuse,
}

/// Compute revision admission verdict matching Kleya's contract.
#[must_use]
pub fn verdict(
    theirs: Option<&str>,
    local: &str,
    known: bool,
    matched: bool,
    allow: bool,
) -> Verdict {
    if theirs == Some(local) {
        return if matched {
            Verdict::Proceed
        } else {
            Verdict::Ignore
        };
    }
    let theirs_by_greeting = matched && theirs.is_some();
    if !(known || theirs_by_greeting) {
        return Verdict::Ignore;
    }
    if matched && allow {
        Verdict::Allowed
    } else {
        Verdict::Refuse
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revision_encoding_roundtrip_and_non_announcement_detection() -> Result<()> {
        let mut wire = Vec::new();
        send(&mut wire, "0123abcd4567").await?;
        assert_eq!(wire, b"\x0c0123abcd4567");
        assert_eq!(
            receive(&mut &wire[..]).await?.as_deref(),
            Some("0123abcd4567")
        );
        // Length-prefixed JSON frame starts with 0x00 high byte -> None
        assert_eq!(receive(&mut &b"\0\0\0\x02{}"[..]).await?, None);
        assert!(send(&mut Vec::new(), "").await.is_err());
        assert!(send(&mut Vec::new(), &"a".repeat(65)).await.is_err());
        Ok(())
    }
}

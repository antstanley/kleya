//! Both ends must be built from the same revision, and each says which it
//! is before anything else on the control stream.
//!
//! The announcement is one byte of length, 1 to 64, and that many printable
//! ASCII bytes. It is not a frame, so that an end of any later revision can
//! read it whatever has happened to the frames since. THIS ENCODING IS
//! FROZEN: changing it turns the error below into a silent wait. The test
//! `the_announcement_keeps_its_encoding` pins it.
use kleya_core::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The revision this binary is built from, set by `build.rs`.
pub const LOCAL: &str = env!("KLEYA_REVISION");
/// Shown for a recorded service whose announcement cannot be read.
pub const UNKNOWN: &str = "unknown";
/// The close code of a controller that refuses a service of another
/// revision. The reason that goes with it is the controller's revision.
pub const REFUSED: u32 = 3;
const MAX: usize = 64;
const OVERRIDE: &str = "KLEYA_ALLOW_REVISION_MISMATCH";

fn valid(revision: &[u8]) -> bool {
    (1..=MAX).contains(&revision.len()) && revision.iter().all(u8::is_ascii_graphic)
}

pub async fn send(writer: &mut (impl AsyncWrite + Unpin), revision: &str) -> Result<()> {
    if !valid(revision.as_bytes()) {
        return Err(super::wire::protocol());
    }
    let mut bytes = vec![u8::try_from(revision.len()).map_err(|_| super::wire::protocol())?];
    bytes.extend_from_slice(revision.as_bytes());
    // One write, so that the announcement is never sent in part.
    writer.write_all(&bytes).await?;
    Ok(())
}

/// `None` is something other than an announcement, as an end sends that was
/// built before there were announcements. An error is a lost connection.
pub async fn receive(reader: &mut (impl AsyncRead + Unpin)) -> Result<Option<String>> {
    let n = usize::from(reader.read_u8().await?);
    if n == 0 || n > MAX {
        return Ok(None);
    }
    let mut bytes = vec![0; n];
    reader.read_exact(&mut bytes).await?;
    if !valid(&bytes) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// The operator asked to work with a service of another revision.
#[must_use]
pub fn allowed() -> bool {
    allows(std::env::var_os(OVERRIDE).as_deref())
}

/// Only `1` is that word, so that it is never given by accident.
fn allows(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Proceed,
    /// Another revision, and the operator allowed it.
    Allowed,
    /// Not the service this command waits for. It goes on waiting.
    Ignore,
    Refuse,
}

/// What to do with a dial that announced `theirs`.
///
/// `known` is that the transport authenticated the dialer as the service
/// this record is paired with. `matched` is that its greeting frame could be
/// read and names this record's instance and launch nonce, which is all that
/// ties a dialer to a record that is not paired yet. A dialer that is
/// neither is never a reason to end a command, whatever it announces.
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
    // Without a greeting that could be read there is nothing to go on with.
    if matched && allow {
        Verdict::Allowed
    } else {
        Verdict::Refuse
    }
}

/// `allowed` is that the operator already asked to work with another
/// revision. A service is refused all the same only when its greeting
/// cannot be read, and the message does not offer that word again.
#[must_use]
pub fn mismatch(instance: &str, theirs: &str, local: &str, allowed: bool) -> Error {
    let word = if allowed {
        format!("{OVERRIDE}=1 is set, but the greeting of that service cannot be read")
    } else {
        format!("{OVERRIDE}=1 connects anyway")
    };
    Error::Io(std::io::Error::other(format!(
        "the service on {instance} is built from revision {theirs} and this kleya from revision \
         {local}: update the service on the box with kleya remote update {instance}, or use \
         the kleya of its revision ({word})"
    )))
}

pub fn warn(instance: &str, theirs: &str, local: &str) {
    eprintln!(
        "warning: the service on {instance} is built from revision {theirs} and this kleya from \
         revision {local}. Continuing because {OVERRIDE}=1 is set. Commands may fail or misbehave."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_announcement_keeps_its_encoding() -> Result<()> {
        let mut wire = Vec::new();
        send(&mut wire, "0123abcd4567-dirty").await?;
        assert_eq!(wire, b"\x120123abcd4567-dirty");
        assert_eq!(
            receive(&mut &wire[..]).await?.as_deref(),
            Some("0123abcd4567-dirty")
        );
        // A revision read back leaves what follows it on the stream.
        wire.extend_from_slice(b"\0\0\0\x02{}");
        let mut rest = &wire[..];
        receive(&mut rest).await?;
        assert_eq!(rest, b"\0\0\0\x02{}");
        Ok(())
    }

    #[tokio::test]
    async fn what_is_not_an_announcement_is_told_from_a_lost_connection() -> Result<()> {
        // A frame, as an end without announcements sends first, begins with
        // the high byte of its length.
        let frame = b"\0\0\0\x10{\"Hello\":{}}";
        assert_eq!(receive(&mut &frame[..]).await?, None);
        assert_eq!(receive(&mut &[65u8; 66][..]).await?, None);
        assert_eq!(receive(&mut &b"\x02a\n"[..]).await?, None);
        assert_eq!(receive(&mut &b"\x02a "[..]).await?, None);
        assert!(receive(&mut &b""[..]).await.is_err());
        assert!(receive(&mut &b"\x05abc"[..]).await.is_err());
        for bad in ["", "a b", &"a".repeat(65), "caf\u{e9}"] {
            assert!(send(&mut Vec::new(), bad).await.is_err());
        }
        assert!(send(&mut Vec::new(), &"a".repeat(64)).await.is_ok());
        Ok(())
    }

    #[test]
    fn this_build_names_a_revision_that_can_be_announced() {
        assert!(valid(LOCAL.as_bytes()), "{LOCAL}");
        assert_ne!(LOCAL, UNKNOWN);
    }

    #[test]
    fn only_the_awaited_service_ends_a_command() {
        use Verdict::{Allowed, Ignore, Proceed, Refuse};
        let v = |theirs, known, matched, allow| verdict(theirs, "a", known, matched, allow);
        for allow in [false, true] {
            // The same revision goes on as before, greeted or not.
            assert_eq!(v(Some("a"), true, true, allow), Proceed);
            assert_eq!(v(Some("a"), false, true, allow), Proceed);
            assert_eq!(v(Some("a"), true, false, allow), Ignore);
            assert_eq!(v(Some("a"), false, false, allow), Ignore);
            // Another dialer is ignored whatever it announces.
            assert_eq!(v(Some("b"), false, false, allow), Ignore);
            assert_eq!(v(None, false, false, allow), Ignore);
            assert_eq!(v(None, false, true, allow), Ignore);
            // The paired service with a greeting this end cannot read.
            assert_eq!(v(Some("b"), true, false, allow), Refuse);
            assert_eq!(v(None, true, false, allow), Refuse);
        }
        assert_eq!(v(Some("b"), true, true, false), Refuse);
        assert_eq!(v(Some("b"), false, true, false), Refuse);
        assert_eq!(v(Some("b"), true, true, true), Allowed);
        assert_eq!(v(Some("b"), false, true, true), Allowed);
    }

    #[test]
    fn only_one_value_allows_another_revision() {
        use std::ffi::OsStr;
        assert!(allows(Some(OsStr::new("1"))));
        for other in ["", "0", "true", "yes"] {
            assert!(!allows(Some(OsStr::new(other))));
        }
        assert!(!allows(None));
    }

    #[test]
    fn the_error_names_both_revisions_and_the_remedy() {
        let text = mismatch("i-12345678", "aaaa", "bbbb", false).to_string();
        let offer = format!("{OVERRIDE}=1 connects anyway");
        for part in [
            "i-12345678",
            "aaaa",
            "bbbb",
            "update the service",
            offer.as_str(),
        ] {
            assert!(text.contains(part), "{text}");
        }
        // Refused although the operator gave the word: it is not offered
        // again as the way to connect.
        let text = mismatch("i-12345678", "aaaa", "bbbb", true).to_string();
        for part in ["i-12345678", "aaaa", "bbbb", "update the service", "is set"] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!text.contains("connects anyway"), "{text}");
    }
}

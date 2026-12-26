//! The value of a stored secret in memory, its fingerprint, and how the operator enters it.

use kleya_core::{limits::SECRET_BYTES_MAX, Error, Result};
use nix::{
    errno::Errno,
    libc::_POSIX_VDISABLE,
    sys::{
        select::{select, FdSet},
        termios::{
            tcflush, tcgetattr, tcsetattr, FlushArg, LocalFlags, SetArg, SpecialCharacterIndices,
            Termios,
        },
        time::{TimeVal, TimeValLike as _},
    },
    unistd::read,
};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt,
    io::{self, IsTerminal as _},
    os::fd::{AsFd as _, BorrowedFd},
};
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize as _, Zeroizing};

/// Bytes of the random salt of a fingerprint.
const SALT_BYTES: usize = 32;
/// Hexadecimal digits of a fingerprint.
const FINGERPRINT_DIGITS: usize = 16;
/// Longest wait for input before a cancellation is looked at again, in milliseconds.
const INPUT_POLL_MS: i64 = 100;
/// Bytes that one read of the input takes.
const INPUT_CHUNK_BYTES: usize = 1_024;
const _: () = assert!(FINGERPRINT_DIGITS <= 2 * blake3::OUT_LEN && SALT_BYTES == blake3::KEY_LEN);
const _: () = assert!(INPUT_POLL_MS > 0 && INPUT_CHUNK_BYTES > 0);

const CTRL_D: u8 = 0x04;
const BACKSPACE: u8 = 0x08;
const CTRL_U: u8 = 0x15;
const DELETE: u8 = 0x7f;

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Value of a secret: 1 to `SECRET_BYTES_MAX` printable ASCII characters without spaces.
///
/// It is wiped when it is dropped, and neither its debug output nor any error shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(Zeroizing<String>);

impl SecretValue {
    /// Check what the operator entered. The error never repeats it.
    pub fn new(raw: &[u8]) -> Result<Self> {
        if raw.is_empty() {
            return Err(invalid("the value is empty; nothing was stored"));
        }
        if raw.len() > SECRET_BYTES_MAX {
            return Err(too_long());
        }
        if raw.contains(&b'\n') {
            return Err(several_lines());
        }
        if !raw.iter().all(u8::is_ascii_graphic) {
            return Err(invalid(
                "the value has a space or another character that is not printable ASCII; nothing \
                 was stored",
            ));
        }
        let text = std::str::from_utf8(raw).map_err(|_| invalid("the value is not ASCII"))?;
        assert!((1..=SECRET_BYTES_MAX).contains(&text.len()));
        Ok(Self(Zeroizing::new(text.to_owned())))
    }

    /// The value itself, for its store and the environment of a program only.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

fn too_long() -> Error {
    invalid(format!(
        "the value has more than {SECRET_BYTES_MAX} characters; nothing was stored"
    ))
}

fn several_lines() -> Error {
    invalid(
        "the value has more than one line; nothing was stored. A terminal can break a long value \
         into lines when it is copied",
    )
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(..)")
    }
}

impl Serialize for SecretValue {
    fn serialize<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        to.serialize_str(self.expose())
    }
}

impl<'de> Deserialize<'de> for SecretValue {
    fn deserialize<D: Deserializer<'de>>(from: D) -> std::result::Result<Self, D::Error> {
        let raw = Zeroizing::new(String::deserialize(from)?);
        Self::new(raw.as_bytes()).map_err(D::Error::custom)
    }
}

fn is_hex(raw: &str, digits: usize) -> bool {
    raw.len() == digits
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Says which stored value is meant, without helping to guess it: 16 hexadecimal digits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretFingerprint(String);

impl SecretFingerprint {
    /// The fingerprint of `value` under `salt`.
    #[must_use]
    pub fn of(value: &SecretValue, salt: &Salt) -> Self {
        let digest = blake3::keyed_hash(&salt.0, value.expose().as_bytes());
        let mut digits = digest.to_hex().to_string();
        digits.truncate(FINGERPRINT_DIGITS);
        assert!(is_hex(&digits, FINGERPRINT_DIGITS));
        Self(digits)
    }

    /// Borrow the digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecretFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for SecretFingerprint {
    type Error = &'static str;
    fn try_from(raw: String) -> std::result::Result<Self, Self::Error> {
        if is_hex(&raw, FINGERPRINT_DIGITS) {
            Ok(Self(raw))
        } else {
            Err("not a fingerprint")
        }
    }
}

impl From<SecretFingerprint> for String {
    fn from(value: SecretFingerprint) -> Self {
        value.0
    }
}

/// Random key of a fingerprint. Each time that a secret is stored it gets a new one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Salt([u8; SALT_BYTES]);

impl Salt {
    /// A new one from the operating system.
    pub fn random() -> Result<Self> {
        let mut bytes = [0; SALT_BYTES];
        aws_lc_rs::rand::fill(&mut bytes)
            .map_err(|_| Error::Io(io::Error::other("no random numbers are available")))?;
        Ok(Self(bytes))
    }
}

impl TryFrom<String> for Salt {
    type Error = &'static str;
    fn try_from(raw: String) -> std::result::Result<Self, Self::Error> {
        let mut bytes = [0; SALT_BYTES];
        if !is_hex(&raw, 2 * SALT_BYTES) || hex::decode_to_slice(&raw, &mut bytes).is_err() {
            return Err("not a salt");
        }
        Ok(Self(bytes))
    }
}

impl From<Salt> for String {
    fn from(value: Salt) -> Self {
        hex::encode(value.0)
    }
}

/// The modes of a terminal that does not show what is typed. Dropping it restores them.
///
/// Lines are not collected by the terminal, which would cut them at 4,096 bytes on Linux and
/// 1,024 on macOS. An interrupt still sends its signal, and `kleya` catches that. Suspending is
/// off, because the shell would show what is typed after `fg`, and so is the key that quits,
/// because nothing would restore the modes after its signal.
struct Unseen<'a> {
    terminal: BorrowedFd<'a>,
    before: Termios,
}

impl<'a> Unseen<'a> {
    fn enter(terminal: BorrowedFd<'a>) -> io::Result<Self> {
        let before = tcgetattr(terminal)?;
        let mut modes = before.clone();
        let hidden = LocalFlags::ECHO
            | LocalFlags::ECHOE
            | LocalFlags::ECHOK
            | LocalFlags::ECHONL
            | LocalFlags::ICANON
            | LocalFlags::IEXTEN;
        modes.local_flags.remove(hidden);
        modes.local_flags.insert(LocalFlags::ISIG);
        modes.control_chars[SpecialCharacterIndices::VSUSP as usize] = _POSIX_VDISABLE;
        modes.control_chars[SpecialCharacterIndices::VQUIT as usize] = _POSIX_VDISABLE;
        modes.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        modes.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        // What was typed before the question does not count, and has been shown.
        tcsetattr(terminal, SetArg::TCSAFLUSH, &modes)?;
        Ok(Self { terminal, before })
    }
}

impl Drop for Unseen<'_> {
    fn drop(&mut self) {
        // The rest of a value that was refused must not reach the shell, which would run it.
        let _ = tcflush(self.terminal, FlushArg::TCIFLUSH);
        let _ = tcsetattr(self.terminal, SetArg::TCSAFLUSH, &self.before);
    }
}

/// What has been entered up to now. Never longer than one byte more than a value can be.
struct Entered {
    bytes: Zeroizing<Vec<u8>>,
    is_too_long: bool,
}

impl Entered {
    fn new() -> Self {
        // With all its room at the start, because growing leaves copies behind.
        let bytes = Zeroizing::new(Vec::with_capacity(SECRET_BYTES_MAX));
        Self {
            bytes,
            is_too_long: false,
        }
    }

    fn push(&mut self, byte: u8) {
        if self.bytes.len() == SECRET_BYTES_MAX {
            self.is_too_long = true;
        } else {
            self.bytes.push(byte);
        }
    }

    fn finish(self) -> Result<SecretValue> {
        if self.is_too_long {
            return Err(too_long());
        }
        SecretValue::new(&self.bytes)
    }
}

/// Wait up to [`INPUT_POLL_MS`] for input. `false` if there was none.
fn is_readable(from: BorrowedFd<'_>) -> io::Result<bool> {
    let mut wait = TimeVal::milliseconds(INPUT_POLL_MS);
    let mut readable = FdSet::new();
    readable.insert(from);
    match select(None, &mut readable, None, None, &mut wait) {
        Ok(count) => Ok(count > 0),
        Err(Errno::EINTR) => Ok(false),
        Err(errno) => Err(errno.into()),
    }
}

/// Read once. `None` if the call was interrupted, and nothing at the end of the input.
fn read_chunk(
    from: BorrowedFd<'_>,
    chunk: &mut [u8; INPUT_CHUNK_BYTES],
) -> io::Result<Option<usize>> {
    match read(from, chunk) {
        Ok(count) => Ok(Some(count)),
        Err(Errno::EINTR | Errno::EAGAIN) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Ask with `ask` and read one line that is not shown. More input right behind it means that a
/// value of several lines was pasted, and is refused.
fn read_unseen(
    terminal: BorrowedFd<'_>,
    ask: impl FnOnce() -> Result<()>,
    cancel: &CancellationToken,
) -> Result<SecretValue> {
    let _unseen = Unseen::enter(terminal)?;
    // Only now, because whoever sees the question can begin to type.
    ask()?;
    let mut entered = Entered::new();
    let mut chunk = Zeroizing::new([0; INPUT_CHUNK_BYTES]);
    let mut has_ended = false;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        if !is_readable(terminal)? {
            if has_ended {
                return entered.finish();
            }
            continue;
        }
        let Some(count) = read_chunk(terminal, &mut chunk)? else {
            continue;
        };
        // The terminal has gone away.
        if count == 0 {
            return Err(Error::UserAborted);
        }
        for &byte in &chunk[..count] {
            match byte {
                b'\r' | b'\n' => has_ended = true,
                _ if has_ended => return Err(several_lines()),
                CTRL_D => return Err(Error::UserAborted),
                BACKSPACE | DELETE => drop(entered.bytes.pop()),
                CTRL_U => {
                    entered.bytes.zeroize();
                    entered.is_too_long = false;
                }
                _ => entered.push(byte),
            }
        }
    }
}

/// Read the whole input, which is one line with or without a line feed at its end.
fn read_piped(from: BorrowedFd<'_>, cancel: &CancellationToken) -> Result<SecretValue> {
    let mut entered = Entered::new();
    let mut chunk = Zeroizing::new([0; INPUT_CHUNK_BYTES]);
    let mut has_ended = false;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        if !is_readable(from)? {
            continue;
        }
        let Some(count) = read_chunk(from, &mut chunk)? else {
            continue;
        };
        if count == 0 {
            return entered.finish();
        }
        for &byte in &chunk[..count] {
            match byte {
                _ if has_ended => return Err(several_lines()),
                b'\n' => has_ended = true,
                _ => entered.push(byte),
            }
        }
        if entered.is_too_long {
            return Err(too_long());
        }
    }
}

/// Read a value from stdin: after `ask` and without showing it if that is a terminal, or else to
/// its end.
pub(super) fn read_value(
    ask: impl FnOnce() -> Result<()>,
    cancel: &CancellationToken,
) -> Result<SecretValue> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        read_unseen(stdin.as_fd(), ask, cancel)
    } else {
        read_piped(stdin.as_fd(), cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::{pty::openpty, sys::termios::cfmakeraw, unistd::write};
    use std::{
        os::fd::{AsRawFd as _, OwnedFd},
        thread,
        time::Duration,
    };

    const MARKER: &str = "marker-value-0815";

    fn value(raw: &[u8]) -> Result<SecretValue> {
        SecretValue::new(raw)
    }

    fn piped(input: &[u8]) -> Result<SecretValue> {
        let (from, to) = io::pipe().unwrap();
        let input = input.to_vec();
        let writer = thread::spawn(move || {
            // A reader that refuses early closes the pipe.
            let _ = io::Write::write_all(&mut { to }, &input);
        });
        let outcome = read_piped(from.as_fd(), &CancellationToken::new());
        drop(from);
        writer.join().unwrap();
        outcome
    }

    /// Type `input` in parts, with a pause after each, and return what was read and shown.
    fn typed(parts: &[&[u8]]) -> (Result<SecretValue>, Vec<u8>) {
        let pty = openpty(None, None).unwrap();
        let before = tcgetattr(&pty.slave).unwrap();
        let reader: thread::JoinHandle<(Result<SecretValue>, OwnedFd)> = {
            let slave = pty.slave.try_clone().unwrap();
            thread::spawn(move || {
                let ask = || {
                    let modes = tcgetattr(&slave).unwrap().local_flags;
                    assert!(!modes.contains(LocalFlags::ECHO), "asked while it is shown");
                    Ok(())
                };
                let outcome = read_unseen(slave.as_fd(), ask, &CancellationToken::new());
                (outcome, slave)
            })
        };
        while tcgetattr(&pty.slave).unwrap() == before && !reader.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }
        for part in parts {
            for some in part.chunks(256) {
                assert_eq!(write(&pty.master, some).unwrap(), some.len());
                thread::sleep(Duration::from_millis(5));
            }
        }
        let (outcome, slave) = reader.join().unwrap();
        assert_eq!(tcgetattr(&slave).unwrap(), before, "the modes are restored");
        // Nothing is left for the shell.
        let mut raw = before;
        cfmakeraw(&mut raw);
        tcsetattr(&slave, SetArg::TCSANOW, &raw).unwrap();
        assert!(!is_readable(slave.as_fd()).unwrap());
        let mut shown = Vec::new();
        if is_readable(pty.master.as_fd()).unwrap() {
            shown.resize(4_096, 0);
            let count = read(&pty.master, &mut shown).unwrap();
            shown.truncate(count);
        }
        assert!(pty.master.as_raw_fd() >= 0);
        (outcome, shown)
    }

    #[test]
    fn a_value_is_printable_ascii_within_its_limit() {
        for (length, is_valid) in [
            (0, false),
            (1, true),
            (SECRET_BYTES_MAX - 1, true),
            (SECRET_BYTES_MAX, true),
            (SECRET_BYTES_MAX + 1, false),
        ] {
            assert_eq!(value(&vec![b'x'; length]).is_ok(), is_valid, "{length}");
        }
        for bad in ["a b", "a\tb", "a\nb", "a\n", "ä", "a\0", "\u{7f}", " "] {
            assert!(value(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert_eq!(value(b"!~\"\\").unwrap().expose(), "!~\"\\");
    }

    #[test]
    fn neither_debug_output_nor_an_error_shows_a_value() {
        let shown = format!("{:?}", value(MARKER.as_bytes()).unwrap());
        assert_eq!(shown, "SecretValue(..)");
        for bad in [format!("{MARKER} x"), format!("{MARKER}\nx")] {
            let text = value(bad.as_bytes()).unwrap_err().to_string();
            assert!(!text.contains("marker"), "{text}");
            let json = serde_json::to_string(&bad).unwrap();
            let text = serde_json::from_str::<SecretValue>(&json)
                .unwrap_err()
                .to_string();
            assert!(!text.contains("marker"), "{text}");
        }
    }

    #[test]
    fn a_fingerprint_depends_on_the_salt() {
        let secret = value(MARKER.as_bytes()).unwrap();
        let (one, two) = (Salt::random().unwrap(), Salt::random().unwrap());
        let of = |salt| SecretFingerprint::of(&secret, salt);
        assert_eq!(of(&one), of(&one));
        assert_ne!(of(&one), of(&two));
        assert_eq!(of(&one).as_str().len(), FINGERPRINT_DIGITS);
        for bad in [
            "",
            "3f2a91c04b1d7e5",
            "3f2a91c04b1d7e555",
            "3F2A91C04B1D7E55",
        ] {
            assert!(SecretFingerprint::try_from(bad.to_owned()).is_err());
        }
        for digits in [63, 65] {
            assert!(Salt::try_from("0".repeat(digits)).is_err());
        }
        assert!(Salt::try_from("0".repeat(64)).is_ok());
    }

    #[test]
    fn one_line_comes_through_a_pipe() {
        for input in [MARKER.to_owned(), format!("{MARKER}\n")] {
            assert_eq!(piped(input.as_bytes()).unwrap().expose(), MARKER);
        }
        let most = vec![b'x'; SECRET_BYTES_MAX];
        assert!(piped(&most).is_ok());
        assert!(piped(&[&most[..], b"\n"].concat()).is_ok());
        for bad in [
            &b""[..],
            b"\n",
            b"a\nb",
            b"a\n\n",
            b"a\r\n",
            b" a",
            &[&most[..], b"x"].concat(),
            &[&most[..], b"x\n"].concat(),
            &vec![b'x'; 100_000],
        ] {
            assert!(piped(bad).is_err(), "{} bytes", bad.len());
        }
    }

    #[test]
    fn a_terminal_does_not_show_what_is_typed() {
        let (outcome, shown) = typed(&[MARKER.as_bytes(), b"\r"]);
        assert_eq!(outcome.unwrap().expose(), MARKER);
        assert!(shown.is_empty(), "{shown:?}");
    }

    #[test]
    fn a_terminal_takes_the_longest_value_and_no_longer_one() {
        let most = vec![b'x'; SECRET_BYTES_MAX];
        let (outcome, _) = typed(&[&most, b"\n"]);
        assert_eq!(outcome.unwrap().expose().len(), SECRET_BYTES_MAX);
        let (outcome, _) = typed(&[&most, b"x\n"]);
        assert!(outcome.unwrap_err().to_string().contains("more than 8192"));
    }

    #[test]
    fn a_pasted_value_of_two_lines_is_refused_as_a_whole() {
        let (outcome, shown) = typed(&[b"first\nrm -rf x\n"]);
        assert!(outcome
            .unwrap_err()
            .to_string()
            .contains("more than one line"));
        assert!(shown.is_empty(), "{shown:?}");
    }

    #[test]
    fn a_typed_value_can_be_corrected_or_given_up() {
        let (outcome, _) = typed(&[b"wrong\x15marx\x7fker\r"]);
        assert_eq!(outcome.unwrap().expose(), "marker");
        let (outcome, _) = typed(&[b"marker\x04"]);
        assert!(matches!(outcome, Err(Error::UserAborted)));
        // The keys that quit and suspend are no signals here, which would skip the restoring.
        for key in [&b"mar\x1cker\r"[..], b"mar\x1aker\r"] {
            let (outcome, _) = typed(&[key]);
            assert!(matches!(outcome, Err(Error::ConfigInvalid { .. })));
        }
    }

    #[test]
    fn an_interrupt_ends_the_wait() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (from, _to) = io::pipe().unwrap();
        let outcome = read_piped(from.as_fd(), &cancel);
        assert!(matches!(outcome, Err(Error::UserAborted)));
        let pty = openpty(None, None).unwrap();
        let before = tcgetattr(&pty.slave).unwrap();
        let outcome = read_unseen(pty.slave.as_fd(), || Ok(()), &cancel);
        assert!(matches!(outcome, Err(Error::UserAborted)));
        assert_eq!(tcgetattr(&pty.slave).unwrap(), before);
    }
}

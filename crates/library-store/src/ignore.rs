//! The lines of Kleya in an ignore file of a project.

use crate::tree::Found;
use node_core::library::{limits::LIBRARY_GITIGNORE_BYTES_MAX, LibraryCause};
use serde::{Deserialize, Serialize};

/// What Kleya added to an ignore file, or wrote into a new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IgnoreRecord {
    pub lines: String,
    /// Whether the last line before them had no end and got one.
    pub is_joined: bool,
}

/// Lines with which an ignore file hides itself.
const SELF: [&[u8]; 4] = [b".gitignore", b"/.gitignore", b"*", b"/*"];

impl IgnoreRecord {
    /// What is to be added to a file with the contents `now`.
    pub fn new(lines: &str, now: &[u8]) -> Self {
        debug_assert!(lines.ends_with('\n'));
        Self {
            lines: lines.to_owned(),
            is_joined: now.last().is_some_and(|last| *last != b'\n'),
        }
    }

    /// The bytes to append.
    pub fn added(&self) -> Vec<u8> {
        let joint = if self.is_joined { "\n" } else { "" };
        format!("{joint}{}", self.lines).into_bytes()
    }

    fn position(&self, now: &[u8]) -> Option<usize> {
        let lines = self.lines.as_bytes();
        let mut starts = (0..now.len()).filter(|at| *at == 0 || now[*at - 1] == b'\n');
        starts.find(|at| now[*at..].starts_with(lines))
    }

    pub fn is_in(&self, now: &[u8]) -> bool {
        self.position(now).is_some()
    }

    /// The contents without the lines, as they were before.
    pub fn removed_from(&self, now: &[u8]) -> Vec<u8> {
        let Some(at) = self.position(now) else {
            return now.to_vec();
        };
        let (mut before, after) = (&now[..at], &now[at + self.lines.len()..]);
        // Somebody may have gone on after our lines, and then needs the end of the line.
        if self.is_joined && after.is_empty() {
            before = before.strip_suffix(b"\n").unwrap_or(before);
        }
        [before, after].concat()
    }

    /// Whether the lines hide `name` in their directory.
    pub fn hides(&self, name: &str) -> bool {
        self.lines
            .lines()
            .any(|line| line.strip_prefix('/') == Some(name))
    }
}

/// The contents of an ignore file that Kleya did not write, if it may add lines to them. A file
/// that does not hide itself is one that somebody may commit.
pub fn usable(found: &Found) -> Result<&[u8], LibraryCause> {
    let bytes = match found {
        Found::Absent => return Ok(b""),
        Found::File { bytes, .. } => bytes,
        Found::Large { .. } => return Err(LibraryCause::Size),
        Found::Refused(cause) => return Err(*cause),
    };
    if bytes.len() > LIBRARY_GITIGNORE_BYTES_MAX {
        return Err(LibraryCause::Size);
    }
    let lines = || {
        bytes
            .split(|byte| *byte == b'\n')
            .map(<[u8]>::trim_ascii_end)
    };
    // Git keeps a space at the begin of a line, which then hides something else.
    // A line with `!` could show it again, so nobody has to know the whole syntax of Git here.
    let is_hidden = lines().any(|line| SELF.contains(&line));
    if is_hidden && !lines().any(|line| line.starts_with(b"!")) {
        return Ok(bytes);
    }
    Err(LibraryCause::Exists)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINES: &str = "# begin\n/a\n/.gitignore\n# end\n";

    #[test]
    fn a_file_has_its_bytes_again_without_the_lines() {
        for now in ["", "x\n", "x", ".gitignore\nx", "\n", "\n\n"] {
            let record = IgnoreRecord::new(LINES, now.as_bytes());
            assert!(!record.is_in(now.as_bytes()));
            assert_eq!(record.removed_from(now.as_bytes()), now.as_bytes());
            let mut with = now.as_bytes().to_vec();
            with.extend(record.added());
            assert!(record.is_in(&with), "{now:?}");
            assert_eq!(record.removed_from(&with), now.as_bytes(), "{now:?}");
            // What somebody writes after them stays a line of its own.
            with.extend(b"mine\n");
            let left = String::from_utf8(record.removed_from(&with)).unwrap();
            assert!(left.lines().eq(now.lines().chain(["mine"])), "{left:?}");
        }
        let record = IgnoreRecord::new(LINES, b"");
        assert!(
            !record.is_in(format!("x{LINES}").as_bytes()),
            "no line begins there"
        );
        assert!(record.hides("a") && !record.hides("b") && !record.hides("# end"));
    }

    #[test]
    fn only_a_file_that_hides_itself_gets_lines() {
        let file = |text: &str| Found::File {
            bytes: text.into(),
            mode: 0o644,
        };
        for text in ["*", "a\n.gitignore", "/.gitignore\r\nb\n", "a\n/*\n"] {
            assert_eq!(usable(&file(text)), Ok(text.as_bytes()));
        }
        for text in ["", "a\n", "*\n!a\n", "# *\n", " *\n", "*.gitignore\n"] {
            assert_eq!(usable(&file(text)), Err(LibraryCause::Exists), "{text}");
        }
        assert_eq!(usable(&Found::Absent), Ok(&b""[..]));
        for (length, is_usable) in [
            (LIBRARY_GITIGNORE_BYTES_MAX - 1, true),
            (LIBRARY_GITIGNORE_BYTES_MAX, true),
            (LIBRARY_GITIGNORE_BYTES_MAX + 1, false),
        ] {
            let text = format!("*\n{}", "x".repeat(length - 2));
            assert_eq!(usable(&file(&text)).is_ok(), is_usable, "{length}");
        }
        let large = Found::Large { size: 1, mode: 0 };
        assert_eq!(usable(&large), Err(LibraryCause::Size));
        let refused = Found::Refused(LibraryCause::Path);
        assert_eq!(usable(&refused), Err(LibraryCause::Path));
    }
}

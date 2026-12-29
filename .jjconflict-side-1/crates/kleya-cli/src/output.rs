//! The only module that writes Kleya's own text to stdout and stderr.
//!
//! Every function escapes what could control the terminal, except [`raw`] and the two process
//! streams. Clippy denies the print macros and every other use of the standard streams.

#![allow(clippy::disallowed_methods)] // The other modules print through this one.

use kleya_core::{display_text::Escaped, Error, Result};
use std::{
    fmt::Display,
    io::{self, IsTerminal as _, Write},
};

/// Print one line of a result on stdout.
pub fn line(text: impl Display) -> Result<()> {
    write_line(&mut io::stdout().lock(), text)
}

/// Where a command prints the lines of its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Results {
    Stdout,
    /// For a command whose stdout carries one JSON document.
    Stderr,
}

impl Results {
    /// Where the lines go with or without `--json`.
    #[must_use]
    pub fn beside(json: bool) -> Self {
        if json {
            Self::Stderr
        } else {
            Self::Stdout
        }
    }

    /// Print one line of a result. On stderr it is a message, and is dropped like one.
    pub fn line(self, text: impl Display) -> Result<()> {
        match self {
            Self::Stdout => line(text),
            Self::Stderr => {
                hint(text);
                Ok(())
            }
        }
    }
}

/// Print one row of a list on stdout. A tab or line feed in a field stays in its column.
pub fn row(fields: &[&dyn Display]) -> Result<()> {
    write_row(&mut io::stdout().lock(), fields)
}

/// Print text of several lines on stdout, as it is apart from the escapes.
///
/// In a JSON document the escapes stand for the same characters, so a parser restores them.
pub fn document(text: &str) -> Result<()> {
    write_document(&mut io::stdout().lock(), text)
}

/// Print text of the operator's own files and programs on stdout, without any escape.
pub fn raw(text: &str) -> Result<()> {
    write_whole(&mut io::stdout().lock(), text)
}

/// Print one line for the operator on stderr.
///
/// One that cannot be written is dropped, like a log line: what the command does next can matter
/// more, for example the record of a Node that was just launched.
pub fn hint(text: impl Display) {
    let _ = write_line(&mut io::stderr().lock(), text);
}

/// Print a question on stderr and leave the cursor behind it.
pub fn prompt(text: impl Display) -> Result<()> {
    write_whole(&mut io::stderr().lock(), &Escaped::new(text).to_string())
}

/// Print what clap has to say: help and versions on stdout, usage errors on stderr.
pub fn usage(error: &clap::Error) -> Result<()> {
    let text = error.render().to_string();
    if error.use_stderr() {
        write_document(&mut io::stderr().lock(), &text)
    } else {
        write_document(&mut io::stdout().lock(), &text)
    }
}

/// Print a usage error without anything that was typed, because that can be a secret.
pub fn usage_without_input(error: &clap::Error) -> Result<()> {
    use clap::error::{ContextKind, ContextValue};
    let reason = error
        .kind()
        .as_str()
        .unwrap_or("the command line is not valid");
    let usage = match error.get(ContextKind::Usage) {
        Some(ContextValue::StyledStr(usage)) => format!("\n{usage}\n"),
        _ => String::new(),
    };
    let text = format!(
        "error: {reason}\n\nWhat was typed is not repeated, because it can be a secret. If it was \
         one, it is now in the\nhistory of the shell.\n{usage}\nFor more information, try \
         '--help'.\n"
    );
    write_document(&mut io::stderr().lock(), &text)
}

/// The stdout of a process that runs elsewhere. Its bytes are passed through unchanged.
#[must_use]
pub fn process_stdout() -> tokio::io::Stdout {
    tokio::io::stdout()
}

/// The stderr of a process that runs elsewhere. Its bytes are passed through unchanged.
#[must_use]
pub fn process_stderr() -> tokio::io::Stderr {
    tokio::io::stderr()
}

/// Whether stdout is a terminal.
#[must_use]
pub fn stdout_is_terminal() -> bool {
    io::stdout().is_terminal()
}

/// Whether stderr is a terminal.
#[must_use]
pub fn stderr_is_terminal() -> bool {
    io::stderr().is_terminal()
}

fn write_line(to: &mut impl Write, text: impl Display) -> Result<()> {
    let line = format!("{}\n", Escaped::new(text));
    assert_eq!(line.matches('\n').count(), 1);
    write_whole(to, &line)
}

fn write_row(to: &mut impl Write, fields: &[&dyn Display]) -> Result<()> {
    assert!(!fields.is_empty());
    let fields: Vec<_> = fields
        .iter()
        .map(|field| Escaped::new(field).to_string())
        .collect();
    let row = fields.join("\t") + "\n";
    assert_eq!(row.matches('\t').count(), fields.len() - 1);
    write_whole(to, &row)
}

fn write_document(to: &mut impl Write, text: &str) -> Result<()> {
    write_whole(to, &Escaped::lines(text).to_string())
}

/// Write and flush, so that a reader that has gone away is noticed here.
fn write_whole(to: &mut impl Write, text: &str) -> Result<()> {
    let written = to.write_all(text.as_bytes()).and_then(|()| to.flush());
    written.map_err(|e| unwritable(&e))
}

/// The error of output that is lost. What the command did before that is not undone.
pub(crate) fn unwritable(error: &io::Error) -> Error {
    let message = format!("cannot write the output: {error}");
    Error::Io(io::Error::new(error.kind(), message))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;
    use kleya_core::display_text::is_unsafe;

    /// Every character that is escaped, and ordinary text around them.
    fn hostile() -> String {
        let all = ('\0'..='\u{2100}').filter(|c| is_unsafe(*c));
        format!("שלום{}مرحبا\u{200f} नमस्ते", all.collect::<String>())
    }

    fn written(write: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> String {
        let mut bytes = Vec::new();
        write(&mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn a_line_stays_one_line() {
        let shown = written(|to| write_line(to, format_args!("reason: {}", hostile())));
        let text = shown.strip_suffix('\n').unwrap();
        assert!(!text.contains(is_unsafe), "{text:?}");
        assert!(text.starts_with("reason: שלום\\u0000") && text.ends_with("مرحبا\u{200f} नमस्ते"));
        assert_eq!(written(|to| write_line(to, "")), "\n");
    }

    #[test]
    fn a_row_has_one_tab_between_two_fields() {
        let value = hostile();
        let shown = written(|to| write_row(to, &[&value, &"", &7, &value]));
        let row = shown.strip_suffix('\n').unwrap();
        let fields: Vec<_> = row.split('\t').collect();
        assert_eq!(fields.len(), 4);
        assert_eq!((fields[1], fields[2]), ("", "7"));
        assert_eq!(fields[0], fields[3]);
        assert!(!fields[0].contains(is_unsafe), "{row:?}");
    }

    #[test]
    fn a_json_document_parses_to_the_same_value() {
        let value = serde_json::json!({
            "hostile": hostile(),
            "backslashes": ["\\\u{9b}", "\\\\\u{202e}", "\\u009b", "a\\\nb"],
            "key \u{85}\u{2028}": "\u{7f}\"",
        });
        for json in [
            serde_json::to_string_pretty(&value).unwrap(),
            serde_json::to_string(&value).unwrap(),
        ] {
            let shown = written(|to| write_document(to, &json));
            let unexpected = shown.chars().find(|c| is_unsafe(*c) && *c != '\n');
            assert_eq!(unexpected, None);
            let back: serde_json::Value = serde_json::from_str(&shown).unwrap();
            assert_eq!(back, value);
        }
    }

    #[test]
    fn a_document_without_unsafe_characters_is_unchanged() {
        let armor = "-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----\n";
        assert_eq!(written(|to| write_document(to, armor)), armor);
    }

    /// A stream whose reader has gone away: at once, or once the text is flushed.
    struct Closed {
        takes: bool,
    }

    impl Write for Closed {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.takes {
                return Ok(bytes.len());
            }
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_failed_write_is_an_io_error() {
        for takes in [false, true] {
            let to = &mut Closed { takes };
            for outcome in [
                write_line(to, "a"),
                write_row(to, &[&"a", &"b"]),
                write_document(to, "a\n"),
                write_whole(to, "a"),
            ] {
                let lost = outcome.unwrap_err();
                assert_eq!(code_for(&lost), 74);
                assert!(lost.to_string().contains("cannot write the output"));
            }
        }
    }
}

//! Text made safe for a terminal: characters that control it are shown as visible escapes.
//!
//! The rules are in `.specs/design-guidelines.md`, "Text from other hosts". Nothing here opens a
//! stream: [`Escaped`] changes how a value is displayed, and [`EscapedWriter`] what reaches the
//! writer it wraps.

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    fmt::{self, Write as _},
    io,
};

/// Whether `c` can move the cursor, start a terminal sequence, break a line or change the order
/// in which other text is read.
#[must_use]
pub const fn is_unsafe(c: char) -> bool {
    matches!(
        c,
        '\0'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

// Four hexadecimal digits hold every escaped character.
const _: () = assert!(!is_unsafe('\u{ffff}') && !is_unsafe('\u{10000}'));

/// Displays a value with every unsafe character as `\n`, `\r`, `\t` or `\u001b`.
#[derive(Debug, Clone, Copy)]
pub struct Escaped<T> {
    value: T,
    keep_line_feeds: bool,
}

impl<T: fmt::Display> Escaped<T> {
    /// One line of text. A line feed in `value` is escaped too.
    pub const fn new(value: T) -> Self {
        Self {
            value,
            keep_line_feeds: false,
        }
    }

    /// Text of several lines, in which line feeds keep their meaning.
    pub const fn lines(value: T) -> Self {
        Self {
            value,
            keep_line_feeds: true,
        }
    }
}

impl<T: fmt::Display> fmt::Display for Escaped<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut escaping = Escaping {
            inner: f,
            keep_line_feeds: self.keep_line_feeds,
        };
        write!(escaping, "{}", self.value)
    }
}

/// Escapes what is formatted into it.
struct Escaping<'a, W> {
    inner: &'a mut W,
    keep_line_feeds: bool,
}

impl<W: fmt::Write> fmt::Write for Escaping<'_, W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut safe_from = 0;
        for (at, c) in text.char_indices() {
            if !is_unsafe(c) || (c == '\n' && self.keep_line_feeds) {
                continue;
            }
            self.inner.write_str(&text[safe_from..at])?;
            match c {
                '\n' => self.inner.write_str("\\n")?,
                '\r' => self.inner.write_str("\\r")?,
                '\t' => self.inner.write_str("\\t")?,
                _ => write!(self.inner, "\\u{:04x}", u32::from(c))?,
            }
            safe_from = at + c.len_utf8();
        }
        assert!(safe_from <= text.len());
        self.inner.write_str(&text[safe_from..])
    }
}

/// Escapes each `write` as one record: a final line feed is kept, every other one is escaped.
///
/// A log formatter writes each event with one call, so that an event is one line. Bytes that are
/// not valid UTF-8 are shown as U+FFFD.
#[derive(Debug)]
pub struct EscapedWriter<W> {
    inner: W,
}

impl<W: io::Write> EscapedWriter<W> {
    /// Write to `inner` what is safe to show.
    pub const fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: io::Write> io::Write for EscapedWriter<W> {
    fn write(&mut self, record: &[u8]) -> io::Result<usize> {
        let (text, end) = match record.split_last() {
            Some((b'\n', text)) => (text, "\n"),
            _ => (record, ""),
        };
        let line = format!("{}{end}", Escaped::new(String::from_utf8_lossy(text)));
        assert_eq!(line.matches('\n').count(), end.len());
        // One call, so that the lines of two processes do not mix.
        self.inner.write_all(line.as_bytes())?;
        Ok(record.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    /// One record too. The default would make one of every value and of the text between them.
    fn write_fmt(&mut self, record: fmt::Arguments<'_>) -> io::Result<()> {
        self.write_all(record.to_string().as_bytes())
    }
}

/// Let a panic report itself through the writer that `open` returns.
///
/// The message of a failed assertion or a bad index can quote text from another host, and the
/// standard library writes it to stderr as it is.
pub fn escape_panics<W: io::Write + 'static>(open: fn() -> EscapedWriter<W>) {
    std::panic::set_hook(Box::new(move |panic| {
        let message = panic.payload_as_str().unwrap_or("no message");
        let place = panic
            .location()
            .map_or_else(String::new, |l| format!(" at {l}"));
        let mut writer = open();
        // A report that cannot be written is dropped, like a log line.
        let _ = io::Write::write_fmt(&mut writer, format_args!("panicked{place}: {message}\n"));
        let backtrace = Backtrace::capture();
        if backtrace.status() == BacktraceStatus::Captured {
            for line in backtrace.to_string().lines() {
                let _ = io::Write::write_fmt(&mut writer, format_args!("{line}\n"));
            }
        }
    }));
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// Ordinary text: Hebrew, Arabic with a mark, Persian with a non-joiner, Hindi, Japanese, a
    /// joined emoji, accents and a backslash.
    const ORDINARY: &str = "שלום \u{200f}مرحبا\u{61c} می\u{200c}خواهم नमस्ते こんにちは 👩\u{200d}💻 \u{200e}é \\n C:\\new";

    /// Every character that the rule names, from its table and not from the code.
    fn unsafe_characters() -> Vec<char> {
        let ranges = [
            0..=0x1f,
            0x7f..=0x7f,
            0x80..=0x9f,
            0x2028..=0x202e,
            0x2066..=0x2069,
        ];
        let all = ranges.into_iter().flatten();
        all.map(|code| char::from_u32(code).unwrap()).collect()
    }

    #[test]
    fn each_range_is_escaped_from_its_first_to_its_last_character() {
        for c in unsafe_characters() {
            let expected = match c {
                '\n' => "\\n".to_owned(),
                '\r' => "\\r".to_owned(),
                '\t' => "\\t".to_owned(),
                _ => format!("\\u{:04x}", u32::from(c)),
            };
            assert_eq!(
                Escaped::new(format!("a{c}b")).to_string(),
                format!("a{expected}b")
            );
        }
        let edges = "\u{20}\u{7e}\u{a0}\u{2027}\u{202f}\u{2065}\u{206a}";
        assert_eq!(Escaped::new(edges).to_string(), edges);
        assert_eq!(Escaped::new("\u{1b}[2J").to_string(), "\\u001b[2J");
    }

    #[test]
    fn only_the_named_characters_are_escaped() {
        let count = ('\0'..=char::MAX).filter(|c| is_unsafe(*c)).count();
        assert_eq!(count, unsafe_characters().len());
        assert!(unsafe_characters().into_iter().all(is_unsafe));
    }

    #[test]
    fn ordinary_text_is_unchanged() {
        assert_eq!(Escaped::new(ORDINARY).to_string(), ORDINARY);
        assert_eq!(Escaped::lines(ORDINARY).to_string(), ORDINARY);
        assert_eq!(Escaped::new("").to_string(), "");
    }

    #[test]
    fn line_feeds_are_kept_only_on_request() {
        let text = "one\r\ntwo\t\u{202e}\n";
        assert_eq!(Escaped::new(text).to_string(), "one\\r\\ntwo\\t\\u202e\\n");
        assert_eq!(Escaped::lines(text).to_string(), "one\\r\ntwo\\t\\u202e\n");
    }

    #[test]
    fn a_value_formatted_in_parts_is_escaped_in_every_part() {
        let parts = Escaped::new(format_args!("{}|{:?}|{}", "\u{9b}1A", 7, '\u{7f}')).to_string();
        assert_eq!(parts, "\\u009b1A|7|\\u007f");
    }

    #[test]
    fn a_record_keeps_one_final_line_feed() {
        for (record, shown) in [
            (&b"event\n"[..], "event\n"),
            (b"event", "event"),
            (b"two\nlines\n\n", "two\\nlines\\n\n"),
            (b"\n", "\n"),
            (b"", ""),
            (b"bad \xff\x9b byte\n", "bad \u{fffd}\u{fffd} byte\n"),
            ("\u{1b}[31m é\n".as_bytes(), "\\u001b[31m é\n"),
        ] {
            let mut writer = EscapedWriter::new(Vec::new());
            assert_eq!(writer.write(record).unwrap(), record.len());
            writer.flush().unwrap();
            assert_eq!(String::from_utf8(writer.inner).unwrap(), shown);
        }
    }

    #[test]
    fn a_formatted_record_is_one_record() {
        let mut writer = EscapedWriter::new(Vec::new());
        // Each value ends in a line feed, which would be kept if it were a record of its own.
        let [first, last] = ["b\n", "c\n"];
        writeln!(writer, "a {first}{last}").unwrap();
        assert_eq!(writer.inner, b"a b\\nc\\n\n");
    }

    #[test]
    fn a_panic_is_one_escaped_line() {
        static REPORT: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        struct Report;
        impl io::Write for Report {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                REPORT.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        escape_panics(|| EscapedWriter::new(Report));
        let name = "שלום\u{1b}[2J\n\u{202e}";
        let outcome = std::panic::catch_unwind(|| panic!("no such Node: {name}"));
        let _ = std::panic::take_hook();
        assert!(outcome.is_err());
        let report = String::from_utf8(REPORT.lock().unwrap().clone()).unwrap();
        let line = report.lines().next().unwrap();
        assert!(line.starts_with("panicked at ") && line.contains("display_text.rs:"));
        assert!(
            line.ends_with(": no such Node: שלום\\u001b[2J\\n\\u202e"),
            "{line}"
        );
        assert!(
            !report.contains(|c| is_unsafe(c) && c != '\n'),
            "{report:?}"
        );
    }

    #[test]
    fn a_record_reaches_the_stream_in_one_call_or_reports_the_failure() {
        struct Stream(Vec<usize>);
        impl io::Write for Stream {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0.len() == 1 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.0.push(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = EscapedWriter::new(Stream(Vec::new()));
        assert_eq!(writer.write(b"a\x1bb\n").unwrap(), 4);
        assert_eq!(writer.inner.0, ["a\\u001bb\n".len()]);
        let lost = writer.write(b"again\n").unwrap_err();
        assert_eq!(lost.kind(), io::ErrorKind::BrokenPipe);
    }
}

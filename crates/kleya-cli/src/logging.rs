use kleya_core::display_text::EscapedWriter;
use tracing::Subscriber;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

pub fn init(verbosity: u8, json: bool) {
    let level = match verbosity {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("kleya={level},warn")));
    subscriber(filter, json, log_writer).init();
}

/// The log on stderr. An event can quote another host, so each is written as one escaped line.
#[allow(clippy::disallowed_methods)] // The writer escapes what reaches stderr.
#[must_use]
pub fn log_writer() -> EscapedWriter<std::io::Stderr> {
    EscapedWriter::new(std::io::stderr())
}

/// Log events that pass `filter` to what `open` returns, each as one line without colour.
///
/// An error can quote a Node, a plugin or another daemon. The formatter escapes only some
/// fields, so the writer escapes the whole line. It cannot tell the formatter's colour codes from
/// received ones, so there are none.
fn subscriber<W: std::io::Write + 'static>(
    filter: EnvFilter,
    json: bool,
    open: impl Fn() -> EscapedWriter<W> + Send + Sync + 'static,
) -> Box<dyn Subscriber + Send + Sync> {
    let layer = fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_writer(open);
    let registry = tracing_subscriber::registry();
    if json {
        Box::new(registry.with(layer.json()).with(filter))
    } else {
        Box::new(registry.with(layer).with(filter))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::{display_text::is_unsafe, Error};
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    /// Keeps each `write` call apart.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<Vec<u8>>>>);

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn hostile() -> String {
        let all = ('\0'..='\u{2100}').filter(|c| is_unsafe(*c));
        format!("שלום{} \\ مرحبا", all.collect::<String>())
    }

    fn logged(json: bool, log: impl FnOnce()) -> Vec<String> {
        let captured = Captured::default();
        let writer = captured.clone();
        let filter = EnvFilter::new("kleya=info,warn");
        let subscriber = subscriber(filter, json, move || EscapedWriter::new(writer.clone()));
        tracing::subscriber::with_default(subscriber, log);
        let records = captured.0.lock().unwrap().clone();
        let text = records
            .into_iter()
            .map(|record| String::from_utf8(record).unwrap());
        text.collect()
    }

    fn log_everything(error: &Error, text: &str) {
        tracing::error!(error = %error);
        tracing::warn!("{text}");
        tracing::warn!(target: "another_crate", field = text, debug = ?text, "from a library");
        tracing::warn!(
            error = error as &dyn std::error::Error,
            "recorded as an error"
        );
    }

    #[test]
    fn every_event_is_one_safe_line() {
        let text = hostile();
        let error = Error::Io(io::Error::other(text.clone()));
        for json in [false, true] {
            let lines = logged(json, || log_everything(&error, &text));
            assert_eq!(lines.len(), 4, "one write for each event");
            for line in &lines {
                let event = line.strip_suffix('\n').unwrap();
                assert!(!event.contains(is_unsafe), "{event:?}");
            }
            assert!(lines[0].contains("שלום") && lines[0].contains("\\u009b"));
        }
    }

    #[test]
    fn a_json_event_parses_to_the_original_text() {
        let text = hostile();
        let error = Error::Io(io::Error::other(text.clone()));
        let lines = logged(true, || tracing::error!(error = %error));
        let event: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(event["fields"]["error"], format!("io: {text}"));
    }

    #[test]
    fn an_event_that_cannot_be_written_is_dropped() {
        struct Closed;
        impl io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for json in [false, true] {
            let open = || EscapedWriter::new(Closed);
            let subscriber = subscriber(EnvFilter::new("info"), json, open);
            tracing::subscriber::with_default(subscriber, || tracing::error!("lost"));
        }
    }
}

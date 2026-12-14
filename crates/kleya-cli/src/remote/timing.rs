//! Opt-in latency marks for one invocation. `KLEYA_REMOTE_TIMING=1` prints
//! them as a single stderr line. Marks hold times only, never payload bytes.
use std::{
    fmt::Write as _,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        OnceLock,
    },
    task::{Context, Poll},
    time::Instant,
};
use tokio::io::AsyncWrite;

#[derive(Clone, Copy)]
pub(super) enum Mark {
    /// The daemon handed over an authenticated session.
    Acquired,
    /// The service answered the readiness check.
    Ready,
    /// The start request left this process.
    Dispatched,
    /// The service opened the output stream, so the program is running.
    Started,
    /// The first local input byte entered the input stream.
    Stdin,
    /// The first output byte reached local stdout.
    Output,
    /// The service reported the exit status.
    Exit,
}

#[derive(Clone, Copy)]
pub(super) enum Flag {
    /// The daemon reused a parked session.
    Warm,
    /// Input was requested before output, which only the eager order allows.
    InputFirst,
}

const NAMES: [&str; 7] = [
    "acquired",
    "ready",
    "dispatched",
    "started",
    "stdin",
    "output",
    "exit",
];

static ORIGIN: OnceLock<Instant> = OnceLock::new();
static MARKS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static FLAGS: [AtomicU8; 2] = [const { AtomicU8::new(0) }; 2];

fn elapsed() -> u64 {
    u64::try_from(ORIGIN.get_or_init(Instant::now).elapsed().as_micros())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Start the invocation clock. Later calls keep the first instant.
pub fn start() {
    let _ = ORIGIN.get_or_init(Instant::now);
}

/// Only the first occurrence of an event is kept.
pub(super) fn mark(event: Mark) {
    let _ =
        MARKS[event as usize].compare_exchange(0, elapsed(), Ordering::Relaxed, Ordering::Relaxed);
}

pub(super) fn flag(name: Flag, value: bool) {
    let _ = FLAGS[name as usize].compare_exchange(
        0,
        1 + u8::from(value),
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
}

pub(super) fn report(eager: bool) {
    if std::env::var_os("KLEYA_REMOTE_TIMING").is_none_or(|v| v != "1") {
        return;
    }
    let mut line = format!(
        "kleya-timing ordering={}",
        if eager { "eager" } else { "deferred" }
    );
    for (name, value) in ["warm", "input_first"].iter().zip(&FLAGS) {
        let text = match value.load(Ordering::Relaxed) {
            0 => "-",
            1 => "0",
            _ => "1",
        };
        let _ = write!(line, " {name}={text}");
    }
    for (name, value) in NAMES.iter().zip(&MARKS) {
        match value.load(Ordering::Relaxed) {
            0 => {
                let _ = write!(line, " {name}_us=-");
            }
            micros => {
                let _ = write!(line, " {name}_us={micros}");
            }
        }
    }
    eprintln!("{line} done_us={}", elapsed());
}

/// Record when the first byte passes through a writer.
pub(super) struct Stamp<T>(pub T, pub Mark);

impl<T: io::Write> io::Write for Stamp<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.0.write(bytes)?;
        if n > 0 {
            mark(self.1);
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Stamp<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, bytes);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            mark(self.1);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

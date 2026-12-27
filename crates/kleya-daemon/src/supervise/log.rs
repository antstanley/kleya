//! Output of the units: a pipe for each, and a thread that writes what comes out of it to a file.
//!
//! Each unit has one thread, so a disk that does not answer holds up its log and nothing else. The
//! pipe is always read. A full disk costs lines of the log and never stops a daemon that prints.

use super::{account::Account, unit::UnitId};
use kleya_core::limits::SUPERVISE_LOG_BYTES_MAX;
use kleya_ipc::supervise::UnitOutput;
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    process::geteuid,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, PipeReader, PipeWriter, Read as _, Write as _},
    os::unix::fs::{fchown, OpenOptionsExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

/// Read from the pipe of a unit at a time.
const CHUNK_BYTES: usize = 16 << 10;
/// Pause between two messages that one log cannot be written.
const COMPLAINT_PAUSE: Duration = Duration::from_mins(1);
/// Longest note of the supervisor. POSIX lets a pipe that is ready take 512 bytes without a wait.
const NOTE_BYTES_MAX: usize = 512;
const LOG_THREAD_STACK_BYTES: usize = 128 << 10;

const _: () = assert!(CHUNK_BYTES as u64 <= SUPERVISE_LOG_BYTES_MAX);

/// Where the output of one unit goes.
pub(super) enum Log {
    /// To the output of the supervisor.
    Inherited,
    /// Into the pipe of a [`Sink`].
    File { pipe: PipeWriter, path: PathBuf },
}

impl Log {
    /// The log of `id` as the configuration wants it.
    pub(super) fn of(
        output: UnitOutput,
        dir: &Path,
        id: &UnitId,
        account: &Account,
    ) -> io::Result<Self> {
        if output == UnitOutput::Inherit {
            return Ok(Self::Inherited);
        }
        let path = dir.join(format!("{id}.log"));
        let (from, pipe) = io::pipe()?;
        let sink = Sink::new(path.clone(), account.gid);
        std::thread::Builder::new()
            .name("kleyad-log".into())
            .stack_size(LOG_THREAD_STACK_BYTES)
            .spawn(move || sink.copy(from))?;
        Ok(Self::File { pipe, path })
    }

    /// Standard output and standard error for a program of the unit.
    pub(super) fn streams(&self) -> io::Result<(Stdio, Stdio)> {
        match self {
            Self::Inherited => Ok((Stdio::inherit(), Stdio::inherit())),
            Self::File { pipe, .. } => Ok((pipe.try_clone()?.into(), pipe.try_clone()?.into())),
        }
    }

    /// Say in the log of the unit what the supervisor does with it. A pipe that is full because
    /// the disk does not answer gets no note.
    pub(super) fn note(&self, text: &str) {
        let Self::File { pipe, .. } = self else {
            return;
        };
        let mut pipe: &PipeWriter = pipe;
        let mut line = format!("kleyad supervise: {text}").into_bytes();
        line.truncate(NOTE_BYTES_MAX - 1);
        line.push(b'\n');
        let mut ready = [PollFd::new(pipe, PollFlags::OUT)];
        let at_once = Timespec::default();
        if poll(&mut ready, Some(&at_once)).is_ok_and(|count| count == 1) {
            let _ = pipe.write_all(&line);
        }
    }

    /// Tell a reader where the log is.
    pub(super) fn place(&self) -> String {
        match self {
            Self::Inherited => "its output is here".into(),
            Self::File { path, .. } => format!("its log is {}", path.display()),
        }
    }
}

/// The file of one log and the older one beside it.
struct Sink {
    path: PathBuf,
    gid: u32,
    /// Largest size of each of the two files.
    limit: u64,
    /// The open file and its size, unless it could not be opened or written.
    file: Option<(File, u64)>,
    /// Bytes that no file has.
    lost: u64,
    complained: Option<Instant>,
}

impl Sink {
    fn new(path: PathBuf, gid: u32) -> Self {
        Self {
            path,
            gid,
            limit: SUPERVISE_LOG_BYTES_MAX,
            file: None,
            lost: 0,
            complained: None,
        }
    }

    fn copy(mut self, mut from: PipeReader) {
        let mut chunk = vec![0; CHUNK_BYTES];
        loop {
            match from.read(&mut chunk) {
                Ok(0) => return,
                Ok(count) => self.put(&chunk[..count]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    tracing::warn!("cannot read the output for {}: {e}", self.path.display());
                    return;
                }
            }
        }
    }

    /// Write `bytes`, or count them as lost.
    fn put(&mut self, bytes: &[u8]) {
        let gap = format!(
            "kleyad supervise: {} bytes of output are missing here\n",
            self.lost
        );
        let gap = if self.lost > 0 { gap.as_bytes() } else { b"" };
        match self.append(gap).and_then(|()| {
            self.lost = 0;
            self.append(bytes)
        }) {
            Ok(()) => {}
            Err(error) => {
                self.lost += bytes.len() as u64;
                // The size is read again, because a part may have been written.
                self.file = None;
                self.complain(&error);
            }
        }
    }

    fn complain(&mut self, error: &io::Error) {
        if self
            .complained
            .is_some_and(|at| at.elapsed() < COMPLAINT_PAUSE)
        {
            return;
        }
        self.complained = Some(Instant::now());
        let path = self.path.display();
        tracing::warn!("cannot write {path}: {error}; the unit goes on, and output is lost");
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        assert!(bytes.len() as u64 <= self.limit);
        if bytes.is_empty() {
            return Ok(());
        }
        let (mut file, mut size) = match self.file.take() {
            Some(open) => open,
            None => self.open()?,
        };
        if size + bytes.len() as u64 > self.limit {
            let mut older = self.path.clone().into_os_string();
            older.push(".1");
            fs::rename(&self.path, older)?;
            (file, size) = self.open()?;
        }
        file.write_all(bytes)?;
        self.file = Some((file, size + bytes.len() as u64));
        Ok(())
    }

    /// Open the file at its end. The account of the units may read it.
    fn open(&self) -> io::Result<(File, u64)> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o640)
            .open(&self.path)?;
        if geteuid().is_root() {
            fchown(&file, None, Some(self.gid))?;
        }
        let size = file.metadata()?.len();
        Ok((file, size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(dir: &Path, limit: u64) -> Sink {
        let gid = rustix::process::getegid().as_raw();
        let mut sink = Sink::new(dir.join("kleyad.log"), gid);
        sink.limit = limit;
        sink
    }

    #[test]
    fn a_full_log_moves_aside_and_replaces_the_older_one() {
        let tmp = tempfile::tempdir().unwrap();
        let read = |name: &str| fs::read_to_string(tmp.path().join(name)).unwrap_or_default();
        let mut log = sink(tmp.path(), 10);
        log.put(b"123456789");
        assert_eq!(read("kleyad.log"), "123456789");
        log.put(b"0");
        assert_eq!(
            (read("kleyad.log").len(), read("kleyad.log.1").len()),
            (10, 0)
        );
        log.put(b"a");
        assert_eq!(read("kleyad.log.1"), "1234567890");
        assert_eq!(read("kleyad.log"), "a");
        log.put(b"bbbbbbbbbb");
        assert_eq!(
            (read("kleyad.log.1"), read("kleyad.log").len()),
            ("a".into(), 10)
        );
        // A supervisor that starts again goes on where the file ends.
        let mut next = sink(tmp.path(), 10);
        next.put(b"c");
        assert_eq!(
            (read("kleyad.log.1").len(), read("kleyad.log")),
            (10, "c".into())
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        assert_eq!(Sink::new(PathBuf::new(), 0).limit, 10_485_760);
    }

    #[test]
    fn output_that_cannot_be_written_is_counted_and_the_log_goes_on_later() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("later");
        let mut log = sink(&dir, 200);
        log.put(b"lost one\n");
        log.put(b"lost two\n");
        assert_eq!(log.lost, 18);
        fs::create_dir(&dir).unwrap();
        log.put(b"kept\n");
        let text = fs::read_to_string(dir.join("kleyad.log")).unwrap();
        assert_eq!(
            text,
            "kleyad supervise: 18 bytes of output are missing here\nkept\n"
        );
        assert_eq!(log.lost, 0);
    }

    /// `/dev/full` answers every write as a full disk does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_does_not_hold_up_the_program_that_prints() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("kleyad.log");
        std::os::unix::fs::symlink("/dev/full", &path).unwrap();
        let (from, mut pipe) = io::pipe().unwrap();
        let gid = rustix::process::getegid().as_raw();
        let writing = std::thread::spawn(move || Sink::new(path, gid).copy(from));
        // More than a pipe holds.
        pipe.write_all(&vec![b'x'; 1 << 20]).unwrap();
        drop(pipe);
        writing.join().unwrap();
    }

    #[test]
    fn a_note_is_one_line_and_never_waits() {
        let (mut from, pipe) = io::pipe().unwrap();
        let log = Log::File {
            pipe,
            path: PathBuf::new(),
        };
        log.note(&"x".repeat(10_000));
        let mut read = vec![0; 1_024];
        let count = from.read(&mut read).unwrap();
        assert_eq!(count, 512);
        assert!(read.starts_with(b"kleyad supervise: xxx") && read[511] == b'\n');
        // Nobody reads, so the pipe is full some time.
        for _ in 0..1_000 {
            log.note(&"x".repeat(512));
        }
    }
}

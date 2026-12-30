//! What is kept of the output of a task: the beginning of each stream and the end of it.
//!
//! A stream is a row of files: `stdout.0` has the beginning, and of those behind it only the last
//! two are kept. A reader that follows a stream can therefore go from one to the next.

use super::record::create_private;
use kleya_core::limits::{TASK_LOG_HEAD_BYTES, TASK_LOG_SEGMENT_BYTES};
use node_core::TaskOutput;
use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
};

/// Parts at the end of a stream that are kept.
const TAIL_PARTS: u64 = 2;

/// Name of the files of stdout.
pub(crate) const STDOUT: &str = "stdout";
/// Name of the files of stderr.
pub(crate) const STDERR: &str = "stderr";

fn part_file(dir: &Path, stream: &str, part: u64) -> PathBuf {
    dir.join(format!("{stream}.{part}"))
}

/// Bytes that fit into a part.
const fn room_of(part: u64) -> u64 {
    if part == 0 {
        TASK_LOG_HEAD_BYTES
    } else {
        TASK_LOG_SEGMENT_BYTES
    }
}

/// Keeps one stream of a task.
#[derive(Debug)]
pub(crate) struct Keeper {
    dir: PathBuf,
    stream: &'static str,
    /// The part that is being written, and what still fits into it.
    open: Option<(File, u64)>,
    /// Number of the next part.
    next: u64,
    /// The parts behind the first that exist, with their sizes.
    tail: Vec<(u64, u64)>,
    output: TaskOutput,
}

impl Keeper {
    pub fn new(dir: &Path, stream: &'static str) -> Self {
        Self {
            dir: dir.to_owned(),
            stream,
            open: None,
            next: 0,
            tail: Vec::new(),
            output: TaskOutput::default(),
        }
    }

    /// Keep `bytes`, and count what cannot be written. An error of the disk is not one of the
    /// program, which goes on.
    pub fn keep(&mut self, bytes: &[u8]) -> TaskOutput {
        self.output.bytes += bytes.len() as u64;
        let mut left = bytes;
        while !left.is_empty() {
            match self.write_some(left) {
                Ok(written) => left = &left[written..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    tracing::debug!(%error, "output of a task is dropped");
                    self.output.dropped += left.len() as u64;
                    break;
                }
            }
        }
        debug_assert!(self.output.dropped <= self.output.bytes);
        self.output
    }

    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.open.as_ref().is_none_or(|(_, room)| *room == 0) {
            self.open_next()?;
        }
        let Some((file, room)) = &mut self.open else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let fitting = usize::try_from(*room)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let written = file.write(&bytes[..fitting])?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        *room -= written as u64;
        if let Some((part, size)) = self.tail.last_mut() {
            debug_assert_eq!(*part + 1, self.next);
            *size += written as u64;
        }
        Ok(written)
    }

    /// Begin the next part. The oldest one goes first, which also makes room on a full disk.
    fn open_next(&mut self) -> io::Result<()> {
        if self.tail.len() as u64 == TAIL_PARTS {
            let (part, size) = self.tail[0];
            fs::remove_file(part_file(&self.dir, self.stream, part))?;
            self.tail.remove(0);
            self.output.dropped += size;
        }
        let file = create_private(&part_file(&self.dir, self.stream, self.next))?;
        self.open = Some((file, room_of(self.next)));
        if self.next > 0 {
            self.tail.push((self.next, 0));
        }
        self.next += 1;
        Ok(())
    }
}

/// Reads what is kept of one stream, also while it is written.
#[derive(Debug)]
pub(crate) struct Reader {
    dir: PathBuf,
    stream: &'static str,
    /// The part that is being read. An open one can be read to its end after it was removed.
    open: Option<(u64, File)>,
}

impl Reader {
    /// Open the first part, so that it is there although the task may be removed.
    pub fn new(dir: &Path, stream: &'static str) -> io::Result<Self> {
        let mut reader = Self {
            dir: dir.to_owned(),
            stream,
            open: None,
        };
        reader.advance()?;
        Ok(reader)
    }

    /// The next bytes, at most as many as `buffer` holds, or 0 if there are none now.
    pub fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        debug_assert_ne!(buffer.len(), 0);
        loop {
            let read = self.read_open(buffer)?;
            if read > 0 {
                return Ok(read);
            }
            // The part is complete once there is a later one. It can have grown until then.
            let Some(next) = self.next_part()? else {
                return Ok(0);
            };
            let read = self.read_open(buffer)?;
            if read > 0 {
                return Ok(read);
            }
            self.open_part(next)?;
        }
    }

    fn read_open(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.open
            .as_mut()
            .map_or(Ok(0), |(_, file)| file.read(buffer))
    }

    fn advance(&mut self) -> io::Result<()> {
        match self.next_part()? {
            Some(next) => self.open_part(next),
            None => Ok(()),
        }
    }

    /// Open `part`, unless it was removed since it was found. The next look finds a later one.
    fn open_part(&mut self, part: u64) -> io::Result<()> {
        match File::open(part_file(&self.dir, self.stream, part)) {
            Ok(file) => self.open = Some((part, file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Number of the first part behind the open one.
    fn next_part(&self) -> io::Result<Option<u64>> {
        let after = self.open.as_ref().map(|(part, _)| *part);
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            // The task was removed.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut next = None;
        for entry in entries {
            let name = entry?.file_name();
            let part = name.to_str().and_then(|name| {
                let (stream, part) = name.split_once('.')?;
                (stream == self.stream).then(|| part.parse::<u64>().ok())?
            });
            let is_later = |part: &u64| after.is_none_or(|after| *part > after);
            next = [next, part.filter(is_later)].into_iter().flatten().min();
        }
        Ok(next)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::limits::TASK_LOG_BYTES_MAX;

    const HEAD: usize = 1 << 20;
    const SEGMENT: usize = 8 << 20;

    /// `bytes` bytes, each of which says where it is.
    fn stream(bytes: usize) -> Vec<u8> {
        let words = 0..bytes.div_ceil(4);
        let words = words.flat_map(|n| u32::try_from(n).unwrap().to_be_bytes());
        words.take(bytes).collect()
    }

    fn read_all(reader: &mut Reader) -> Vec<u8> {
        let mut all = Vec::new();
        let mut buffer = vec![0; 1 << 20];
        loop {
            match reader.read(&mut buffer).unwrap() {
                0 => return all,
                read => all.extend_from_slice(&buffer[..read]),
            }
        }
    }

    #[test]
    fn the_beginning_and_the_end_are_kept() {
        assert_eq!((HEAD + 2 * SEGMENT) as u64, TASK_LOG_BYTES_MAX);
        let full = HEAD + 2 * SEGMENT;
        for (written, dropped) in [
            (0, 0),
            (HEAD - 1, 0),
            (HEAD, 0),
            (HEAD + 1, 0),
            (HEAD + SEGMENT, 0),
            (full - 1, 0),
            (full, 0),
            (full + 1, SEGMENT),
            (full + SEGMENT, SEGMENT),
            (full + SEGMENT + 1, 2 * SEGMENT),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut keeper = Keeper::new(dir.path(), STDOUT);
            let sent = stream(written);
            // Pieces that end nowhere near a part.
            for piece in sent.chunks(100_003) {
                keeper.keep(piece);
            }
            let output = keeper.keep(&[]);
            assert_eq!(output.bytes, written as u64);
            assert_eq!(output.dropped, dropped as u64, "{written}");
            let kept = read_all(&mut Reader::new(dir.path(), STDOUT).unwrap());
            assert_eq!(kept.len(), written - dropped);
            let head = written.min(HEAD);
            assert!(kept[..head] == sent[..head]);
            assert!(kept[head..] == sent[head + dropped..]);
            // At least the last segment is there.
            assert!(dropped == 0 || kept.len() > HEAD + SEGMENT);
            assert_eq!(read_all(&mut Reader::new(dir.path(), STDERR).unwrap()), b"");
        }
    }

    #[test]
    fn a_reader_follows_from_part_to_part() {
        let dir = tempfile::tempdir().unwrap();
        let mut keeper = Keeper::new(dir.path(), STDOUT);
        let mut reader = Reader::new(dir.path(), STDOUT).unwrap();
        let sent = stream(3 * SEGMENT + HEAD + 5);
        let mut read = Vec::new();
        for piece in sent.chunks(HEAD / 2 + 7) {
            assert_eq!(read_all(&mut reader), b"");
            keeper.keep(piece);
            read.extend(read_all(&mut reader));
        }
        // Nothing is missing for somebody who was there, although a part is gone by now.
        assert!(read == sent);
        assert!(keeper.keep(&[]).dropped > 0);
    }

    #[test]
    fn a_slow_reader_goes_on_with_what_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let mut keeper = Keeper::new(dir.path(), STDOUT);
        keeper.keep(b"begin");
        let mut reader = Reader::new(dir.path(), STDOUT).unwrap();
        let sent = stream(HEAD + 4 * SEGMENT);
        let output = keeper.keep(&sent);
        let read = read_all(&mut reader);
        assert_eq!(read.len() as u64, output.bytes - output.dropped);
        assert!(read.starts_with(b"begin") && read.ends_with(&sent[sent.len() - SEGMENT..]));
    }

    #[test]
    fn output_that_cannot_be_written_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        let mut keeper = Keeper::new(&gone, STDERR);
        let output = keeper.keep(b"lost");
        assert_eq!((output.bytes, output.dropped), (4, 4));
        fs::create_dir(&gone).unwrap();
        let output = keeper.keep(b"kept");
        assert_eq!((output.bytes, output.dropped), (8, 4));
        let kept = read_all(&mut Reader::new(&gone, STDERR).unwrap());
        assert_eq!(kept, b"kept");
    }
}

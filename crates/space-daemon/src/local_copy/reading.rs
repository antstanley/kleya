//! Reading one file of a copy, which can change at any time.

use super::{
    disk::{is_forbidden, is_replaced, state_of},
    listing::Walk,
    pass::Stop,
};
use blake3::Hasher;
use space_core::{
    limits::{COPY_PASS_GAP_FACTOR, COPY_UNSTEADY_SECONDS},
    local_copy::{
        after_reading, may_read_again, AfterReading, Change, CopyProblemReason, DiskKind,
        DiskState, Noted, Part, PassPurpose,
    },
    model::Blake3Digest,
    Result, SpaceError,
};
use space_nfs::{DiskFile, DiskTree, OnDiskAs, SpaceVfs};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
    time::{Duration, Instant},
};

/// Time since a fixed moment, by a clock that nobody can set. Tests replace it.
pub type Clock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// The clock of this process.
#[must_use]
pub fn process_clock() -> Clock {
    let begin = Instant::now();
    Arc::new(move || begin.elapsed())
}

/// When a file was last read, and since when it does not keep still.
#[derive(Debug, Clone, Copy)]
struct Pace {
    read_at: Duration,
    took: Duration,
    unsteady_since: Option<Duration>,
}

/// What passes remember of files that change while they are read. It is gone with the daemon, which
/// then only reads them again.
pub struct Paces {
    clock: Clock,
    files: BTreeMap<(DiskTree, String), Pace>,
    /// Whether a write to the state of Git was found that no time shows, so that the next pass has
    /// to read all of that which is not settled.
    pub(super) rereads_git: bool,
}

impl Paces {
    /// Nothing has been read yet.
    pub fn new(clock: Clock) -> Self {
        let files = BTreeMap::new();
        Self {
            clock,
            files,
            rereads_git: false,
        }
    }

    /// Forget files that may be read again, unless one that does not keep still was read lately.
    pub fn prune(&mut self) {
        let now = self.now();
        let lately = Duration::from_secs(2 * COPY_UNSTEADY_SECONDS);
        self.files.retain(|_, pace| {
            let since = now.saturating_sub(pace.read_at);
            let is_waiting =
                since <= lately.max(pace.took.saturating_mul(2 * COPY_PASS_GAP_FACTOR));
            !may_read_again(pace.took, since) || pace.unsteady_since.is_some() && is_waiting
        });
    }

    /// The time now.
    #[must_use]
    pub fn now(&self) -> Duration {
        (self.clock)()
    }
}

/// What came of reading a file.
#[derive(Debug)]
pub enum Reading<'v> {
    /// It can be stored.
    Whole {
        /// The file.
        file: DiskFile<'v>,
        /// Digest of what was read. That of a link is the one of its target.
        digest: Blake3Digest,
        /// Whether it did not keep still, so that its content can mix two moments.
        is_mixed: bool,
    },
    /// It can never be stored as it is.
    Unstorable(CopyProblemReason),
    /// It has changed on every attempt, or it is too early to read it again. It is never too early
    /// for the state of Git.
    Changing,
    /// The name stands for nothing now, or for something of another type.
    Gone,
}

/// Counts and hashes what is read, and tells errors of the disk from those of the store.
struct Source<'s> {
    file: File,
    stop: &'s Stop,
    clock: &'s Clock,
    /// Why nothing more is read, if it is time to end.
    stopped: Option<SpaceError>,
    hasher: Hasher,
    error: Option<io::ErrorKind>,
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // A large file takes long.
        if let Err(err) = self.stop.check((self.clock)()) {
            self.stopped = Some(err);
            return Err(io::Error::other("the pass has to end"));
        }
        let read = self.file.read(buf);
        match &read {
            Ok(count) => drop(self.hasher.update(&buf[..*count])),
            Err(err) if err.kind() != io::ErrorKind::Interrupted => self.error = Some(err.kind()),
            Err(_) => {}
        }
        read
    }
}

impl Seek for Source<'_> {
    /// Only back to the beginning, from where the content is hashed once more.
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if to != SeekFrom::Start(0) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.hasher.reset();
        self.file.seek(to)
    }
}

/// Reads files of one tree.
pub struct Reader<'a, 'v> {
    /// Takes what is read.
    pub vfs: &'v SpaceVfs,
    /// The tree.
    pub walk: Walk<'a>,
    /// Who waits.
    pub purpose: PassPurpose,
    /// When to end.
    pub stop: &'a Stop,
    /// What earlier passes have seen.
    pub paces: &'a mut Paces,
}

/// How one attempt has ended.
enum Attempt<'v> {
    Read {
        before: DiskState,
        is: OnDiskAs<'v>,
        digest: Blake3Digest,
    },
    Ended(Reading<'v>),
}

/// What an error of the disk says about the file.
fn failed<'v>(err: &io::Error) -> Reading<'v> {
    if is_replaced(err) {
        Reading::Gone
    } else if err.raw_os_error() == Some(nix::errno::Errno::EXDEV as i32) {
        Reading::Unstorable(CopyProblemReason::OtherMount)
    } else if err.kind() == io::ErrorKind::InvalidData {
        Reading::Unstorable(CopyProblemReason::UnsupportedName)
    } else {
        debug_assert!(is_forbidden(err) || err.raw_os_error().is_some());
        Reading::Unstorable(CopyProblemReason::Unreadable)
    }
}

/// Whether an error concerns the daemon and not the file. Then no file can be judged.
fn is_own(err: &io::Error) -> bool {
    use nix::errno::Errno;
    let errno = err.raw_os_error().map(Errno::from_raw);
    matches!(errno, Some(Errno::EMFILE | Errno::ENFILE | Errno::ENOMEM))
}

impl<'v> Reader<'_, 'v> {
    /// Read the listed file, until it keeps still or there were enough attempts.
    pub fn read(&mut self, listed: &Change) -> Result<Reading<'v>> {
        let key = (self.walk.tree.clone(), listed.path.clone());
        let pace = self.paces.files.get(&key).copied();
        let begin = self.paces.now();
        let is_early =
            pace.is_some_and(|pace| !may_read_again(pace.took, begin.saturating_sub(pace.read_at)));
        // One file that is left out holds up all of the state of Git, also when a pass reads it
        // again because it has changed. The attempts and the time between passes limit that.
        let is_git_state = self.walk.rules.part(&listed.path) == Part::GitState;
        if is_early && !is_git_state && self.purpose == PassPurpose::Background {
            return Ok(Reading::Changing);
        }
        let unsteady_since = pace.and_then(|pace| pace.unsteady_since).unwrap_or(begin);
        let mut attempt = 0;
        let reading = loop {
            attempt += 1;
            let started = self.paces.now();
            let (before, is, digest) = match self.attempt(listed)? {
                Attempt::Read { before, is, digest } => (before, is, digest),
                Attempt::Ended(reading) => break reading,
            };
            let after = match self.walk.disk.state(&self.place(listed)) {
                Ok(Some(after)) => after.state,
                Ok(None) => break Reading::Gone,
                Err(err) if is_own(&err) => return Err(err.into()),
                Err(err) => break failed(&err),
            };
            let now = self.paces.now();
            let pace = Pace {
                read_at: now,
                took: now.saturating_sub(started),
                unsteady_since: Some(unsteady_since),
            };
            self.paces.files.insert(key.clone(), pace);
            let unsteady_for = now.saturating_sub(unsteady_since);
            let whole = |state, is_mixed| Reading::Whole {
                file: DiskFile {
                    path: listed.path.clone(),
                    noted: Noted {
                        state,
                        is_settled: false,
                    },
                    is,
                },
                digest,
                is_mixed,
            };
            match after_reading(&before, &after, attempt, unsteady_for) {
                AfterReading::Store => break whole(after, false),
                AfterReading::ReadAgain => {}
                AfterReading::KeepLast => break Reading::Changing,
                AfterReading::StoreAsRead => break whole(before, true),
            }
        };
        let is_still = matches!(reading, Reading::Whole { is_mixed, .. } if !is_mixed);
        if let Some(pace) = self.paces.files.get_mut(&key).filter(|_| is_still) {
            pace.unsteady_since = None;
        }
        Ok(reading)
    }

    fn place(&self, listed: &Change) -> String {
        format!("{}/{}", self.walk.place, listed.path)
    }

    fn attempt(&self, listed: &Change) -> Result<Attempt<'v>> {
        let place = self.place(listed);
        let ended = |err: io::Error| {
            if is_own(&err) {
                return Err(err.into());
            }
            Ok(Attempt::Ended(failed(&err)))
        };
        if listed.state.kind == DiskKind::File {
            return match self.walk.disk.open_file(&place) {
                Ok(file) => self.read_file(listed, file),
                Err(err) => ended(err),
            };
        }
        let before = match self.walk.disk.state(&place) {
            Ok(Some(seen)) if seen.state.kind == listed.state.kind => seen,
            Ok(_) => return Ok(Attempt::Ended(Reading::Gone)),
            Err(err) => return ended(err),
        };
        if !self.walk.disk.is_own(&before) {
            let reason = CopyProblemReason::OtherMount;
            return Ok(Attempt::Ended(Reading::Unstorable(reason)));
        }
        let (is, digest) = match listed.state.kind {
            DiskKind::Dir => (OnDiskAs::Dir, Blake3Digest::hash(b"")),
            DiskKind::Symlink => match self.walk.disk.read_link(&place) {
                Ok(target) => {
                    let digest = Blake3Digest::hash(target.as_bytes());
                    (OnDiskAs::Symlink(target), digest)
                }
                Err(err) => return ended(err),
            },
            DiskKind::File | DiskKind::Special => return Ok(Attempt::Ended(Reading::Gone)),
        };
        let before = before.state;
        Ok(Attempt::Read { before, is, digest })
    }

    fn read_file(&self, listed: &Change, file: File) -> Result<Attempt<'v>> {
        let before = state_of(&file)?.state;
        let mut source = Source {
            file,
            stop: self.stop,
            clock: &self.paces.clock,
            stopped: None,
            hasher: Hasher::new(),
            error: None,
        };
        let (tree, path) = (self.walk.tree, &listed.path);
        let read = self.vfs.read_from_disk(tree, path, &before, &mut source);
        if let Some(stopped) = source.stopped {
            return Err(stopped);
        }
        match read {
            Ok(content) => Ok(Attempt::Read {
                before,
                is: OnDiskAs::File(content),
                digest: Blake3Digest::from_bytes(*source.hasher.finalize().as_bytes()),
            }),
            // It has grown since it was listed.
            Err(SpaceError::PayloadTooLarge { .. }) => {
                let reason = CopyProblemReason::TooLarge;
                Ok(Attempt::Ended(Reading::Unstorable(reason)))
            }
            Err(_) if source.error.is_some() => {
                let reason = CopyProblemReason::Unreadable;
                Ok(Attempt::Ended(Reading::Unstorable(reason)))
            }
            Err(err) => Err(err),
        }
    }
}

/// Whether the file at `path` in the tree still has the content with this `digest`.
#[must_use]
pub fn has_digest(walk: &Walk<'_>, path: &str, kind: DiskKind, digest: &Blake3Digest) -> bool {
    let place = format!("{}/{path}", walk.place);
    let found = match kind {
        DiskKind::File => walk.disk.open_file(&place).and_then(|file| {
            let mut hasher = Hasher::new();
            hasher.update_reader(file)?;
            Ok(Blake3Digest::from_bytes(*hasher.finalize().as_bytes()))
        }),
        DiskKind::Symlink => {
            let target = walk.disk.read_link(&place);
            target.map(|target| Blake3Digest::hash(target.as_bytes()))
        }
        DiskKind::Dir | DiskKind::Special => return true,
    };
    found.is_ok_and(|found| found == *digest)
}

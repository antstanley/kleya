//! The lock that all programs share which change a Library in one home directory.
//!
//! It is an `flock` on the home directory itself, so it leaves no file and ends with its process.

use crate::{
    failure,
    tree::{io, open_root},
};
use kleya_core::Result;
use node_core::library::limits::LIBRARY_LOCK_RETRY_MILLISECONDS;
use rustix::{
    fs::{flock, FlockOperation},
    io::{fcntl_setfd, Errno, FdFlags},
};
use std::{
    os::fd::OwnedFd,
    path::Path,
    thread::sleep,
    time::{Duration, Instant},
};

const RETRY: Duration = Duration::from_millis(LIBRARY_LOCK_RETRY_MILLISECONDS);

/// What a file system without such locks answers. NFS is one of them, depending on its version.
const UNSUPPORTED: [Errno; 6] = [
    Errno::NOTSUP,
    Errno::OPNOTSUPP,
    Errno::NOSYS,
    Errno::INVAL,
    Errno::NOLCK,
    Errno::BADF,
];

/// The lock of a home directory, until it is dropped.
#[derive(Debug)]
pub struct HomeLock {
    directory: OwnedFd,
}

/// What came of an attempt to lock a home directory.
#[derive(Debug)]
pub enum Locking {
    /// Nobody else has the lock while this value lives.
    Held(HomeLock),
    /// Another program has the lock.
    Taken,
    /// The file system has no such locks.
    Unsupported,
}

impl HomeLock {
    /// Lock the directory `home`, whose own path may contain links, unless somebody else has.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory cannot be opened or locked.
    pub fn attempt(home: &Path) -> Result<Locking> {
        let directory = open_root(home)?;
        judge(flock(&directory, FlockOperation::NonBlockingLockExclusive))
            .map(|answer| answer.locking(directory))
    }

    /// Lock the directory `home`, and wait at most `limit` for others.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory cannot be opened or locked.
    pub fn wait(home: &Path, limit: Duration) -> Result<Locking> {
        Self::wait_unless(home, limit, &|| false)
    }

    /// Like [`Self::wait`], but give up as soon as `is_cancelled` says so.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory cannot be opened or locked.
    pub fn wait_unless(
        home: &Path,
        limit: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Locking> {
        let begun = Instant::now();
        loop {
            let locking = Self::attempt(home)?;
            let left = limit.saturating_sub(begun.elapsed());
            if !matches!(locking, Locking::Taken) || left.is_zero() || is_cancelled() {
                return Ok(locking);
            }
            sleep(RETRY.min(left));
        }
    }
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        // Closing alone would not end it at once if another thread is just starting a program,
        // which has a copy of the descriptor until then.
        let _ = flock(&self.directory, FlockOperation::Unlock);
    }
}

/// A lock that several processes have together: this one, and every program that inherits its
/// descriptor. It ends when the last of them has ended or closed it.
#[derive(Debug)]
pub struct SharedLock(OwnedFd);

impl SharedLock {
    /// Lock `directory`, which this process has just created.
    pub fn take(directory: &Path) -> Result<Self> {
        let directory = open_root(directory)?;
        match judge(flock(&directory, FlockOperation::NonBlockingLockExclusive))? {
            Answer::Held => Ok(Self(directory)),
            Answer::Taken => Err(failure("another program has locked a new directory")),
            Answer::Unsupported => Err(failure(
                "the file system of ~/.config/kleya has no locks, so nobody could tell when a \
                 harness has ended",
            )),
        }
    }

    /// Whether anybody still has the lock of `directory`. Leaves it to others: two that ask at
    /// once are in nobody's way.
    pub fn is_held(directory: &Path) -> Result<bool> {
        let directory = open_root(directory)?;
        let answer = judge(flock(&directory, FlockOperation::NonBlockingLockShared))?;
        Ok(answer == Answer::Taken)
    }

    /// Let the programs that this process starts from now on inherit the lock.
    pub fn share(&self) -> Result<()> {
        fcntl_setfd(&self.0, FdFlags::empty()).map_err(io)
    }
}

/// The answer of the system to an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Held,
    Taken,
    Unsupported,
}

impl Answer {
    fn locking(self, directory: OwnedFd) -> Locking {
        match self {
            Self::Held => Locking::Held(HomeLock { directory }),
            Self::Taken => Locking::Taken,
            Self::Unsupported => Locking::Unsupported,
        }
    }
}

fn judge(answer: rustix::io::Result<()>) -> Result<Answer> {
    match answer {
        Ok(()) => Ok(Answer::Held),
        Err(Errno::WOULDBLOCK | Errno::INTR) => Ok(Answer::Taken),
        Err(error) if UNSUPPORTED.contains(&error) => Ok(Answer::Unsupported),
        Err(error) => Err(io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn is_held(locking: &Locking) -> bool {
        matches!(locking, Locking::Held(_))
    }

    #[test]
    fn one_at_a_time_has_the_lock_and_it_leaves_no_file() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        // Another way to the same directory.
        symlink(&home, root.path().join("link")).unwrap();
        let first = HomeLock::attempt(&home).unwrap();
        assert!(is_held(&first));
        for path in [&home, &root.path().join("link")] {
            assert!(matches!(HomeLock::attempt(path).unwrap(), Locking::Taken));
        }
        // Another home directory has a lock of its own.
        assert!(is_held(&HomeLock::attempt(root.path()).unwrap()));
        drop(first);
        assert!(is_held(&HomeLock::attempt(&home).unwrap()));
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        HomeLock::attempt(&root.path().join("absent")).unwrap_err();
    }

    #[test]
    fn a_copy_of_the_descriptor_does_not_keep_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let Locking::Held(lock) = HomeLock::attempt(home.path()).unwrap() else {
            panic!("nobody else has the lock");
        };
        let _copy = lock.directory.try_clone().unwrap();
        drop(lock);
        assert!(is_held(&HomeLock::attempt(home.path()).unwrap()));
    }

    #[test]
    fn a_wait_ends_with_the_lock_or_at_its_limit() {
        let home = tempfile::tempdir().unwrap();
        let held = HomeLock::attempt(home.path()).unwrap();
        let limit = Duration::from_millis(100);
        let begun = Instant::now();
        let refused = HomeLock::wait(home.path(), limit).unwrap();
        assert!(matches!(refused, Locking::Taken));
        assert!(begun.elapsed() >= limit);
        let waiting = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| HomeLock::wait(home.path(), Duration::from_secs(60)));
            sleep(limit);
            drop(held);
            waiting.join().unwrap().unwrap()
        });
        assert!(is_held(&waiting));
        assert!(begun.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_file_system_without_locks_is_no_error() {
        assert_eq!(judge(Ok(())).unwrap(), Answer::Held);
        for error in [Errno::WOULDBLOCK, Errno::INTR] {
            assert_eq!(judge(Err(error)).unwrap(), Answer::Taken);
        }
        for error in UNSUPPORTED {
            assert_eq!(judge(Err(error)).unwrap(), Answer::Unsupported);
        }
        judge(Err(Errno::IO)).unwrap_err();
    }
}

//! The files of the local store on the disk, and what makes them survive a power failure.
//!
//! What was written is in the memory of the operating system at first, and the disk has a memory
//! of its own. A power failure loses what was not synced from both, in any order.
//!
//! On macOS `fsync` hands a file to the disk, and only `F_FULLFSYNC` makes the disk write out
//! what it has. [`File::sync_all`] and [`File::sync_data`] do the second.

use super::map_redb;
use crate::limits::STORE_SYNC_THREADS;
use redb::{backends::FileBackend, Database, StorageBackend};
use space_core::{Result, SpaceError};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[cfg(test)]
pub(crate) mod power;

/// The database file and the directory of the extents.
pub(super) struct Disk {
    extents_dir: PathBuf,
    /// A handle of its own to the database file, to sync it beside `redb`.
    database: File,
    #[cfg(test)]
    database_path: PathBuf,
    /// Nothing more is written to the database file.
    is_frozen: Arc<AtomicBool>,
}

impl Disk {
    /// Open the database file at `path`, or create it if `is_new`.
    pub(super) fn open(
        path: &Path,
        extents_dir: PathBuf,
        is_new: bool,
    ) -> Result<(Self, Database)> {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(is_new)
            .mode(0o600);
        let database = options.open(path)?;
        // An empty file would become an empty database.
        if !is_new && database.metadata()?.len() == 0 {
            return Err(SpaceError::Validation {
                reason: "the database of the local store is empty".into(),
            });
        }
        forget_cached(&database);
        let backend = DatabaseFile::new(path, database.try_clone()?)?;
        let is_frozen = Arc::clone(&backend.is_frozen);
        let opened = Database::builder().create_with_backend(backend);
        let disk = Self {
            extents_dir,
            database,
            #[cfg(test)]
            database_path: path.to_path_buf(),
            is_frozen,
        };
        Ok((disk, opened.map_err(map_redb)?))
    }

    /// Keep the database file as it is from now on, whatever `redb` does. Its own end would
    /// otherwise make changes durable that refer to extents which are not.
    pub(super) fn freeze(&self) {
        self.is_frozen.store(true, Ordering::SeqCst);
    }

    /// Bring what `redb` has written so far to the disk. No commit becomes durable by this. It
    /// makes the next durable one shorter.
    pub(super) fn sync_database_pages(&self) -> io::Result<()> {
        #[cfg(test)]
        let sync = power::begin_sync(&self.database_path);
        #[cfg(target_os = "macos")]
        nix::unistd::fsync(&self.database)?;
        #[cfg(not(target_os = "macos"))]
        self.database.sync_data()?;
        #[cfg(test)]
        sync.end();
        Ok(())
    }

    /// Sync extent files, several at a time, because a file system can then sync them together.
    ///
    /// `is_needed` says whether a file that is not there should be. The files survive only after
    /// [`Disk::sync_extents_dir`].
    pub(super) fn sync_extents(
        &self,
        files: &[PathBuf],
        is_needed: impl Fn(&Path) -> bool + Sync,
    ) -> io::Result<()> {
        assert!(files.iter().all(|file| file.starts_with(&self.extents_dir)));
        let threads = files.len().clamp(1, STORE_SYNC_THREADS);
        let sync_share = |first: usize| {
            let mut own = files.iter().skip(first).step_by(threads);
            own.try_for_each(|file| match sync_extent(file) {
                Err(err) if err.kind() == io::ErrorKind::NotFound && !is_needed(file) => Ok(()),
                synced => synced,
            })
        };
        std::thread::scope(|scope| {
            let sync_share = &sync_share;
            let others: Vec<_> = (1..threads)
                .map(|first| scope.spawn(move || sync_share(first)))
                .collect();
            let mut synced = sync_share(0);
            for other in others {
                let ended = other.join();
                let panicked = || Err(io::Error::other("a thread that syncs extents panicked"));
                synced = synced.and(ended.unwrap_or_else(|_| panicked()));
            }
            synced
        })
    }

    /// Make the extents that were synced survive, with their names.
    pub(super) fn sync_extents_dir(&self) -> io::Result<()> {
        #[cfg(test)]
        let sync = power::begin_sync(&self.extents_dir);
        // On macOS this makes the disk write out the files, too.
        File::open(&self.extents_dir)?.sync_all()?;
        #[cfg(test)]
        sync.end();
        Ok(())
    }
}

/// Have the content of a file read from the disk again.
///
/// If Linux cannot write a page to the disk, it says so once and then takes the page for written.
/// A store that is opened again after such a failure would go on with a page that the disk does
/// not have, and be damaged by the next power failure. Pages that wait to be written stay.
#[cfg(target_os = "linux")]
pub(super) fn forget_cached(file: &File) {
    use nix::fcntl::{posix_fadvise, PosixFadviseAdvice::POSIX_FADV_DONTNEED};
    if let Err(error) = posix_fadvise(file, 0, 0, POSIX_FADV_DONTNEED) {
        tracing::debug!(%error, "the database may be read from memory");
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) const fn forget_cached(_: &File) {}

fn sync_extent(path: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    #[cfg(test)]
    let sync = power::begin_sync(path);
    sync_file(&file)?;
    #[cfg(test)]
    sync.end();
    Ok(())
}

/// Hand a file to the disk. It survives a power failure once the directory that has its name was
/// synced with [`File::sync_all`].
pub(super) fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    nix::unistd::fsync(file)?;
    #[cfg(not(target_os = "macos"))]
    file.sync_all()?;
    Ok(())
}

/// Write a new extent. A part of it that a failure or a crash leaves has a name that no row of
/// the database holds.
pub(super) fn write_extent(path: &Path, sealed: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let written = options
        .open(path)
        .and_then(|mut file| file.write_all(sealed));
    if let Err(err) = written {
        // A part of it may take the last free space.
        let _ = fs::remove_file(path);
        return Err(SpaceError::Io(err));
    }
    #[cfg(test)]
    power::note(path, power::Event::Create(sealed.to_vec()));
    Ok(())
}

/// Delete an extent that nothing needs. One that stays is deleted when the store is next opened.
pub(super) fn remove_extent(path: &Path) {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(%error, "a replaced extent stays until the store is opened again");
        }
        _ => {
            #[cfg(test)]
            power::note(path, power::Event::Remove);
        }
    }
}

/// A database file as `redb` uses it.
#[derive(Debug)]
pub(crate) struct DatabaseFile {
    file: FileBackend,
    /// Commits with `Durability::Eventual` need only be durable in their order.
    may_lag: bool,
    is_frozen: Arc<AtomicBool>,
    #[cfg(test)]
    path: PathBuf,
}

impl DatabaseFile {
    /// Use `file`, which is at `path`. It is locked until this is dropped.
    pub(crate) fn new(path: &Path, file: File) -> Result<Self> {
        assert!(path.file_name().is_some());
        Ok(Self {
            file: FileBackend::new(file).map_err(map_redb)?,
            may_lag: false,
            is_frozen: Arc::default(),
            #[cfg(test)]
            path: path.to_path_buf(),
        })
    }

    /// For a database whose content can be had again.
    pub(crate) fn that_may_lag(self) -> Self {
        Self {
            may_lag: true,
            ..self
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.is_frozen.load(Ordering::SeqCst) {
            return Err(io::Error::other("the local store is not written any more"));
        }
        Ok(())
    }
}

impl StorageBackend for DatabaseFile {
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }

    fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.file.read(offset, len)
    }

    /// `redb` writes the length into the file with its next durable commit, in one sync with
    /// everything else, and does not open a file that is shorter than it says. The disk may write
    /// that first, so a longer file is synced before anything can name its length. One that is
    /// longer than it says is no problem.
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.check()?;
        let grows = len > self.file.len()?;
        self.file.set_len(len)?;
        #[cfg(test)]
        power::note(&self.path, power::Event::SetLen(len));
        if grows {
            self.sync_data(true)?;
        }
        Ok(())
    }

    fn sync_data(&self, eventual: bool) -> io::Result<()> {
        self.check()?;
        #[cfg(test)]
        let sync = power::begin_sync(&self.path);
        // A weaker sync would let a reply overtake what it promises.
        self.file.sync_data(eventual && self.may_lag)?;
        #[cfg(test)]
        sync.end();
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.check()?;
        self.file.write(offset, data)?;
        #[cfg(test)]
        power::note(&self.path, power::Event::WriteAt(offset, data.to_vec()));
        Ok(())
    }
}

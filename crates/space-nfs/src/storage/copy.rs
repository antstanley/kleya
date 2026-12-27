//! Copying the files of a store that nobody has open, and reading the copy back from the disk.
//!
//! The old store can have the only copy of an edit and is deleted right after, so what the disk
//! has is compared and not what the memory of the operating system has.

use super::{
    disk::{forget_cached, sync_file},
    DATABASE_FILE_NEW, RESERVE_FILE,
};
use crate::{
    cache::CACHE_DIR,
    crash::{crash_point, full_disk_point, slow_copy_point},
    limits::{STORE_COPY_BUFFER_BYTES, STORE_SYNC_THREADS},
};
use space_core::{Result, SpaceError};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        OnceLock,
    },
};

/// Is told of each part that was read or written, in bytes. An error ends the work.
pub trait Advance: Fn(u64) -> Result<()> + Sync {}

impl<F: Fn(u64) -> Result<()> + Sync> Advance for F {}

struct StoreFile {
    /// Path below the store.
    path: PathBuf,
    bytes: u64,
    /// Digest of what was read when it was copied.
    digest: OnceLock<blake3::Hash>,
}

/// Files of a store, and the directories that hold them.
pub struct StoreFiles {
    /// Paths below the store. Each comes after the one that holds it.
    dirs: Vec<PathBuf>,
    files: Vec<StoreFile>,
}

impl StoreFiles {
    /// Everything in `store` that a copy needs. No content is only in the chunk cache, and the
    /// reserved space and a database that is still being created hold nothing.
    ///
    /// Fails on anything but regular files and directories, which a store never has.
    pub fn of(store: &Path) -> Result<Self> {
        let left_out = [CACHE_DIR, RESERVE_FILE, DATABASE_FILE_NEW].map(PathBuf::from);
        let mut found = Self {
            dirs: Vec::new(),
            files: Vec::new(),
        };
        let mut waiting = vec![PathBuf::new()];
        while let Some(dir) = waiting.pop() {
            for entry in fs::read_dir(store.join(&dir))? {
                let entry = entry?;
                let path = dir.join(entry.file_name());
                if left_out.contains(&path) {
                    continue;
                }
                let meta = entry.metadata()?;
                if meta.is_dir() {
                    found.dirs.push(path.clone());
                    waiting.push(path);
                } else if meta.is_file() {
                    found.files.push(StoreFile {
                        path,
                        bytes: meta.len(),
                        digest: OnceLock::new(),
                    });
                } else {
                    return Err(SpaceError::Validation {
                        reason: format!(
                            "'{}' is neither a file nor a directory, and no local store has that",
                            store.join(path).display()
                        ),
                    });
                }
            }
        }
        Ok(found)
    }

    /// Take the file `name` out, to copy it after all others.
    #[must_use]
    pub fn split_off(&mut self, name: &str) -> Self {
        let is_last = |file: &mut StoreFile| file.path == Path::new(name);
        let files: Vec<_> = self.files.extract_if(.., is_last).collect();
        assert!(files.len() <= 1);
        Self {
            dirs: Vec::new(),
            files,
        }
    }

    /// Size of all files together.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.bytes).sum()
    }

    /// Copy everything from the store `from` to the directory `to`, and sync it with its names
    /// below `to`. No file may be there yet.
    pub fn copy(&self, from: &Path, to: &Path, advance: &impl Advance) -> Result<()> {
        assert_ne!(from, to);
        for dir in &self.dirs {
            DirBuilder::new().mode(0o700).create(to.join(dir))?;
        }
        on_threads(&self.files, |file| {
            let digest = copy_file(&from.join(&file.path), &to.join(&file.path), file, advance)?;
            assert!(file.digest.set(digest).is_ok(), "a file is copied once");
            slow_copy_point(from);
            crash_point();
            Ok(())
        })?;
        for dir in self.dirs.iter().rev() {
            File::open(to.join(dir))?.sync_all()?;
        }
        // On macOS this makes the disk write out the files, too.
        File::open(to)?.sync_all()?;
        crash_point();
        Ok(())
    }

    /// Read the copy in `to` from the disk, and fail unless it is what [`Self::copy`] has read.
    pub fn compare(&self, to: &Path, advance: &impl Advance) -> Result<()> {
        on_threads(&self.files, |file| {
            let path = to.join(&file.path);
            let mut copy = open_uncached(&path)?;
            let mut hasher = blake3::Hasher::new();
            let bytes = read_through(&mut copy, advance, |part| {
                hasher.update(part);
                Ok(())
            })?;
            if bytes != file.bytes || file.digest.get() != Some(&hasher.finalize()) {
                return Err(SpaceError::Io(io::Error::other(format!(
                    "the copy at '{}' is not the same as the original",
                    path.display()
                ))));
            }
            crash_point();
            Ok(())
        })
    }
}

fn copy_file(
    from: &Path,
    to: &Path,
    file: &StoreFile,
    advance: &impl Advance,
) -> Result<blake3::Hash> {
    let mut source = open_uncached(from)?;
    let mut options = OpenOptions::new();
    let mut target = options.write(true).create_new(true).mode(0o600).open(to)?;
    keep_uncached(&target)?;
    let mut hasher = blake3::Hasher::new();
    let bytes = read_through(&mut source, advance, |part| {
        full_disk_point()?;
        hasher.update(part);
        target.write_all(part)
    })?;
    if bytes != file.bytes {
        return Err(SpaceError::Io(io::Error::other(format!(
            "'{}' changes while it is copied",
            from.display()
        ))));
    }
    sync_file(&target)?;
    Ok(hasher.finalize())
}

/// Read `file` to its end, in parts. Returns its size.
fn read_through(
    file: &mut File,
    advance: &impl Advance,
    mut take: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64> {
    let mut buffer = vec![0; STORE_COPY_BUFFER_BYTES];
    let mut bytes = 0;
    loop {
        let part = match file.read(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        if part == 0 {
            // Also for an empty file, so that no file is worked on after a cancellation.
            advance(0)?;
            return Ok(bytes);
        }
        take(&buffer[..part])?;
        bytes += part as u64;
        advance(part as u64)?;
    }
}

/// Open a regular file so that its content comes from the disk.
fn open_uncached(path: &Path) -> io::Result<File> {
    let no_link = nix::fcntl::OFlag::O_NOFOLLOW.bits();
    let mut options = OpenOptions::new();
    let file = options.read(true).custom_flags(no_link).open(path)?;
    forget_cached(&file);
    keep_uncached(&file)?;
    Ok(file)
}

/// On macOS a reader is given pages that are still in memory, so the writer must not leave any.
#[cfg(target_os = "macos")]
fn keep_uncached(file: &File) -> io::Result<()> {
    Ok(rustix::fs::fcntl_nocache(file, true)?)
}

/// Linux drops the pages of a synced file when it is asked to, in [`forget_cached`].
#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)] // As on macOS.
const fn keep_uncached(_: &File) -> io::Result<()> {
    Ok(())
}

/// Do `work` for every file, several at a time. After an error no further file is begun.
fn on_threads(files: &[StoreFile], work: impl Fn(&StoreFile) -> Result<()> + Sync) -> Result<()> {
    let (next, has_failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let share = || {
        while !has_failed.load(Ordering::SeqCst) {
            let Some(file) = files.get(next.fetch_add(1, Ordering::SeqCst)) else {
                break;
            };
            work(file).inspect_err(|_| has_failed.store(true, Ordering::SeqCst))?;
        }
        Ok(())
    };
    let threads = files.len().clamp(1, STORE_SYNC_THREADS);
    std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(share)).collect();
        let mut done = share();
        for other in others {
            let panicked = |_| {
                let why = "a thread that copies a local store panicked";
                Err(SpaceError::Io(io::Error::other(why)))
            };
            done = done.and(other.join().unwrap_or_else(panicked));
        }
        done
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt as _, sync::Mutex};

    const NOTHING: fn(u64) -> Result<()> = |_| Ok(());

    /// A store with files of sizes around that of the buffer, and what is left out of a copy.
    fn store() -> (tempfile::TempDir, BTreeMap<&'static str, Vec<u8>>) {
        let dir = tempfile::tempdir().unwrap();
        for name in ["store/upper/deep", "store/cache", "copy"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let of = |bytes: usize| (0..=250).cycle().take(bytes).collect::<Vec<u8>>();
        let files = BTreeMap::from([
            ("meta.redb", of(STORE_COPY_BUFFER_BYTES * 2 + 7)),
            ("store.json", of(90)),
            ("upper/empty", of(0)),
            ("upper/less", of(STORE_COPY_BUFFER_BYTES - 1)),
            ("upper/same", of(STORE_COPY_BUFFER_BYTES)),
            ("upper/deep/more", of(STORE_COPY_BUFFER_BYTES + 1)),
        ]);
        for (name, bytes) in &files {
            fs::write(dir.path().join("store").join(name), bytes).unwrap();
        }
        for name in ["cache/chunk", "reserve", "meta.redb.new"] {
            fs::write(dir.path().join("store").join(name), "left out").unwrap();
        }
        (dir, files)
    }

    #[test]
    fn a_copy_is_whole_at_the_edges_of_the_buffer() {
        let (dir, files) = store();
        let (from, to) = (dir.path().join("store"), dir.path().join("copy"));
        let mut most = StoreFiles::of(&from).unwrap();
        let total: usize = files.values().map(Vec::len).sum();
        assert_eq!(most.bytes(), total as u64);
        let last = most.split_off("store.json");
        assert_eq!(last.bytes(), 90);

        let done = Mutex::new(0);
        let count = |bytes| {
            *done.lock().unwrap() += bytes;
            Ok(())
        };
        most.copy(&from, &to, &count).unwrap();
        assert_eq!(*done.lock().unwrap(), total as u64 - 90);
        most.compare(&to, &count).unwrap();
        assert_eq!(*done.lock().unwrap(), 2 * (total as u64 - 90));
        assert!(!to.join("store.json").exists());
        last.copy(&from, &to, &NOTHING).unwrap();
        last.compare(&to, &NOTHING).unwrap();
        for (name, bytes) in &files {
            let copy = to.join(name);
            assert_eq!(&fs::read(&copy).unwrap(), bytes, "{name}");
            let mode = fs::metadata(copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        let copied = StoreFiles::of(&to).unwrap();
        assert_eq!(copied.files.len(), files.len());
        assert!(!to.join("cache").exists() && !to.join("reserve").exists());
    }

    #[test]
    fn a_damaged_copy_is_noticed() {
        let (dir, files) = store();
        let (from, to) = (dir.path().join("store"), dir.path().join("copy"));
        let copied = StoreFiles::of(&from).unwrap();
        copied.copy(&from, &to, &NOTHING).unwrap();
        for (name, bytes) in &files {
            let mut damaged = bytes.clone();
            match damaged.last_mut() {
                Some(byte) => *byte ^= 1,
                None => damaged.push(0),
            }
            fs::write(to.join(name), damaged).unwrap();
            let said = copied.compare(&to, &NOTHING).unwrap_err().to_string();
            assert!(said.contains(name), "{said}");
            fs::write(to.join(name), bytes).unwrap();
        }
        fs::remove_file(to.join("upper/same")).unwrap();
        assert!(copied.compare(&to, &NOTHING).is_err());
    }

    #[test]
    fn what_no_store_has_is_not_copied() {
        let (dir, _) = store();
        let from = dir.path().join("store");
        std::os::unix::fs::symlink("same", from.join("upper/link")).unwrap();
        let said = StoreFiles::of(&from).err().unwrap().to_string();
        assert!(said.contains("upper/link"), "{said}");
        fs::remove_file(from.join("upper/link")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(from.join("socket")).unwrap();
        assert!(StoreFiles::of(&from).is_err());
    }

    #[test]
    fn a_file_that_changes_or_is_there_already_fails_the_copy() {
        let (dir, _) = store();
        let (from, to) = (dir.path().join("store"), dir.path().join("copy"));
        let copied = StoreFiles::of(&from).unwrap();
        fs::write(
            from.join("store.json"),
            "longer than it was before".repeat(9),
        )
        .unwrap();
        let said = copied.copy(&from, &to, &NOTHING).unwrap_err().to_string();
        assert!(said.contains("changes while it is copied"), "{said}");
        let copied = StoreFiles::of(&from).unwrap();
        assert!(copied.copy(&from, &to, &NOTHING).is_err());
    }

    #[test]
    fn an_error_of_the_caller_ends_the_work() {
        let (dir, _) = store();
        let (from, to) = (dir.path().join("store"), dir.path().join("copy"));
        let copied = StoreFiles::of(&from).unwrap();
        let stop = |_| Err(SpaceError::Io(io::Error::other("enough")));
        let said = copied.copy(&from, &to, &stop).unwrap_err().to_string();
        assert!(said.contains("enough"), "{said}");
    }
}

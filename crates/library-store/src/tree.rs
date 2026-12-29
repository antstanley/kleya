//! Files below one directory, which are reached without following a link.
//!
//! Every directory on the way is opened relative to the one above it, so a link that somebody
//! puts in place meanwhile is refused and never followed. A file is replaced by a rename, right
//! after a last look at what it replaces.

use crate::attributes;
use kleya_core::{Error, Result};
use node_core::library::{
    harness::{IGNORE_FILE, TEMPORARY_FILE},
    limits::{LIBRARY_ENTRIES_MAX, LIBRARY_MERGE_ATTEMPTS_MAX},
    LibraryCause,
};
use rustix::{
    fs::{
        fchmod, fstat, linkat, mkdirat, open, openat, renameat, renameat_with, statat, unlinkat,
        AtFlags, Dir, FileType, Mode, OFlags, RenameFlags,
    },
    io::Errno,
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs::File,
    io::{Read as _, Write as _},
    os::fd::OwnedFd,
    path::Path,
};

/// Name of a file that is not complete yet. Writes follow one another under a lock, so one name
/// is enough, and what a stopped daemon has left behind is found again.
pub const TEMPORARY: &str = TEMPORARY_FILE;

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Nothing.
    Absent,
    /// A regular file with its permission bits.
    File { bytes: Vec<u8>, mode: u32 },
    /// A regular file above the limit of the reader, with its size.
    Large { size: u64, mode: u32 },
    /// Something that is neither read nor replaced.
    Refused(LibraryCause),
}

/// A change of the disk, or the moment before one. Tests stop or disturb it here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The entries of a directory become durable.
    Sync,
    /// A directory is created.
    CreateDirectory,
    /// The new contents are written beside the file.
    Prepare,
    /// The last look at the file before it changes.
    Look,
    /// The new contents take the name of the file.
    Replace,
    /// The file that was taken out is compared with what the new contents were made from.
    Compare,
    /// A file is removed.
    Remove,
    /// An empty directory is removed.
    RemoveDirectory,
}

/// Called before each step with its path.
#[cfg(test)]
pub type Hook = std::rc::Rc<dyn Fn(Step, &str) -> Result<()>>;

/// One directory and what is below it.
pub struct Tree {
    /// None for a directory that is not there, in which nothing is found or written.
    root: Option<OwnedFd>,
    /// Directories whose entries have changed and are not durable yet.
    unsynced: RefCell<BTreeSet<String>>,
    #[cfg(test)]
    pub hook: Option<Hook>,
    /// Whether the file system behaves as if it could not exchange two files.
    #[cfg(test)]
    pub cannot_exchange: bool,
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIRECTORY: Mode = Mode::RWXU;
const PERMISSIONS: u32 = 0o777;
/// A directory that gets its ignore file before it is moved into a project.
const NEW_DIRECTORY: &str = ".kleya-library.new";
/// Where Python keeps compiled modules, beside the script that imports them.
const PYTHON_CACHE: &[u8] = b"__pycache__";

/// Where the way to a file ends.
enum Way {
    Parent(OwnedFd),
    Absent,
    Refused(LibraryCause),
}

/// Open a directory whose own path may contain links.
pub fn open_root(root: &Path) -> Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    open(root, flags, Mode::empty()).map_err(io)
}

pub fn io(error: Errno) -> Error {
    Error::Io(error.into())
}

fn split(path: &str) -> Result<(&str, &str)> {
    let normal = |part: &str| !matches!(part, "" | "." | "..") && !part.contains('\0');
    if !path.split('/').all(normal) {
        return Err(crate::invalid("a path of the Library is not relative"));
    }
    Ok(path.rsplit_once('/').unwrap_or(("", path)))
}

pub(crate) fn permissions(mode: u32) -> Mode {
    // The type differs between Linux and macOS.
    #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast)]
    Mode::from_raw_mode((mode & PERMISSIONS) as rustix::fs::RawMode)
}

impl Tree {
    /// Open the directory `root`, whose own path may contain links.
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            root: Some(open_root(root)?),
            unsynced: RefCell::default(),
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            cannot_exchange: false,
        })
    }

    /// A directory that does not exist.
    pub fn absent() -> Self {
        Self {
            root: None,
            unsynced: RefCell::default(),
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            cannot_exchange: false,
        }
    }

    #[cfg(test)]
    fn step(&self, step: Step, path: &str) -> Result<()> {
        self.hook.as_ref().map_or(Ok(()), |hook| hook(step, path))
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // The same calls as in tests.
    fn step(&self, _: Step, _: &str) -> Result<()> {
        Ok(())
    }

    #[cfg(test)]
    fn can_exchange(&self) -> bool {
        !self.cannot_exchange
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self)] // The same call as in tests.
    const fn can_exchange(&self) -> bool {
        true
    }

    /// Open the directory `path`, or the root for an empty path.
    fn directory(&self, path: &str) -> Result<Way> {
        let Some(root) = &self.root else {
            return Ok(Way::Absent);
        };
        let mut at = root.try_clone()?;
        for part in path.split('/').filter(|part| !part.is_empty()) {
            at = match openat(&at, part, DIRECTORY, Mode::empty()) {
                Ok(below) => below,
                Err(Errno::NOENT) => return Ok(Way::Absent),
                Err(Errno::LOOP | Errno::NOTDIR | Errno::MLINK) => {
                    return Ok(Way::Refused(LibraryCause::Path));
                }
                Err(error) => return Err(io(error)),
            };
        }
        Ok(Way::Parent(at))
    }

    /// Whether there is a directory at `path`.
    pub fn has_directory(&self, path: &str) -> Result<bool> {
        Ok(matches!(self.directory(path)?, Way::Parent(_)))
    }

    /// Names in the directory `path`, or none if there is no such directory.
    pub fn names(&self, path: &str) -> Result<Vec<String>> {
        let Way::Parent(directory) = self.directory(path)? else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        for entry in Dir::read_from(&directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_str().unwrap_or_default();
            if !matches!(name, "" | "." | "..") {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// Whether the directory `path` has something else than `__pycache__` directories, which a
    /// script of a skill leaves behind. With `has_ignore_file`, the one in it is a rest of Kleya.
    /// An empty directory belongs to somebody too.
    pub fn is_taken(&self, path: &str, has_ignore_file: bool) -> Result<bool> {
        let Way::Parent(directory) = self.directory(path)? else {
            return Ok(false);
        };
        let (mut open, mut is_rest, mut is_top) = (vec![directory], false, true);
        let mut left = LIBRARY_ENTRIES_MAX;
        while let Some(directory) = open.pop() {
            for entry in Dir::read_from(&directory).map_err(io)? {
                let entry = entry.map_err(io)?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                left = left.saturating_sub(1);
                if is_top && has_ignore_file && name.to_bytes() == IGNORE_FILE.as_bytes() {
                    is_rest = true;
                    continue;
                }
                let below = openat(&directory, name, DIRECTORY, Mode::empty());
                match below {
                    Ok(_) if name.to_bytes() == PYTHON_CACHE => is_rest = true,
                    Ok(below) if left > 0 => open.push(below),
                    _ => return Ok(true),
                }
            }
            is_top = false;
        }
        Ok(!is_rest)
    }

    /// Whether there is something else than directories at or below `path`. If there is too much to
    /// look at, there is.
    pub fn has_file(&self, path: &str) -> Result<bool> {
        let (above, name) = split(path)?;
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(false);
        };
        let mut open = match openat(&parent, name, DIRECTORY, Mode::empty()) {
            Ok(directory) => vec![directory],
            Err(Errno::NOENT) => return Ok(false),
            Err(_) => return Ok(true),
        };
        let mut left = LIBRARY_ENTRIES_MAX;
        while let Some(directory) = open.pop() {
            for entry in Dir::read_from(&directory).map_err(io)? {
                let entry = entry.map_err(io)?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                left = left.saturating_sub(1);
                match openat(&directory, name, DIRECTORY, Mode::empty()) {
                    Ok(below) if left > 0 => open.push(below),
                    _ => return Ok(true),
                }
            }
        }
        Ok(false)
    }

    /// Create the directory `path` and those above it, for their owner only.
    pub fn create_directory(&self, path: &str) -> Result<()> {
        split(path)?;
        let ends = path
            .match_indices('/')
            .map(|(at, _)| at)
            .chain([path.len()]);
        for end in ends {
            let (above, name) = split(&path[..end])?;
            let Way::Parent(parent) = self.directory(above)? else {
                return Err(blocked());
            };
            if statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                continue;
            }
            self.step(Step::CreateDirectory, &path[..end])?;
            match mkdirat(&parent, name, PRIVATE_DIRECTORY) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(io(error)),
            }
            self.unsynced.borrow_mut().insert(above.to_owned());
        }
        Ok(())
    }

    /// Read the file at `path`, of which at most `max` bytes are kept.
    pub fn read(&self, path: &str, max: usize) -> Result<Found> {
        let (parent, name) = split(path)?;
        match self.directory(parent)? {
            Way::Parent(parent) => read_at(&parent, name, max),
            Way::Absent => Ok(Found::Absent),
            Way::Refused(cause) => Ok(Found::Refused(cause)),
        }
    }

    /// Like [`Self::read`], but a file that has another name too is refused, because a file that
    /// replaces it would have only one of them.
    pub fn read_sole(&self, path: &str, max: usize) -> Result<Found> {
        let (above, name) = split(path)?;
        let found = self.read(path, max)?;
        if let (Way::Parent(parent), Found::File { .. } | Found::Large { .. }) =
            (self.directory(above)?, &found)
        {
            match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(now) if now.st_nlink > 1 => return Ok(Found::Refused(LibraryCause::Path)),
                Ok(_) | Err(Errno::NOENT) => {}
                Err(error) => return Err(io(error)),
            }
        }
        Ok(found)
    }

    /// Give `path` new contents if it still is as `before`, which `max` bounded when it was read.
    /// Returns whether it was.
    pub fn write(
        &self,
        path: &str,
        (bytes, mode): (&[u8], u32),
        (before, max): (&Found, usize),
    ) -> Result<bool> {
        let (above, name) = split(path)?;
        if !above.is_empty() {
            self.create_directory(above)?;
        }
        let Way::Parent(parent) = self.directory(above)? else {
            return Err(blocked());
        };
        self.step(Step::Prepare, path)?;
        remove_temporary(&parent, TEMPORARY)?;
        let written = write_temporary(&parent, bytes, mode);
        let replaced = written.and_then(|()| {
            self.step(Step::Look, path)?;
            if read_at(&parent, name, max)? != *before {
                return Ok(false);
            }
            self.step(Step::Replace, path)?;
            self.unsynced.borrow_mut().insert(above.to_owned());
            take_name(&parent, name, *before == Found::Absent)
        });
        if !matches!(replaced, Ok(true)) {
            let _ = remove_temporary(&parent, TEMPORARY);
        }
        replaced
    }

    /// Create the file `path` for its owner, which appears with all of its contents at once. They
    /// are written in the directory of `nursery` before, where no other program looks at them.
    /// So does a new directory with its ignore file. Returns whether nothing was there.
    pub fn create_from(&self, nursery: &Self, path: &str, bytes: &[u8]) -> Result<bool> {
        let (above, name) = split(path)?;
        let Way::Parent(from) = nursery.directory("")? else {
            return Err(blocked());
        };
        if !self.has_directory(above)? {
            if name == IGNORE_FILE && self.create_directory_with(&from, above, bytes)? {
                return Ok(true);
            }
            self.create_directory(above)?;
        }
        let Way::Parent(parent) = self.directory(above)? else {
            return Err(blocked());
        };
        self.step(Step::Prepare, path)?;
        remove_temporary(&from, TEMPORARY)?;
        let written = write_temporary(&from, bytes, 0o600);
        let created = written.and_then(|()| {
            self.step(Step::Replace, path)?;
            self.unsynced.borrow_mut().insert(above.to_owned());
            match linkat(&from, TEMPORARY, &parent, name, AtFlags::empty()) {
                Ok(()) => Ok(true),
                Err(Errno::EXIST) => Ok(false),
                // Another file system, or one without a second name for a file.
                Err(Errno::XDEV | Errno::PERM | Errno::MLINK) => {
                    create_at_once(&parent, name, bytes)
                }
                Err(error) if is_unsupported(error) => create_at_once(&parent, name, bytes),
                Err(error) => Err(io(error)),
            }
        });
        let removed = remove_temporary(&from, TEMPORARY);
        created.and_then(|is_created| removed.map(|()| is_created))
    }

    /// Create the directory `path` with an ignore file in it, both at once. `jj` looks for an
    /// ignore file before it lists a directory, so it would record one that comes in between.
    /// Returns whether it was done, which another program or the file system can prevent.
    fn create_directory_with(&self, from: &OwnedFd, path: &str, bytes: &[u8]) -> Result<bool> {
        let (above, own) = split(path)?;
        if !above.is_empty() {
            self.create_directory(above)?;
        }
        let Way::Parent(parent) = self.directory(above)? else {
            return Err(blocked());
        };
        self.step(Step::CreateDirectory, path)?;
        clear_nursery(from)?;
        let created = prepare_directory(from, bytes).and_then(|()| {
            self.step(Step::Replace, path)?;
            self.unsynced.borrow_mut().insert(above.to_owned());
            match renameat_with(from, NEW_DIRECTORY, &parent, own, RenameFlags::NOREPLACE) {
                Ok(()) => Ok(true),
                Err(Errno::EXIST | Errno::NOTEMPTY | Errno::XDEV) => Ok(false),
                Err(error) if is_unsupported(error) => Ok(false),
                Err(error) => Err(io(error)),
            }
        });
        let cleared = clear_nursery(from);
        created.and_then(|is_created| cleared.map(|()| is_created))
    }

    /// Remove what a stopped change has left in this directory, which is a nursery.
    pub fn clear(&self) -> Result<()> {
        match self.directory("")? {
            Way::Parent(directory) => clear_nursery(&directory),
            Way::Absent | Way::Refused(_) => Ok(()),
        }
    }

    /// Add `bytes` to the end of the file `path` in one write if it still is as `before`. Returns
    /// whether it was.
    pub fn append(&self, path: &str, bytes: &[u8], (before, max): (&Found, usize)) -> Result<bool> {
        let (above, name) = split(path)?;
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(false);
        };
        self.step(Step::Look, path)?;
        if read_at(&parent, name, max)? != *before {
            return Ok(false);
        }
        self.step(Step::Replace, path)?;
        let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(openat(&parent, name, flags, Mode::empty()).map_err(io)?);
        let length = file.metadata()?.len();
        let written = write_once(&file, bytes);
        if written.is_err() {
            file.set_len(length)?;
        }
        written.and_then(|()| sync(&file)).map(|()| true)
    }

    /// Write new contents beside the file at `path`, with its mode, group, extended attributes and
    /// access list. Returns whether there still is a file.
    pub fn prepare(&self, path: &str, bytes: &[u8]) -> Result<bool> {
        let (above, name) = split(path)?;
        self.step(Step::Prepare, path)?;
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(false);
        };
        let beside = beside(name);
        remove_temporary(&parent, &beside)?;
        let old = match open_file(&parent, name) {
            Ok(old) => old,
            Err(Errno::NOENT | Errno::LOOP) => return Ok(false),
            Err(error) => return Err(io(error)),
        };
        let written = attributes::write_like(&old, &parent, &beside, bytes);
        if written.is_err() {
            let _ = remove_temporary(&parent, &beside);
        }
        written.map(|()| true)
    }

    /// Exchange the file at `path` with what [`Self::prepare`] has written, or take it away if
    /// `new` is none, and then look at the file that came out. If it is not as `before`, another
    /// program has written it in between, and it is put back. Returns whether it was.
    pub fn exchange(
        &self,
        path: &str,
        new: Option<&[u8]>,
        (before, max): (&Found, usize),
    ) -> Result<bool> {
        let (above, name) = split(path)?;
        let beside = beside(name);
        self.step(Step::Look, path)?;
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(false);
        };
        if read_at(&parent, name, max)? != *before {
            remove_temporary(&parent, &beside)?;
            return Ok(false);
        }
        self.step(Step::Replace, path)?;
        self.unsynced.borrow_mut().insert(above.to_owned());
        let ours = if new.is_some() {
            identity(&parent, &beside)?
        } else {
            None
        };
        let is_exchanged = if new.is_some() {
            self.can_exchange() && swap(&parent, &beside, name)?
        } else {
            renameat(&parent, name, &parent, &beside).map_err(io)?;
            true
        };
        if !is_exchanged {
            // The look before is all that this file system allows.
            renameat(&parent, &beside, &parent, name).map_err(io)?;
            return Ok(true);
        }
        self.step(Step::Compare, path)?;
        if read_at(&parent, &beside, max)? == *before {
            remove_temporary(&parent, &beside)?;
            return Ok(true);
        }
        give_back(&parent, name, ours)?;
        Ok(false)
    }

    /// End an exchange at `path` that was stopped. `from` is the file that the new contents were
    /// made from and `to` the new one, or none for a removal. A file that is neither was written by
    /// another program just before the exchange. It is put back, unless there is a later one.
    pub fn settle(
        &self,
        path: &str,
        is_from: &dyn Fn(&Found) -> bool,
        is_to: &dyn Fn(&Found) -> bool,
        max: usize,
    ) -> Result<()> {
        let (above, name) = split(path)?;
        let beside = beside(name);
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(());
        };
        let taken = read_at(&parent, &beside, max)?;
        if taken == Found::Absent {
            return Ok(());
        }
        let now = read_at(&parent, name, max)?;
        if !is_from(&taken) && !is_to(&taken) && is_to(&now) {
            self.unsynced.borrow_mut().insert(above.to_owned());
            return give_back(&parent, name, identity(&parent, name)?);
        }
        remove_temporary(&parent, &beside)
    }

    /// Remove the file at `path` if it still is as `before`. Returns whether it was.
    pub fn remove(&self, path: &str, (before, max): (&Found, usize)) -> Result<bool> {
        let (above, name) = split(path)?;
        self.step(Step::Look, path)?;
        let Way::Parent(parent) = self.directory(above)? else {
            return Ok(false);
        };
        if read_at(&parent, name, max)? != *before {
            return Ok(false);
        }
        self.step(Step::Remove, path)?;
        unlinkat(&parent, name, AtFlags::empty()).map_err(io)?;
        self.unsynced.borrow_mut().insert(above.to_owned());
        Ok(true)
    }

    /// Remove the directory `path` if it is empty. Returns whether nothing is left of it.
    pub fn remove_empty_directory(&self, path: &str) -> Result<bool> {
        let (above, name) = split(path)?;
        let parent = match self.directory(above)? {
            Way::Parent(parent) => parent,
            Way::Absent => return Ok(true),
            Way::Refused(_) => return Ok(false),
        };
        match self.directory(path)? {
            Way::Absent => return Ok(true),
            Way::Refused(_) => return Ok(false),
            Way::Parent(directory) if !is_empty(&directory)? => return Ok(false),
            Way::Parent(_) => {}
        }
        self.step(Step::RemoveDirectory, path)?;
        match unlinkat(&parent, name, AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(Errno::NOENT) => return Ok(true),
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR) => return Ok(false),
            Err(error) => return Err(io(error)),
        }
        self.unsynced.borrow_mut().insert(above.to_owned());
        Ok(true)
    }

    /// Remove what a stopped daemon has left beside `path`.
    pub fn remove_leftover(&self, path: &str) -> Result<()> {
        let (above, name) = split(path)?;
        match self.directory(above)? {
            Way::Parent(parent) => {
                remove_temporary(&parent, &beside(name))?;
                remove_temporary(&parent, TEMPORARY)
            }
            Way::Absent | Way::Refused(_) => Ok(()),
        }
    }

    /// Give the directory `from` the name `to`, which nothing has yet.
    pub fn rename_directory(&self, from: &str, to: &str) -> Result<()> {
        let ((from_above, from_name), (to_above, to_name)) = (split(from)?, split(to)?);
        let (Way::Parent(old), Way::Parent(new)) =
            (self.directory(from_above)?, self.directory(to_above)?)
        else {
            return Err(blocked());
        };
        self.step(Step::Replace, to)?;
        renameat(&old, from_name, &new, to_name).map_err(io)?;
        let above = [from_above, to_above].map(str::to_owned);
        self.unsynced.borrow_mut().extend(above);
        Ok(())
    }

    /// Make every change so far durable.
    pub fn sync(&self) -> Result<()> {
        let unsynced = self.unsynced.borrow().clone();
        for path in unsynced {
            self.step(Step::Sync, &path)?;
            // A directory that was removed since has nothing to keep.
            if let Way::Parent(directory) = self.directory(&path)? {
                sync(&File::from(directory))?;
            }
            // Those after one that fails are for the next call.
            self.unsynced.borrow_mut().remove(&path);
        }
        Ok(())
    }
}

/// The name of new contents that will be exchanged with the file `name`. Links can bring several
/// configuration files into one directory, so each has a name of its own.
fn beside(name: &str) -> String {
    let digest = blake3::hash(name.as_bytes()).to_hex();
    format!(".kleya-library.{}.tmp", &digest[..16])
}

/// Wait until a file or directory is on the disk.
#[cfg(not(test))]
pub(crate) fn sync(file: &File) -> Result<()> {
    Ok(file.sync_all()?)
}

/// No test ends the machine, so none can see a difference. There are thousands of these calls, and
/// the tests of `kleya-noded` and `kleya` make them.
#[cfg(test)]
pub(crate) fn sync(file: &File) -> Result<()> {
    file.metadata()?;
    Ok(())
}

/// Whether a file system says that it does not have a call. Some give two names to one answer.
pub(crate) fn is_unsupported(error: Errno) -> bool {
    [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error)
}

/// Exchange two files in one step, unless the file system cannot.
fn swap(parent: &OwnedFd, one: &str, other: &str) -> Result<bool> {
    match renameat_with(parent, one, parent, other, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(true),
        Err(error) if is_unsupported(error) => Ok(false),
        Err(error) => Err(io(error)),
    }
}

/// Put the file back that was taken out for `name`, because another program had just written it.
/// If that program has written once more since, its last file stays. `ours` is the file that has
/// the name if it has not, or none if there should be no file.
fn give_back(parent: &OwnedFd, name: &str, ours: Option<Identity>) -> Result<()> {
    let beside = beside(name);
    if ours.is_none() {
        match linkat(parent, &beside, parent, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::EXIST) => return remove_temporary(parent, &beside),
            Err(error) => return Err(io(error)),
        }
    }
    // What comes out of the next exchange, if nobody else writes.
    let mut expected = ours;
    for _ in 0..LIBRARY_MERGE_ATTEMPTS_MAX {
        let returned = identity(parent, &beside)?;
        if !swap(parent, &beside, name)? {
            break;
        }
        if identity(parent, &beside)? == expected {
            return remove_temporary(parent, &beside);
        }
        expected = returned;
    }
    Err(crate::failure(&format!(
        "another program keeps changing {name}"
    )))
}

/// Number of a file, and the time of its last change, for a program that writes in place.
type Identity = (u64, i128, i128);

/// Which file has a name, or none.
fn identity(parent: &OwnedFd, name: &str) -> Result<Option<Identity>> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        // The types differ between Linux and macOS.
        Ok(found) => Ok(Some((
            found.st_ino,
            i128::from(found.st_mtime),
            i128::from(found.st_mtime_nsec),
        ))),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(io(error)),
    }
}

fn blocked() -> Error {
    crate::failure("a directory of the Library was replaced by something else")
}

fn is_empty(directory: &OwnedFd) -> Result<bool> {
    for entry in Dir::read_from(directory).map_err(io)? {
        if !matches!(entry.map_err(io)?.file_name().to_bytes(), b"." | b"..") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Open a file to read it, whatever has taken its place since somebody looked.
fn open_file(parent: &OwnedFd, name: &str) -> rustix::io::Result<OwnedFd> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    openat(parent, name, flags, Mode::empty())
}

fn read_at(parent: &OwnedFd, name: &str, max: usize) -> Result<Found> {
    // Before it is opened, because that alone can change something in a device or pipe.
    let found = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(found) => found,
        Err(Errno::NOENT) => return Ok(Found::Absent),
        Err(error) => return Err(io(error)),
    };
    if FileType::from_raw_mode(found.st_mode) != FileType::RegularFile {
        return Ok(Found::Refused(LibraryCause::Path));
    }
    if found.st_uid != rustix::process::geteuid().as_raw() {
        return Ok(Found::Refused(LibraryCause::Owner));
    }
    let file = match open_file(parent, name) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(Found::Absent),
        Err(Errno::LOOP) => return Ok(Found::Refused(LibraryCause::Path)),
        Err(error) => return Err(io(error)),
    };
    let found = fstat(&file).map_err(io)?;
    if FileType::from_raw_mode(found.st_mode) != FileType::RegularFile {
        return Ok(Found::Refused(LibraryCause::Path));
    }
    #[allow(clippy::useless_conversion)] // macOS has 16 bits.
    let mode = u32::from(Mode::from_raw_mode(found.st_mode).bits()) & PERMISSIONS;
    let mut bytes = Vec::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    File::from(file).take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        let size = u64::try_from(found.st_size).unwrap_or(limit);
        return Ok(Found::Large { size, mode });
    }
    Ok(Found::File { bytes, mode })
}

/// Create the file for new contents, which nothing may have created before.
pub(crate) fn create_temporary(parent: &OwnedFd, name: &str) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(parent, name, flags, permissions(0o600))
}

fn write_temporary(parent: &OwnedFd, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = File::from(create_temporary(parent, TEMPORARY).map_err(io)?);
    file.write_all(bytes)?;
    // After the contents, and whatever the umask is.
    fchmod(&file, permissions(mode)).map_err(io)?;
    sync(&file)
}

/// Create a directory with an ignore file in the nursery `from`.
fn prepare_directory(from: &OwnedFd, bytes: &[u8]) -> Result<()> {
    mkdirat(from, NEW_DIRECTORY, PRIVATE_DIRECTORY).map_err(io)?;
    let directory = openat(from, NEW_DIRECTORY, DIRECTORY, Mode::empty()).map_err(io)?;
    write_temporary(&directory, bytes, 0o600)?;
    renameat(&directory, TEMPORARY, &directory, IGNORE_FILE).map_err(io)?;
    sync(&File::from(directory))
}

fn clear_nursery(from: &OwnedFd) -> Result<()> {
    remove_temporary(from, TEMPORARY)?;
    let directory = match openat(from, NEW_DIRECTORY, DIRECTORY, Mode::empty()) {
        Ok(directory) => directory,
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(io(error)),
    };
    for name in [TEMPORARY, IGNORE_FILE] {
        remove_temporary(&directory, name)?;
    }
    unlinkat(from, NEW_DIRECTORY, AtFlags::REMOVEDIR).map_err(io)
}

/// Write everything with one call, so that nobody sees a part of it.
fn write_once(mut file: &File, bytes: &[u8]) -> Result<()> {
    if file.write(bytes)? == bytes.len() {
        return Ok(());
    }
    Err(Error::Io(std::io::ErrorKind::StorageFull.into()))
}

/// Create a file in its place. Only for a moment it is there without its contents.
fn create_at_once(parent: &OwnedFd, name: &str, bytes: &[u8]) -> Result<bool> {
    let file = match create_temporary(parent, name) {
        Ok(file) => File::from(file),
        Err(Errno::EXIST) => return Ok(false),
        Err(error) => return Err(io(error)),
    };
    let written = write_once(&file, bytes);
    if written.is_err() {
        remove_temporary(parent, name)?;
    }
    written.and_then(|()| sync(&file)).map(|()| true)
}

fn remove_temporary(parent: &OwnedFd, name: &str) -> Result<()> {
    match unlinkat(parent, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(io(error)),
    }
}

/// Give the complete file its name. A new file never replaces one that appeared meanwhile.
fn take_name(parent: &OwnedFd, name: &str, is_new: bool) -> Result<bool> {
    if !is_new {
        renameat(parent, TEMPORARY, parent, name).map_err(io)?;
        return Ok(true);
    }
    match linkat(parent, TEMPORARY, parent, name, AtFlags::empty()) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Ok(false),
        Err(error) => return Err(io(error)),
    }
    // The file is in place, and what is left of its other name is removed with the next one.
    let _ = remove_temporary(parent, TEMPORARY);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{fcntl_getfd, FdFlags};
    use std::os::unix::fs::symlink;

    fn root_of(tree: &Tree) -> &OwnedFd {
        tree.root.as_ref().unwrap()
    }

    #[test]
    fn a_tree_is_a_directory_that_no_other_program_inherits() {
        let root = tempfile::tempdir().unwrap();
        let tree = Tree::open(root.path()).unwrap();
        let flags = fcntl_getfd(tree.root.as_ref().unwrap()).unwrap();
        assert!(flags.contains(FdFlags::CLOEXEC));
        let file = root.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(Tree::open(&file).is_err());
    }

    #[test]
    fn a_file_is_opened_without_a_link_a_wait_or_an_heir() {
        let root = tempfile::tempdir().unwrap();
        let tree = Tree::open(root.path()).unwrap();
        let at = |name: &str| root.path().join(name);
        let is_inherited = |file: &OwnedFd| {
            let flags = fcntl_getfd(file).unwrap();
            !flags.contains(FdFlags::CLOEXEC)
        };
        std::fs::write(at("file"), "x").unwrap();
        symlink(at("file"), at("link")).unwrap();
        let file = open_file(root_of(&tree), "file").unwrap();
        assert!(!is_inherited(&file));
        assert_eq!(open_file(root_of(&tree), "link").unwrap_err(), Errno::LOOP);
        // Without its flag, a pipe is only open when somebody writes into it.
        let flags = rustix::fs::fcntl_getfl(&file).unwrap();
        assert!(flags.contains(OFlags::NONBLOCK));

        let new = create_temporary(root_of(&tree), TEMPORARY).unwrap();
        assert!(!is_inherited(&new));
        assert_eq!(
            create_temporary(root_of(&tree), TEMPORARY).unwrap_err(),
            Errno::EXIST
        );
        remove_temporary(root_of(&tree), TEMPORARY).unwrap();
        symlink(at("absent"), at(TEMPORARY)).unwrap();
        assert_eq!(
            create_temporary(root_of(&tree), TEMPORARY).unwrap_err(),
            Errno::EXIST
        );
        assert!(!at("absent").exists());
    }

    #[test]
    fn a_file_of_another_user_is_refused() {
        let tree = Tree::open(Path::new("/etc")).unwrap();
        let found = tree.read("passwd", 0).unwrap();
        let is_root = rustix::process::geteuid().is_root();
        let is_refused = found == Found::Refused(LibraryCause::Owner);
        assert_eq!(is_refused, !is_root, "{found:?}");
    }

    #[test]
    fn a_file_appears_as_a_whole_or_not_at_all() {
        let root = tempfile::tempdir().unwrap();
        let nursery = tempfile::tempdir().unwrap();
        let (tree, from) = (
            Tree::open(root.path()).unwrap(),
            Tree::open(nursery.path()).unwrap(),
        );
        let read = |name: &str| std::fs::read_to_string(root.path().join(name)).unwrap();
        assert!(tree.create_from(&from, "a/b", b"x").unwrap());
        assert!(!tree.create_from(&from, "a/b", b"y").unwrap());
        assert_eq!(read("a/b"), "x");
        // A stopped change has left something in the nursery.
        let new = nursery.path().join(NEW_DIRECTORY);
        for (path, left) in [("d/e/.gitignore", TEMPORARY), ("f/.gitignore", IGNORE_FILE)] {
            std::fs::create_dir(&new).unwrap();
            std::fs::write(new.join(left), "old").unwrap();
            assert!(tree.create_from(&from, path, b"x").unwrap());
            assert_eq!(read(path), "x");
            let directory = root.path().join(path);
            let directory = directory.parent().unwrap();
            assert_eq!(std::fs::read_dir(directory).unwrap().count(), 1);
        }
        std::fs::create_dir(&new).unwrap();
        from.clear().unwrap();
        assert!(!new.exists());
        // A directory that another program creates meanwhile is not replaced.
        std::fs::create_dir(root.path().join("g")).unwrap();
        for directory in ["a", "g"] {
            let from = root_of(&from);
            assert!(!tree.create_directory_with(from, directory, b"y").unwrap());
            assert!(!root.path().join(directory).join(IGNORE_FILE).exists());
        }
        assert_eq!(std::fs::read_dir(nursery.path()).unwrap().count(), 0);
        // The way for two file systems.
        assert!(create_at_once(root_of(&tree), "c", b"x").unwrap());
        assert!(!create_at_once(root_of(&tree), "c", b"y").unwrap());
        assert_eq!(read("c"), "x");

        let before = tree.read("c", 9).unwrap();
        assert!(tree.append("c", b"y", (&before, 9)).unwrap());
        assert!(!tree.append("c", b"z", (&before, 9)).unwrap());
        assert!(!tree.append("absent/c", b"z", (&Found::Absent, 9)).unwrap());
        assert_eq!(read("c"), "xy");
        // Nothing can be written there.
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full");
        if let Ok(full) = full {
            write_once(&full, b"x").unwrap_err();
        }
    }

    #[test]
    fn a_directory_that_is_not_durable_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let mut tree = Tree::open(root.path()).unwrap();
        for name in ["a/file", "b/file", "c/file"] {
            let is_written = tree.write(name, (b"x", 0o600), (&Found::Absent, 0));
            assert!(is_written.unwrap());
        }
        tree.hook = Some(std::rc::Rc::new(|_, path| {
            if path == "b" {
                return Err(io(Errno::NOSPC));
            }
            Ok(())
        }));
        tree.sync().unwrap_err();
        assert!(tree.unsynced.borrow().iter().eq(["b", "c"]));
        tree.hook = None;
        tree.sync().unwrap();
        assert!(tree.unsynced.borrow().is_empty());
    }
}

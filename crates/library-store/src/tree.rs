//! Files below one directory, which are reached without following a link.
//!
//! Every directory on the way is opened relative to the one above it, so a link that somebody
//! puts in place meanwhile is refused and never followed. A file is replaced by a rename, right
//! after a last look at what it replaces.

use kleya_core::{Error, Result};
use node_core::library::LibraryCause;
use rustix::{
    fs::{
        fchmod, fstat, linkat, mkdirat, open, openat, renameat, statat, unlinkat, AtFlags, Dir,
        FileType, Mode, OFlags,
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
/// is enough, and what a stopped daemon has left behind is found again. No skill can have it.
pub const TEMPORARY: &str = ".kleya-library.tmp";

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
    root: OwnedFd,
    /// Directories whose entries have changed and are not durable yet.
    unsynced: RefCell<BTreeSet<String>>,
    #[cfg(test)]
    pub hook: Option<Hook>,
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIRECTORY: Mode = Mode::RWXU;
const PERMISSIONS: u32 = 0o777;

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

fn permissions(mode: u32) -> Mode {
    // The type differs between Linux and macOS.
    #[allow(clippy::cast_possible_truncation, clippy::unnecessary_cast)]
    Mode::from_raw_mode((mode & PERMISSIONS) as rustix::fs::RawMode)
}

impl Tree {
    /// Open the directory `root`, whose own path may contain links.
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            root: open_root(root)?,
            unsynced: RefCell::default(),
            #[cfg(test)]
            hook: None,
        })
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

    /// Open the directory `path`, or the root for an empty path.
    fn directory(&self, path: &str) -> Result<Way> {
        let mut at = self.root.try_clone()?;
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
        remove_temporary(&parent)?;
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
            let _ = remove_temporary(&parent);
        }
        replaced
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
        match self.directory(split(path)?.0)? {
            Way::Parent(parent) => remove_temporary(&parent),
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
                File::from(directory).sync_all()?;
            }
            // Those after one that fails are for the next call.
            self.unsynced.borrow_mut().remove(&path);
        }
        Ok(())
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
fn create_temporary(parent: &OwnedFd) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(parent, TEMPORARY, flags, permissions(0o600))
}

fn write_temporary(parent: &OwnedFd, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = File::from(create_temporary(parent).map_err(io)?);
    file.write_all(bytes)?;
    // After the contents, and whatever the umask is.
    fchmod(&file, permissions(mode)).map_err(io)?;
    Ok(file.sync_all()?)
}

fn remove_temporary(parent: &OwnedFd) -> Result<()> {
    match unlinkat(parent, TEMPORARY, AtFlags::empty()) {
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
    let _ = remove_temporary(parent);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{fcntl_getfd, FdFlags};
    use std::os::unix::fs::symlink;

    #[test]
    fn a_tree_is_a_directory_that_no_other_program_inherits() {
        let root = tempfile::tempdir().unwrap();
        let tree = Tree::open(root.path()).unwrap();
        let flags = fcntl_getfd(&tree.root).unwrap();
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
        let file = open_file(&tree.root, "file").unwrap();
        assert!(!is_inherited(&file));
        assert_eq!(open_file(&tree.root, "link").unwrap_err(), Errno::LOOP);
        // Without its flag, a pipe is only open when somebody writes into it.
        let flags = rustix::fs::fcntl_getfl(&file).unwrap();
        assert!(flags.contains(OFlags::NONBLOCK));

        let new = create_temporary(&tree.root).unwrap();
        assert!(!is_inherited(&new));
        assert_eq!(create_temporary(&tree.root).unwrap_err(), Errno::EXIST);
        remove_temporary(&tree.root).unwrap();
        symlink(at("absent"), at(TEMPORARY)).unwrap();
        assert_eq!(create_temporary(&tree.root).unwrap_err(), Errno::EXIST);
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

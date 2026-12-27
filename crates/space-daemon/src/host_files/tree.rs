//! Deleting and measuring a directory tree that programs may change meanwhile.
//!
//! Each directory is opened relative to the one above and never through a symbolic link, so
//! nothing outside the tree is touched, whatever a program puts into it. A directory on which
//! another file system is mounted is not entered either.

use crate::limits::{HOST_FILES_DELETE_PASSES_MAX, HOST_FILES_OPEN_DIRS_MAX};
#[cfg(target_os = "linux")]
use crate::local_store::volume::mount_id;
use nix::{
    dir::{Dir, Type},
    errno::Errno,
    fcntl::{open, openat, renameat, AtFlags, OFlag},
    sys::stat::{fchmodat, fstatat, FchmodatFlags, FileStat, Mode, SFlag},
    unistd::{unlinkat, UnlinkatFlags},
};
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString},
    fs::File,
    io,
    os::{fd::OwnedFd, unix::fs::MetadataExt as _},
    path::Path,
};

const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);
/// What this needs of a directory to delete what is in it.
const OWNER_ALL: u32 = 0o700;

/// The entry `name` of `dir` itself, also if it is a link. `None` if there is none.
pub(super) fn look(dir: &File, name: &CStr) -> io::Result<Option<FileStat>> {
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::ENOENT) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

pub(super) fn is_dir(stat: &FileStat) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR
}

/// Open the directory `name` in `dir`, which must not be a link.
pub(super) fn open_dir(dir: &File, name: &CStr) -> io::Result<File> {
    Ok(openat(dir, name, DIR_FLAGS, Mode::empty())?.into())
}

/// The same for a path, of which only the last part is checked.
pub(super) fn open_path(path: &Path) -> io::Result<File> {
    Ok(open(path, DIR_FLAGS, Mode::empty())?.into())
}

/// Like [`open_dir`], but not if another file system is mounted there, or the same one once more.
#[cfg(target_os = "linux")]
fn open_same_mount(dir: &File, name: &CStr) -> nix::Result<OwnedFd> {
    use nix::fcntl::{openat2, OpenHow, ResolveFlag};
    let how = OpenHow::new()
        .flags(DIR_FLAGS)
        .resolve(ResolveFlag::RESOLVE_NO_XDEV | ResolveFlag::RESOLVE_NO_SYMLINKS);
    match openat2(dir, name, how) {
        // Older than Linux 5.6, or a filter that does not know the call.
        Err(Errno::ENOSYS | Errno::EPERM) => open_and_compare(dir, name),
        opened => opened,
    }
}

/// The same without the newer call. The device tells nothing about a directory of the same file
/// system that is mounted there.
#[cfg(target_os = "linux")]
fn open_and_compare(dir: &File, name: &CStr) -> nix::Result<OwnedFd> {
    let opened = File::from(openat(dir, name, DIR_FLAGS, Mode::empty())?);
    match (mount_id(dir), mount_id(&opened)) {
        (Ok(above), Ok(own)) if above == own => Ok(opened.into()),
        _ => Err(Errno::EXDEV),
    }
}

#[cfg(not(target_os = "linux"))]
fn open_same_mount(dir: &File, name: &CStr) -> nix::Result<OwnedFd> {
    openat(dir, name, DIR_FLAGS, Mode::empty())
}

/// Open a directory below `dir` that is on the device `dev`.
fn enter(dir: &File, name: &CStr, dev: u64) -> io::Result<File> {
    let entered = File::from(open_same_mount(dir, name)?);
    if entered.metadata()?.dev() == dev {
        return Ok(entered);
    }
    Err(Errno::EXDEV.into())
}

/// The same for a directory whose content is to be deleted. Its owner gets every right to it.
fn enter_to_delete(dir: &File, name: &CStr, dev: u64) -> io::Result<File> {
    let allow = || {
        let mode = Mode::from_bits_truncate(0o700);
        // Fails for a link that has taken its place.
        fchmodat(dir, name, mode, FchmodatFlags::NoFollowSymlink)
    };
    let entered = match enter(dir, name, dev) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            allow()?;
            enter(dir, name, dev)?
        }
        entered => entered?,
    };
    if entered.metadata()?.mode() & OWNER_ALL != OWNER_ALL {
        nix::sys::stat::fchmod(&entered, Mode::from_bits_truncate(OWNER_ALL as _))?;
    }
    Ok(entered)
}

/// Names in `dir` and whether each is a directory, as far as the file system tells.
fn entries(dir: &File) -> io::Result<Vec<(CString, Option<bool>)>> {
    // A descriptor of its own, because the position in the listing belongs to it.
    let own = openat(dir, c".", DIR_FLAGS, Mode::empty())?;
    let mut listed = Vec::new();
    for entry in Dir::from_fd(own)?.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            let is_dir = entry.file_type().map(|kind| kind == Type::Directory);
            listed.push((name.to_owned(), is_dir));
        }
    }
    Ok(listed)
}

/// Names in `dir`.
pub(super) fn names(dir: &File) -> io::Result<Vec<CString>> {
    let listed = entries(dir)?;
    Ok(listed.into_iter().map(|(name, _)| name).collect())
}

fn is_dir_entry(dir: &File, name: &CStr, told: Option<bool>) -> io::Result<bool> {
    match told {
        Some(told) => Ok(told),
        None => Ok(look(dir, name)?.as_ref().is_some_and(is_dir)),
    }
}

/// Success also if somebody else has removed the entry.
fn gone(removed: nix::Result<()>) -> io::Result<()> {
    match removed {
        Err(Errno::ENOENT) => Ok(()),
        other => Ok(other?),
    }
}

/// A directory whose content is being deleted.
struct Level {
    dir: File,
    name: CString,
    waiting: Vec<(CString, Option<bool>)>,
    passes: usize,
    /// Whether something in it could not be deleted. Emptying it again would not help, and with
    /// every directory above doing the same it would take for ever.
    has_failed: bool,
}

impl Level {
    fn enter(above: &File, name: &CStr, dev: u64) -> io::Result<Self> {
        let dir = enter_to_delete(above, name, dev)?;
        Ok(Self {
            waiting: entries(&dir)?,
            dir,
            name: name.to_owned(),
            passes: 1,
            has_failed: false,
        })
    }

    /// Remove the directory itself, unless there is more to delete in it first.
    fn leave(&mut self, above: &File) -> io::Result<bool> {
        match unlinkat(above, self.name.as_c_str(), UnlinkatFlags::RemoveDir) {
            Err(Errno::ENOTEMPTY | Errno::EEXIST)
                if !self.has_failed && self.passes < HOST_FILES_DELETE_PASSES_MAX =>
            {
                // A program has written to it since it was listed.
                self.passes += 1;
                self.waiting = entries(&self.dir)?;
                Ok(false)
            }
            removed => gone(removed).map(|()| true),
        }
    }
}

/// Delete one entry of `dir` that is no directory, or enter it if it is one.
fn remove_entry(dir: &File, name: &CStr, told: Option<bool>, dev: u64) -> io::Result<Below> {
    if is_dir_entry(dir, name, told)? {
        return match Level::enter(dir, name, dev) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            // A program has put a link or a file in its place since it was listed.
            Err(err) if is_other(&err) => unlink(dir, name),
            entered => entered.map(Some),
        };
    }
    unlink(dir, name)
}

fn unlink(dir: &File, name: &CStr) -> io::Result<Below> {
    gone(unlinkat(dir, name, UnlinkatFlags::NoRemoveDir)).map(|()| None)
}

/// Whether opening a directory has failed because it is a link or a file.
fn is_other(err: &io::Error) -> bool {
    let errno = err.raw_os_error().map(Errno::from_raw);
    matches!(errno, Some(Errno::ELOOP | Errno::ENOTDIR))
}

/// The directory to go on with, if there is one.
type Below = Option<Level>;

/// Gives a name that nothing in the top directory has.
pub(super) type Aside<'a> = &'a dyn Fn() -> io::Result<CString>;

/// Delete the entry `name` of `top` with everything in it. What cannot be deleted stays, and the
/// first reason is returned after the rest is gone.
///
/// A directory that lies too deep is moved up to `top` first, under a name that `aside` gives it,
/// so that a tree of any depth needs few open files. The caller deletes these too.
pub(super) fn remove(top: &File, name: &CStr, aside: Aside<'_>) -> io::Result<()> {
    let dev = top.metadata()?.dev();
    let mut failed: Option<io::Error> = None;
    let mut levels: Vec<Level> = remove_entry(top, name, None, dev)?.into_iter().collect();
    while let Some(mut level) = levels.pop() {
        assert!(
            levels.len() < HOST_FILES_OPEN_DIRS_MAX,
            "few directories are open"
        );
        let step = if let Some((name, told)) = level.waiting.pop() {
            let below = remove_entry(&level.dir, &name, told, dev);
            let has_room = levels.len() + 1 < HOST_FILES_OPEN_DIRS_MAX;
            let below = match below {
                Ok(Some(below)) if !has_room => move_up(&level, &below, top, aside),
                below => below,
            };
            levels.push(level);
            below
        } else {
            let above = levels.last().map_or(top, |level| &level.dir);
            level.leave(above).map(|left| (!left).then_some(level))
        };
        match step {
            Ok(next) => levels.extend(next),
            Err(err) => {
                failed = failed.or(Some(err));
                // The directory with the entry, whether or not that was a directory itself.
                if let Some(level) = levels.last_mut() {
                    level.has_failed = true;
                }
            }
        }
    }
    match look(top, name)? {
        None => Ok(()),
        Some(_) => Err(failed.unwrap_or_else(|| Errno::ENOTEMPTY.into())),
    }
}

/// Move the directory `below` out of `level` up to `top`.
fn move_up(level: &Level, below: &Level, top: &File, aside: Aside<'_>) -> io::Result<Below> {
    let new = aside()?;
    renameat(&level.dir, below.name.as_c_str(), top, new.as_c_str())?;
    Ok(None)
}

/// What a tree takes on the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Size {
    pub(super) bytes: u64,
    /// Whether everything was counted.
    pub(super) complete: bool,
}

/// Bytes in one of the blocks that `stat` counts, whatever the file system uses.
const STAT_BLOCK_BYTES: u64 = 512;

/// Add up what the directory `dir` takes, as long as `go_on` says so.
///
/// A file with several names counts once. What is on another file system, too deep or not
/// readable is left out, and the size is then a lower bound.
pub(super) fn measure(dir: File, go_on: &mut dyn FnMut() -> bool) -> io::Result<Size> {
    let dev = dir.metadata()?.dev();
    let mut size = Size {
        bytes: 0,
        complete: true,
    };
    let mut several_names = BTreeSet::new();
    let waiting = names(&dir)?;
    let mut levels = vec![(dir, waiting)];
    while let Some((dir, waiting)) = levels.last_mut() {
        let Some(name) = waiting.pop() else {
            levels.pop();
            continue;
        };
        if !go_on() {
            size.complete = false;
            return Ok(size);
        }
        let stat = match look(dir, &name) {
            Ok(Some(stat)) => stat,
            Ok(None) => continue,
            Err(_) => {
                size.complete = false;
                continue;
            }
        };
        let is_dir = is_dir(&stat);
        if is_dir || stat.st_nlink == 1 || several_names.insert(stat.st_ino) {
            let blocks = u64::try_from(stat.st_blocks).unwrap_or(0);
            size.bytes = size
                .bytes
                .saturating_add(blocks.saturating_mul(STAT_BLOCK_BYTES));
        }
        if !is_dir {
            continue;
        }
        let has_room = levels_have_room(levels.len());
        let Some((dir, _)) = levels.last() else { break };
        let below = enter(dir, &name, dev).and_then(|below| Ok((names(&below)?, below)));
        match below {
            Ok((waiting, below)) if has_room => levels.push((below, waiting)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => size.complete = false,
        }
    }
    Ok(size)
}

const fn levels_have_room(open: usize) -> bool {
    open < HOST_FILES_OPEN_DIRS_MAX
}

#[cfg(test)]
mod tests;

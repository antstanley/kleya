//! Files of a copy on the disk.
//!
//! Programs change these directories at any time, so a path is never given to the system as a
//! whole. It is opened name by name below the root, and no link is followed. Nothing on another
//! file system that is mounted in the copy is touched.

use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{openat, readlinkat, renameat, AtFlags, OFlag},
    libc::dev_t,
    sys::{
        stat::{
            fchmod, fstat, fstatat, futimens, mkdirat, utimensat, FileStat, Mode, UtimensatFlags,
        },
        time::TimeSpec,
    },
    unistd::{symlinkat, unlinkat, UnlinkatFlags},
};
use space_core::{
    local_copy::{DiskKind, DiskState, DiskTime},
    Result, SpaceError,
};
use std::{
    ffi::{CString, OsString},
    fs::File,
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
};

const DIR_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

/// All bits of a mode that are not the type.
const PERMISSIONS: u32 = 0o7777;

/// Directory of the copy with what is the daemon's own.
pub const OWN_DIR: &str = ".kleya";
/// File in it that says which copy this is.
pub const COPY_ID_FILE: &str = ".kleya/copy-id";

/// A file as the system describes it.
#[derive(Debug, Clone, Copy)]
pub struct Seen {
    /// What is compared with the store.
    pub state: DiskState,
    /// File system that it is on, in the type of the system. It is only compared.
    pub device: dev_t,
}

// The types of the fields differ between systems.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn seen(stat: &FileStat) -> Seen {
    let bits = u32::from(stat.st_mode);
    let kind = match bits & u32::from(nix::libc::S_IFMT) {
        kind if kind == u32::from(nix::libc::S_IFREG) => DiskKind::File,
        kind if kind == u32::from(nix::libc::S_IFDIR) => DiskKind::Dir,
        kind if kind == u32::from(nix::libc::S_IFLNK) => DiskKind::Symlink,
        _ => DiskKind::Special,
    };
    let time = |seconds: i64, nanos: i64| DiskTime {
        seconds,
        nanos: u32::try_from(nanos).unwrap_or(0),
    };
    Seen {
        state: DiskState {
            ino: stat.st_ino as u64,
            kind,
            mode: bits & PERMISSIONS,
            size: u64::try_from(stat.st_size).unwrap_or(0),
            mtime: time(i64::from(stat.st_mtime), i64::from(stat.st_mtime_nsec)),
            ctime: time(i64::from(stat.st_ctime), i64::from(stat.st_ctime_nsec)),
        },
        device: stat.st_dev,
    }
}

/// Attributes of an open file.
pub fn state_of(file: impl AsFd) -> io::Result<Seen> {
    Ok(seen(&fstat(file)?))
}

/// Attributes of the file `name` in the directory `dir`, or `None` if there is none.
pub fn state_at(dir: impl AsFd, name: &std::ffi::CStr) -> io::Result<Option<Seen>> {
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(seen(&stat))),
        Err(Errno::ENOENT) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Whether the error says that a name stands for something else than it did, or for nothing.
pub fn is_replaced(err: &io::Error) -> bool {
    let errno = err.raw_os_error().map(Errno::from_raw);
    // `ENXIO` is a pipe or a socket.
    matches!(
        errno,
        Some(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP | Errno::EISDIR | Errno::ENXIO)
    )
}

/// Whether the error says that this user must not do that.
#[must_use]
pub fn is_forbidden(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
}

fn lacks_utf8() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the target is not UTF-8")
}

fn refused(what: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("the local copy cannot be used: {what}"),
    }
}

/// Add `what` was being done, and to which file, to an error of the system.
#[must_use]
pub fn at(what: &str, path: &str, err: &io::Error) -> SpaceError {
    let text = format!("cannot {what} '{path}' in the local copy: {err}");
    io::Error::new(err.kind(), text).into()
}

/// The root of a copy.
#[derive(Debug)]
pub struct Disk {
    root: OwnedFd,
    /// Device of its directories.
    dirs: dev_t,
    /// Device of its files, which differs from that on some overlay file systems.
    files: dev_t,
}

impl Disk {
    /// Open the directory at `path`, without looking at what is in it.
    pub fn open_root(path: &Path) -> io::Result<Self> {
        let root = nix::fcntl::open(path, DIR_FLAGS, Mode::empty())?;
        let dirs = state_of(&root)?.device;
        Ok(Self {
            root,
            dirs,
            files: dirs,
        })
    }

    /// Open the copy at `path`. Fails with `Validation` if its `copy-id` is not `copy_id`.
    pub fn open(path: &Path, copy_id: &str) -> Result<Self> {
        let shown = path.display();
        let opened = Self::open_root(path);
        let mut disk = opened.map_err(|err| refused(&format!("{shown}: {err}")))?;
        let found = disk.open_file(COPY_ID_FILE);
        let file = found.map_err(|err| refused(&format!("{shown}/{COPY_ID_FILE}: {err}")))?;
        disk.files = state_of(&file)?.device;
        // One byte more than it can have.
        let mut id = String::new();
        let limit = copy_id.len() as u64 + 1;
        io::Read::read_to_string(&mut io::Read::take(file, limit), &mut id)?;
        if id != copy_id {
            return Err(refused(&format!(
                "{shown} is not the directory that was copied to"
            )));
        }
        Ok(disk)
    }

    /// Its root.
    #[must_use]
    pub fn root(&self) -> BorrowedFd<'_> {
        self.root.as_fd()
    }

    /// Whether a file is on the file system of the copy, and on no other that is mounted in it.
    #[must_use]
    pub const fn is_own(&self, seen: &Seen) -> bool {
        seen.device == self.dirs || seen.device == self.files && !seen.state.kind.is_dir()
    }

    /// Open the directory `path`, which is relative to the root. The root itself is `""`.
    pub fn dir(&self, path: &str) -> io::Result<OwnedFd> {
        let mut dir = self.root.try_clone()?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            dir = self.dir_at(&dir, &c_name(name)?)?;
        }
        Ok(dir)
    }

    /// Open the directory `name` in `dir`.
    pub fn dir_at(&self, dir: impl AsFd, name: &std::ffi::CStr) -> io::Result<OwnedFd> {
        let opened = openat(dir, name, DIR_FLAGS, Mode::empty())?;
        if state_of(&opened)?.device != self.dirs {
            // A file system that was mounted there.
            return Err(Errno::EXDEV.into());
        }
        Ok(opened)
    }

    /// Open the directory `name` in `dir`, which its owner may not read, and let its owner do
    /// everything there. Returns the mode that it had as well.
    #[cfg(target_os = "linux")]
    pub fn unlock_dir_at(
        &self,
        dir: impl AsFd,
        name: &std::ffi::CStr,
    ) -> io::Result<(OwnedFd, u32)> {
        use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
        let flags = DIR_FLAGS | OFlag::O_PATH;
        let found = openat(dir, name, flags, Mode::empty())?;
        let seen = state_of(&found)?;
        if seen.device != self.dirs {
            return Err(Errno::EXDEV.into());
        }
        // Leads to the open directory itself, whatever has its name by now.
        let itself = format!("/proc/self/fd/{}", found.as_raw_fd());
        std::fs::set_permissions(itself, std::fs::Permissions::from_mode(0o700))?;
        let opened = openat(&found, ".", DIR_FLAGS, Mode::empty())?;
        Ok((opened, seen.state.mode))
    }

    /// Copies are made on Linux only.
    #[cfg(not(target_os = "linux"))]
    pub fn unlock_dir_at(&self, _: impl AsFd, _: &std::ffi::CStr) -> io::Result<(OwnedFd, u32)> {
        Err(Errno::EACCES.into())
    }

    /// The directory of `path`, and its last name.
    fn place<'p>(&self, path: &'p str) -> io::Result<(OwnedFd, CString, &'p str)> {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok((self.dir(dir)?, c_name(name)?, name))
    }

    /// Attributes of the file at `path`, or `None` if it, or a directory above it, is not there.
    pub fn state(&self, path: &str) -> io::Result<Option<Seen>> {
        match self.place(path) {
            Ok((dir, name, _)) => state_at(&dir, &name),
            Err(err) if is_replaced(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Open the regular file at `path` for reading. Anything else fails as
    /// [replaced](is_replaced).
    pub fn open_file(&self, path: &str) -> io::Result<File> {
        let (dir, name, _) = self.place(path)?;
        self.open_file_at(&dir, &name)
    }

    /// The same for the file `name` in `dir`.
    pub fn open_file_at(&self, dir: impl AsFd, name: &std::ffi::CStr) -> io::Result<File> {
        // Without `O_NONBLOCK`, a pipe that has taken the name would hold up the daemon.
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        let file = openat(dir, name, flags, Mode::empty())?;
        let seen = state_of(&file)?;
        if seen.state.kind != DiskKind::File {
            return Err(Errno::ENXIO.into());
        }
        if !self.is_own(&seen) {
            return Err(Errno::EXDEV.into());
        }
        Ok(File::from(file))
    }

    /// Target of the link at `path`. `InvalidData` if it is not UTF-8.
    pub fn read_link(&self, path: &str) -> io::Result<String> {
        let (dir, name, _) = self.place(path)?;
        match readlinkat(&dir, name.as_c_str()) {
            Ok(target) => target.into_string().map_err(|_: OsString| lacks_utf8()),
            // It is no link any more.
            Err(Errno::EINVAL) => Err(Errno::ENOENT.into()),
            Err(err) => Err(err.into()),
        }
    }

    /// Create the regular file `path`, which must not be there, for its owner only.
    pub fn create_file(&self, path: &str) -> io::Result<File> {
        let (dir, name, _) = self.place(path)?;
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mode = Mode::S_IRUSR | Mode::S_IWUSR;
        Ok(File::from(openat(&dir, name.as_c_str(), flags, mode)?))
    }

    /// Create the directory `path` for its owner only.
    pub fn create_dir(&self, path: &str) -> io::Result<()> {
        let (dir, name, _) = self.place(path)?;
        Ok(mkdirat(&dir, name.as_c_str(), Mode::S_IRWXU)?)
    }

    /// The same, and nothing if there is a directory already.
    pub fn ensure_dir(&self, path: &str) -> io::Result<()> {
        match self.create_dir(path) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => self.dir(path).map(drop),
            made => made,
        }
    }

    /// Create a symbolic link to `target` at `path`.
    pub fn create_link(&self, path: &str, target: &str) -> io::Result<()> {
        let (dir, name, _) = self.place(path)?;
        Ok(symlinkat(target, &dir, name.as_c_str())?)
    }

    /// Set the modification time of the link at `path`, and not that of its target.
    pub fn set_link_time(&self, path: &str, mtime_ns: u64) -> io::Result<()> {
        let (dir, name, _) = self.place(path)?;
        let (keep, time) = (TimeSpec::UTIME_OMIT, time_spec(mtime_ns));
        let flag = UtimensatFlags::NoFollowSymlink;
        Ok(utimensat(&dir, name.as_c_str(), &keep, &time, flag)?)
    }

    /// Set the mode of the directory `path`, whatever the `umask` is.
    pub fn set_dir_mode(&self, path: &str, mode: u32) -> io::Result<()> {
        set_mode(&self.dir(path)?, mode)
    }

    /// Rename `from` to `to`, both relative to the root.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let ((from_dir, from, _), (to_dir, to, _)) = (self.place(from)?, self.place(to)?);
        Ok(renameat(
            &from_dir,
            from.as_c_str(),
            &to_dir,
            to.as_c_str(),
        )?)
    }

    /// Take hold of the file `name` in `dir`, whatever it is, without opening it. While the result
    /// is there, no other file gets its inode number. `None` if there is none.
    #[cfg(target_os = "linux")]
    pub fn pin_at(&self, dir: impl AsFd, name: &std::ffi::CStr) -> io::Result<Option<OwnedFd>> {
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        match openat(dir, name, flags, Mode::empty()) {
            Ok(file) => Ok(Some(file)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Copies are made on Linux only.
    #[cfg(not(target_os = "linux"))]
    pub fn pin_at(&self, _: impl AsFd, _: &std::ffi::CStr) -> io::Result<Option<OwnedFd>> {
        Err(Errno::ENOSYS.into())
    }

    /// Names in the directory `path`, or none if there is no such directory.
    pub fn names(&self, path: &str) -> io::Result<Vec<String>> {
        let dir = match self.dir(path) {
            Err(err) if is_replaced(&err) => return Ok(Vec::new()),
            dir => dir?,
        };
        let mut names = Vec::new();
        for entry in entries(dir)?.iter() {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !matches!(name.as_str(), "." | "..") {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// Delete the file `path`, or a link itself.
    pub fn delete_file(&self, path: &str) -> io::Result<()> {
        let (dir, name, _) = self.place(path)?;
        Ok(unlinkat(&dir, name.as_c_str(), UnlinkatFlags::NoRemoveDir)?)
    }

    /// Delete the empty directory `path`.
    pub fn delete_dir(&self, path: &str) -> io::Result<()> {
        let (dir, name, _) = self.place(path)?;
        Ok(unlinkat(&dir, name.as_c_str(), UnlinkatFlags::RemoveDir)?)
    }

    /// Have the kernel write everything on the file system of the copy to the disk.
    pub fn sync(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        return Ok(nix::unistd::syncfs(&self.root)?);
        // Copies are made on Linux only.
        #[cfg(not(target_os = "linux"))]
        return Err(Errno::ENOSYS.into());
    }
}

/// A name that the system takes. `/` would lead to another directory.
pub fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(Errno::EINVAL.into());
    }
    CString::new(name).map_err(|_| Errno::EINVAL.into())
}

/// Rename `from` to `to`, each a directory and a name in it. Fails with `AlreadyExists` if there is
/// a file at `to`, which stays.
#[cfg(target_os = "linux")]
pub fn rename_new(
    (from_dir, from): (impl AsFd, &std::ffi::CStr),
    (to_dir, to): (impl AsFd, &std::ffi::CStr),
) -> io::Result<()> {
    use nix::fcntl::{renameat2, RenameFlags};
    let flags = RenameFlags::RENAME_NOREPLACE;
    Ok(renameat2(from_dir, from, to_dir, to, flags)?)
}

/// Copies are made on Linux only.
#[cfg(not(target_os = "linux"))]
pub fn rename_new(
    _: (impl AsFd, &std::ffi::CStr),
    _: (impl AsFd, &std::ffi::CStr),
) -> io::Result<()> {
    Err(Errno::ENOSYS.into())
}

/// Set the mode of an open file, whatever the `umask` is.
pub fn set_mode(file: impl AsFd, mode: u32) -> io::Result<()> {
    // The type of the bits differs between systems.
    #[allow(clippy::useless_conversion, clippy::cast_possible_truncation)]
    let bits = Mode::from_bits_truncate((mode & PERMISSIONS) as nix::libc::mode_t);
    Ok(fchmod(file, bits)?)
}

/// Set the modification time of an open file.
pub fn set_time(file: impl AsFd, mtime_ns: u64) -> io::Result<()> {
    Ok(futimens(file, &TimeSpec::UTIME_OMIT, &time_spec(mtime_ns))?)
}

fn time_spec(ns: u64) -> TimeSpec {
    TimeSpec::from_duration(std::time::Duration::from_nanos(ns))
}

/// The open directory as a stream of its names.
pub fn entries(dir: OwnedFd) -> io::Result<Dir> {
    Ok(Dir::from_fd(dir)?)
}

//! The path to the host files of a Space, opened one directory after the other.
//!
//! The directory that the user has chosen for caches may lie anywhere and have links on its path.
//! From `kleya/` on every directory belongs to this user, is no link, and is closed to others.

use super::{
    config,
    tree::{is_dir, look, open_dir, open_path},
};
use crate::{
    limits::{HOST_FILES_OPEN_ATTEMPTS_MAX, HOST_FILES_OPEN_PAUSE},
    local_copy::record::copy_around,
    local_store::volume::mount_of,
};
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg},
    sys::stat::{fchmod, mkdirat, Mode},
    unistd::{unlinkat, Uid, UnlinkatFlags},
};
use space_nfs::{crash_point, full_disk_point, limits::EXPORT_TOKEN_BYTES};
use std::{
    ffi::{CStr, CString},
    fs::{self, DirBuilder, File},
    io,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{DirBuilderExt as _, MetadataExt as _},
    },
    path::{Path, PathBuf},
};

/// Mode of every directory from `kleya/` on.
const PRIVATE: u32 = 0o700;
const MODE_BITS: u32 = 0o7777;
const WRITABLE_BY_ALL: u32 = 0o002;
const STICKY: u32 = 0o1000;

/// The directories between the one for caches and those of the Spaces.
const ABOVE: [&CStr; 2] = [c"kleya", c"workspaces"];

/// The directory of one Space, which no other daemon uses meanwhile.
pub(super) struct SpaceDir {
    above: File,
    name: CString,
    dir: Flock<File>,
    path: PathBuf,
}

/// An error that names the path that it is about.
fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::other(format!("'{}' {why}", path.display()))
}

/// Add the path to an error of the system.
pub(super) fn at(path: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
    move |err| io::Error::new(err.kind(), format!("'{}': {err}", path.display()))
}

/// The directory for caches, without links in its path. `None` if it is missing and is not to be
/// created.
fn open_cache_home(home: &Path, create: bool) -> io::Result<Option<(File, PathBuf)>> {
    assert!(home.is_absolute());
    if create {
        full_disk_point()?;
        let made = DirBuilder::new().recursive(true).mode(PRIVATE).create(home);
        made.map_err(at(home))?;
        crash_point();
    }
    let path = match fs::canonicalize(home) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        found => found.map_err(at(home))?,
    };
    let dir = open_path(&path).map_err(at(&path))?;
    let meta = dir.metadata()?;
    if meta.uid() != Uid::effective().as_raw() && meta.uid() != 0 {
        return Err(refused(&path, "belongs to another user"));
    }
    if meta.mode() & (WRITABLE_BY_ALL | STICKY) == WRITABLE_BY_ALL {
        return Err(refused(&path, "can be changed by every user"));
    }
    Ok(Some((dir, path)))
}

/// Whether `source` is what Kleya mounts: `<server>:/<space>/<token>`.
fn is_space(file_system: &str, source: &str) -> bool {
    let export = source.rsplit_once(":/").map(|(_, export)| export);
    let token = export.and_then(|export| export.split_once('/'));
    let is_token = |token: &str| {
        token.len() == 2 * EXPORT_TOKEN_BYTES && token.bytes().all(|b| b.is_ascii_hexdigit())
    };
    file_system.starts_with("nfs") && token.is_some_and(|(_, token)| is_token(token))
}

/// Refuse a volume that cannot keep the files from others, or whose files a Space stores. On one
/// that hosts share, the daemon of one would delete what programs of another are using, because
/// they do not see each other's locks.
fn check_volume(dir: &File, path: &Path) -> io::Result<()> {
    let mount = mount_of(dir).map_err(|err| refused(path, &err.to_string()))?;
    if is_space(&mount.file_system, &mount.source) {
        return Err(refused(path, "is inside a mounted Space"));
    }
    if copy_around(path).is_some() {
        return Err(refused(path, "is inside the local copy of a Space"));
    }
    if mount.is_remote {
        return Err(refused(path, "is on a volume that other hosts can use too"));
    }
    if mount.ignores_owners {
        return Err(refused(path, "is on a volume that ignores who owns a file"));
    }
    Ok(())
}

/// Open the directory `name` in `dir`, which must belong to this user and be no link, and close it
/// to others. `None` if it is missing and is not to be created. Also says whether it is new.
pub(super) fn own_dir(
    dir: &File,
    name: &CStr,
    path: &Path,
    create: bool,
) -> io::Result<Option<(File, bool)>> {
    let mut is_new = false;
    if create {
        full_disk_point()?;
        match mkdirat(dir, name, Mode::S_IRWXU) {
            Ok(()) => is_new = true,
            Err(Errno::EEXIST) => {}
            Err(errno) => return Err(at(path)(errno.into())),
        }
        crash_point();
    }
    match look(dir, name).map_err(at(path))? {
        None => return Ok(None),
        Some(stat) if !is_dir(&stat) => {
            return Err(refused(path, "is a link or a file, and not a directory"));
        }
        Some(_) => {}
    }
    let own = open_dir(dir, name).map_err(at(path))?;
    let meta = own.metadata()?;
    if meta.uid() != Uid::effective().as_raw() {
        return Err(refused(path, "belongs to another user"));
    }
    if create && meta.mode() & MODE_BITS != PRIVATE {
        fchmod(&own, Mode::S_IRWXU).map_err(io::Error::from)?;
        if own.metadata()?.mode() & MODE_BITS != PRIVATE {
            return Err(refused(path, "cannot be closed to other users"));
        }
    }
    Ok(Some((own, is_new)))
}

/// Whether nothing is at `path`.
fn is_missing(path: &Path) -> bool {
    let found = fs::symlink_metadata(path).map_err(|err| err.kind());
    matches!(
        found,
        Err(io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
    )
}

fn c_name(name: &str) -> io::Result<CString> {
    Ok(CString::new(name)?)
}

impl SpaceDir {
    /// Open the directory `space` for host files below `home`, the directory for caches.
    ///
    /// `None` if there is none and it is not to be created. Fails with `WouldBlock` if another
    /// daemon uses it.
    pub(super) fn open(home: &Path, space: &str, create: bool) -> io::Result<Option<Self>> {
        assert!(!space.contains('/'));
        // Nothing is left there, whatever else is wrong with the place.
        if !create && is_missing(&home.join(super::BELOW_CACHES).join(space)) {
            return Ok(None);
        }
        let Some((mut above, mut path)) = open_cache_home(home, create)? else {
            return Ok(None);
        };
        check_volume(&above, &path)?;
        for name in ABOVE {
            path.push(std::ffi::OsStr::from_bytes(name.to_bytes()));
            let Some((below, _)) = own_dir(&above, name, &path, create)? else {
                return Ok(None);
            };
            above = below;
        }
        path.push(space);
        let name = c_name(space)?;
        for attempt in 0..HOST_FILES_OPEN_ATTEMPTS_MAX {
            if attempt > 0 {
                // A daemon that ends has it for a moment only.
                std::thread::sleep(HOST_FILES_OPEN_PAUSE);
            }
            let Some((dir, _)) = own_dir(&above, &name, &path, create)? else {
                return Ok(None);
            };
            check_volume(&dir, &path)?;
            let locked = Flock::lock(dir, FlockArg::LockExclusiveNonblock);
            let dir = match locked {
                Ok(dir) => dir,
                Err((_, Errno::EWOULDBLOCK)) => continue,
                Err((_, errno)) => return Err(at(&path)(errno.into())),
            };
            let opened = Self {
                above: above.try_clone()?,
                name: name.clone(),
                dir,
                path: path.clone(),
            };
            // Who had it before may have removed it since it was opened.
            if opened.is_current() {
                return Ok(Some(opened));
            }
        }
        Err(in_use(&path))
    }

    /// Whether it still is at its path.
    pub(super) fn is_current(&self) -> bool {
        let there = fs::symlink_metadata(&self.path);
        let own = self.dir.metadata();
        match (there, own) {
            (Ok(there), Ok(own)) => (there.dev(), there.ino()) == (own.dev(), own.ino()),
            _ => false,
        }
    }

    pub(super) fn dir(&self) -> &File {
        &self.dir
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Create the directory `name` in it, unless there is one, with the settings for tools. Says
    /// whether it can be used for the first time. A full disk can have come before the settings.
    pub(super) fn make(&self, name: &str) -> io::Result<(PathBuf, bool)> {
        let path = self.path.join(name);
        let made = own_dir(&self.dir, &c_name(name)?, &path, true)?;
        let Some((dir, is_new)) = made else {
            return Err(refused(&path, "is gone again"));
        };
        check_volume(&dir, &path)?;
        let is_first = config::write(&dir, &path)?;
        Ok((path, is_new || is_first))
    }

    /// Remove it if it is empty, and let others use it.
    pub(super) fn leave(self) {
        if self.is_current() {
            // It stays if anything is in it.
            let _ = unlinkat(&self.above, self.name.as_c_str(), UnlinkatFlags::RemoveDir);
        }
    }
}

fn in_use(path: &Path) -> io::Error {
    let why = format!(
        "'{}' is in use by another kleya-spaced of this Space",
        path.display()
    );
    io::Error::new(io::ErrorKind::WouldBlock, why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_source_of_a_mounted_space_counts_as_one() {
        let token = "0f".repeat(EXPORT_TOKEN_BYTES);
        assert!(is_space("nfs", &format!("127.0.0.1:/alpha/{token}")));
        assert!(is_space("nfs", &format!("localhost:/alpha/{token}")));
        for (file_system, source) in [
            ("ext4", format!("127.0.0.1:/alpha/{token}")),
            ("nfs4", "server:/home/me".into()),
            ("nfs", format!("server:/{token}")),
            ("nfs", format!("server:/alpha/{}", &token[1..])),
            ("nfs", format!("server:/alpha/{token}0")),
            ("nfs", format!("server:/alpha/x{}", &token[1..])),
            ("xfs", "/dev/nvme0n1p1".into()),
        ] {
            assert!(!is_space(file_system, &source), "{file_system} {source}");
        }
    }
}

//! Private files below `~/.config/kleya/creds`. None that somebody else could have written or can
//! read is used, and every refusal names its path.

use kleya_core::{Error, Result};
use nix::libc::{O_NOCTTY, O_NOFOLLOW, O_NONBLOCK};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read as _},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

/// Mode bits of everybody but the owner.
const OTHERS: u32 = 0o077;

pub(super) fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// `error` with the path that it is about.
pub(super) fn at(path: &Path, what: &str, error: &io::Error) -> Error {
    let message = format!("cannot {what} '{}': {error}", path.display());
    Error::Io(io::Error::new(error.kind(), message))
}

fn is_private(meta: &Metadata) -> bool {
    meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & OTHERS == 0
}

fn not_used(path: &Path, kind: &str) -> Error {
    invalid(format!(
        "'{}' is not used, because it is not a {kind} that belongs to you and that nobody else \
         can read",
        path.display()
    ))
}

/// `~/.config/kleya/creds`, whether it exists or not.
pub(super) fn default_root() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home
        .filter(|home| home.is_absolute())
        .ok_or_else(|| invalid("HOME must be set to an absolute path"))?;
    Ok(home.join(".config/kleya/creds"))
}

/// Whether the directory exists. One that others could have changed is an error.
pub(super) fn has_dir(dir: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(at(dir, "read", &error)),
    };
    if meta.is_dir() && is_private(&meta) {
        Ok(true)
    } else {
        Err(not_used(dir, "directory with mode 0700"))
    }
}

/// Make sure that the directory is there and private.
pub(super) fn make_dir(dir: &Path) -> Result<()> {
    if !has_dir(dir)? {
        let made = DirBuilder::new().mode(0o700).recursive(true).create(dir);
        made.map_err(|error| at(dir, "create", &error))?;
        // An entry that a power failure takes away would hide what is in the directory.
        if let Some(parent) = dir.parent() {
            sync_dir(parent)?;
        }
    }
    if !has_dir(dir)? {
        return Err(invalid(format!(
            "'{}' has just been removed",
            dir.display()
        )));
    }
    Ok(())
}

pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    let synced = File::open(dir).and_then(|dir| dir.sync_all());
    synced.map_err(|error| at(dir, "store", &error))
}

/// Open a file that only its owner can read. `None` if there is none.
pub(super) fn open_private(path: &Path, options: &mut OpenOptions) -> Result<Option<File>> {
    // Without O_NONBLOCK, a named pipe in place of the file would stop the command.
    let opened = options
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if fs::symlink_metadata(path).is_ok_and(|it| it.is_file()) => {
            return Err(at(path, "open", &error))
        }
        Err(_) => return Err(not_used(path, "file with mode 0600")),
    };
    let meta = file.metadata().map_err(|error| at(path, "read", &error))?;
    if meta.is_file() && is_private(&meta) {
        Ok(Some(file))
    } else {
        Err(not_used(path, "file with mode 0600"))
    }
}

/// The content of a private file of at most `bytes_max`. `None` if there is none.
pub(super) fn read_private(path: &Path, bytes_max: usize) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(file) = open_private(path, OpenOptions::new().read(true))? else {
        return Ok(None);
    };
    // With all its room at the start, because growing leaves copies behind.
    let mut content = Zeroizing::new(Vec::with_capacity(bytes_max + 1));
    file.take(bytes_max as u64 + 1)
        .read_to_end(&mut content)
        .map_err(|error| at(path, "read", &error))?;
    if content.len() > bytes_max {
        return Err(invalid(format!(
            "'{}' is not used, because it has more than {bytes_max} bytes",
            path.display()
        )));
    }
    Ok(Some(content))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    pub(crate) fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn is_refused<T>(outcome: Result<T>, path: &Path) -> bool {
        let Err(Error::ConfigInvalid { reason }) = outcome else {
            return false;
        };
        reason.contains(path.to_str().unwrap())
    }

    #[test]
    fn only_a_private_directory_is_used() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/creds");
        assert!(!has_dir(&dir).unwrap());
        make_dir(&dir).unwrap();
        make_dir(&dir).unwrap();
        assert!(has_dir(&dir).unwrap());
        for mode in [0o750, 0o705, 0o701] {
            set_mode(&dir, mode);
            assert!(is_refused(has_dir(&dir), &dir), "{mode:o}");
        }
        set_mode(&dir, 0o700);
        let link = tmp.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(is_refused(make_dir(&link), &link));
        let file = tmp.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(is_refused(has_dir(&file), &file));
        let below = has_dir(&file.join("creds"));
        assert!(matches!(below, Err(Error::Io(_))), "not taken for absent");
    }

    #[test]
    fn only_a_private_file_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        assert!(read_private(&path, 4).unwrap().is_none());
        fs::write(&path, "1234").unwrap();
        for mode in [0o644, 0o640, 0o604] {
            set_mode(&path, mode);
            assert!(is_refused(read_private(&path, 4), &path), "{mode:o}");
        }
        set_mode(&path, 0o600);
        for (bytes_max, is_read) in [(3, false), (4, true), (5, true)] {
            assert_eq!(read_private(&path, bytes_max).is_ok(), is_read);
        }
        let link = tmp.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(is_refused(read_private(&link, 4), &link));
        assert!(is_refused(read_private(tmp.path(), 4), tmp.path()));
        let pipe = tmp.path().join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(is_refused(read_private(&pipe, 4), &pipe));
        // One that is right in every way but cannot be opened is a fault of the disk or its mode.
        if !rustix::process::geteuid().is_root() {
            set_mode(&path, 0o200);
            assert!(matches!(read_private(&path, 4), Err(Error::Io(_))));
        }
    }
}

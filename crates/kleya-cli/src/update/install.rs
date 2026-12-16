//! Putting a new executable in the place of the running one.
//!
//! The new file is written next to the old one, flushed to disk and renamed
//! over it, so the path names a whole executable at every moment: the old
//! one, then the new one. The process that is running keeps the old file
//! open and is not disturbed.
use super::release::failed;
use kleya_core::Result;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// Where package managers keep what they install. An executable there is
/// replaced by its package manager and not by Kleya, which would leave the
/// manager's own record of it wrong.
const MANAGED: [(&str, &str); 8] = [
    ("/Cellar/", "Homebrew"),
    ("/homebrew/", "Homebrew"),
    ("/linuxbrew/", "Homebrew"),
    ("/nix/store/", "Nix"),
    ("/snap/", "snap"),
    ("/usr/bin/", "the system package manager"),
    ("/bin/", "the system package manager"),
    ("/usr/sbin/", "the system package manager"),
];

/// The package manager that owns this path, by where it is.
#[must_use]
pub fn manager(exe: &Path) -> Option<&'static str> {
    let path = exe.to_str()?;
    MANAGED.iter().find_map(|(part, name)| {
        let system = part.starts_with("/usr/") || *part == "/bin/";
        let owned = if system {
            path.starts_with(part)
        } else {
            path.contains(part)
        };
        owned.then_some(*name)
    })
}

fn parent(exe: &Path) -> Result<&Path> {
    exe.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| failed(format!("{} has no directory", exe.display())))
}

/// What every staged file's name begins with.
pub const STAGED: &str = ".kleya-update-";

/// A file in the directory of `exe`, to be renamed over it.
pub fn stage(exe: &Path) -> Result<NamedTempFile> {
    let dir = parent(exe)?;
    tempfile::Builder::new()
        .prefix(STAGED)
        .tempfile_in(dir)
        .map_err(|e| unwritable(exe, &e))
}

fn unwritable(exe: &Path, e: &io::Error) -> kleya_core::Error {
    let dir = exe.parent().unwrap_or(exe).display();
    if e.kind() == io::ErrorKind::PermissionDenied {
        failed(format!(
            "cannot write to {dir}, where {} is installed: run the update as a user who can, \
             or reinstall kleya somewhere you can write",
            exe.display()
        ))
    } else {
        failed(format!("cannot write to {dir}: {e}"))
    }
}

/// The executable this process runs from, behind any symbolic link, checked
/// to be one Kleya may replace. Nothing is changed.
pub fn target() -> Result<PathBuf> {
    check(&std::env::current_exe()?.canonicalize()?)
}

pub fn check(exe: &Path) -> Result<PathBuf> {
    if !exe.symlink_metadata()?.is_file() {
        return Err(failed(format!("{} is not a regular file", exe.display())));
    }
    if let Some(name) = manager(exe) {
        return Err(failed(format!(
            "{} was installed by {name}: update it with {name}",
            exe.display()
        )));
    }
    // Found out now, before anything is downloaded or asked.
    drop(stage(exe)?);
    Ok(exe.to_owned())
}

/// Give a staged file the mode of the executable it replaces, flush it and
/// rename it into place. The directory is flushed so the rename is kept.
pub fn promote(staged: tempfile::TempPath, exe: &Path) -> Result<()> {
    let mode = fs::metadata(exe)?.permissions().mode() & 0o7777;
    fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
    File::open(&staged)?.sync_all()?;
    staged.persist(exe).map_err(|e| e.error)?;
    File::open(parent(exe)?)?.sync_all()?;
    Ok(())
}

/// Let a staged file be run before it is promoted: the mode of the
/// executable it replaces, and its owner may execute it.
pub fn runnable(staged: &Path, exe: &Path) -> Result<()> {
    let mode = fs::metadata(exe)?.permissions().mode() & 0o7777;
    fs::set_permissions(staged, fs::Permissions::from_mode(mode | 0o100))?;
    Ok(())
}

/// A copy of `new` beside `exe`, closed and runnable, to be tried there and
/// then promoted. It is tried where it will be installed because that is a
/// place executables run from, which the directory a download is unpacked
/// in need not be: a temporary directory is often mounted `noexec`.
pub fn copy(exe: &Path, new: &Path) -> Result<tempfile::TempPath> {
    let mut staged = stage(exe)?;
    io::copy(&mut File::open(new)?, staged.as_file_mut())?;
    let staged = staged.into_temp_path();
    runnable(&staged, exe)?;
    Ok(staged)
}

/// Replace `exe` with a copy of `new`, atomically, keeping its mode.
pub fn replace(exe: &Path, new: &Path) -> Result<()> {
    promote(copy(exe, new)?, exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_under_a_package_manager_is_left_to_it() {
        for (path, name) in [
            ("/opt/homebrew/Cellar/kleya/0.1.0/bin/kleya", "Homebrew"),
            ("/usr/local/Cellar/kleya/0.1.0/bin/kleya", "Homebrew"),
            ("/home/linuxbrew/.linuxbrew/bin/kleya", "Homebrew"),
            ("/nix/store/abc-kleya/bin/kleya", "Nix"),
            ("/snap/kleya/1/bin/kleya", "snap"),
            ("/usr/bin/kleya", "the system package manager"),
            ("/bin/kleya", "the system package manager"),
        ] {
            assert_eq!(manager(Path::new(path)), Some(name), "{path}");
        }
        for path in [
            "/home/dev/.cargo/bin/kleya",
            "/usr/local/bin/kleya",
            "/opt/kleya/bin/kleya",
            "/Users/dev/bin/kleya",
        ] {
            assert_eq!(manager(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn the_new_executable_takes_the_place_and_the_mode_of_the_old() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("kleya");
        fs::write(&exe, b"old")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o750))?;
        let new = dir.path().join("download");
        fs::write(&new, b"new and longer")?;
        fs::set_permissions(&new, fs::Permissions::from_mode(0o600))?;
        // A process that runs the old file keeps reading the old file.
        let running = File::open(&exe)?;
        assert_eq!(check(&exe)?, exe);
        replace(&exe, &new)?;
        assert_eq!(fs::read(&exe)?, b"new and longer");
        assert_eq!(fs::metadata(&exe)?.permissions().mode() & 0o7777, 0o750);
        let mut old = String::new();
        io::Read::read_to_string(&mut &running, &mut old)?;
        assert_eq!(old, "old");
        // Nothing staged is left beside it.
        let names: Vec<_> = fs::read_dir(dir.path())?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        Ok(())
    }

    #[test]
    fn a_directory_that_cannot_be_written_is_reported_and_nothing_changes() -> Result<()> {
        if rustix::process::geteuid().is_root() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("kleya");
        fs::write(&exe, b"old")?;
        let new = dir.path().join("new");
        fs::write(&new, b"new")?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))?;
        let refused = check(&exe).map(|_| ()).and(replace(&exe, &new));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let text = refused.err().map_or_default(|e| e.to_string());
        assert!(text.contains("cannot write to"), "{text}");
        assert_eq!(fs::read(&exe)?, b"old");
        Ok(())
    }

    #[test]
    fn only_a_regular_file_is_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(check(dir.path()).is_err());
        assert!(check(&dir.path().join("missing")).is_err());
        let exe = dir.path().join("kleya");
        fs::write(&exe, b"old")?;
        assert!(replace(&exe, &dir.path().join("missing")).is_err());
        assert_eq!(fs::read(&exe)?, b"old");
        Ok(())
    }
}

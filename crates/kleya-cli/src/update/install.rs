//! Putting a new executable in the place of the running one.
//!
//! The new file is written next to the old one, flushed to disk and renamed
//! over it, so the path names a whole executable at every moment: the old
//! one, then the new one. The process that is running keeps the old file
//! open and is not disturbed. Several binaries are staged first and renamed
//! together, the running `kleya` last.
use super::release::{failed, KLEYA};
use kleya_core::Result;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempPath};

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
/// The mode of a binary that is installed where there was none.
const NEW_MODE: u32 = 0o755;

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
    check_place(exe)?;
    Ok(exe.to_owned())
}

/// Check that Kleya may put a binary at `exe`, whether or not one is there.
/// Found out now, before anything is downloaded or asked.
pub fn check_place(exe: &Path) -> Result<()> {
    if let Some(name) = manager(exe) {
        return Err(failed(format!(
            "{} was installed by {name}: update it with {name}",
            exe.display()
        )));
    }
    drop(stage(exe)?);
    Ok(())
}

/// The mode a binary put at `exe` gets: that of the one it replaces.
fn mode(exe: &Path) -> io::Result<u32> {
    match fs::metadata(exe) {
        Ok(old) => Ok(old.permissions().mode() & 0o7777),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(NEW_MODE),
        Err(e) => Err(e),
    }
}

/// A copy of `new` beside `exe`, flushed, closed and runnable by its owner,
/// to be tried there and then renamed over `exe`. It is tried where it will
/// be installed because that is a place executables run from, which the
/// directory a download is unpacked in need not be: a temporary directory is
/// often mounted `noexec`.
pub fn copy(exe: &Path, new: &Path) -> Result<TempPath> {
    let mut staged = stage(exe)?;
    io::copy(&mut File::open(new)?, staged.as_file_mut())?;
    let runnable = fs::Permissions::from_mode(mode(exe)? | 0o100);
    staged.as_file().set_permissions(runnable)?;
    staged.as_file().sync_all()?;
    Ok(staged.into_temp_path())
}

/// One verified new binary, beside the place it will be renamed to. Dropped
/// before that, it removes its file.
#[derive(Debug)]
pub struct Staged {
    pub binary: &'static str,
    pub exe: PathBuf,
    pub file: TempPath,
}

impl Staged {
    /// Give the file the mode of the binary it replaces and rename it.
    fn rename(self) -> io::Result<()> {
        let mode = fs::Permissions::from_mode(mode(&self.exe)?);
        fs::set_permissions(&self.file, mode)?;
        self.file.persist(&self.exe).map_err(|e| e.error)
    }
}

/// Rename every staged binary into place, in order. The first failure stops
/// it, and the error names what was replaced and what was not. The staged
/// files that were not renamed are removed. The directories are flushed so
/// that the renames are kept.
pub fn commit(staged: Vec<Staged>) -> Result<()> {
    let names: Vec<&str> = staged.iter().map(|s| s.binary).collect();
    // `kleya` never runs ahead of the others.
    assert!(!names.iter().rev().skip(1).any(|name| *name == KLEYA));
    let mut dirs = BTreeSet::new();
    let mut done = 0;
    let mut failure = None;
    for file in staged {
        let exe = file.exe.clone();
        dirs.insert(parent(&exe)?.to_owned());
        if let Err(e) = file.rename() {
            failure = Some(format!("cannot replace {}: {e}", exe.display()));
            break;
        }
        done += 1;
    }
    for dir in dirs {
        let flushed = File::open(&dir).and_then(|dir| dir.sync_all());
        if let (Err(e), None) = (flushed, &failure) {
            failure = Some(format!("cannot flush {} to disk: {e}", dir.display()));
        }
    }
    let Some(reason) = failure else {
        assert_eq!(done, names.len());
        return Ok(());
    };
    // Only the flush failed, so another run would find nothing to do.
    if done == names.len() {
        return Err(failed(format!(
            "{reason}. Replaced: {}. All new binaries are in place, but a crash of this \
             machine could still undo that",
            names.join(", ")
        )));
    }
    let list = |names: &[&str]| match names {
        [] => "none".to_owned(),
        names => names.join(", "),
    };
    Err(failed(format!(
        "{reason}. Replaced: {}. Not replaced: {}. Run the command again to complete it",
        list(&names[..done]),
        list(&names[done..])
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged(binary: &'static str, exe: &Path, new: &Path) -> Result<Staged> {
        Ok(Staged {
            binary,
            exe: exe.to_owned(),
            file: copy(exe, new)?,
        })
    }

    fn replace(exe: &Path, new: &Path) -> Result<()> {
        commit(vec![staged(KLEYA, exe, new)?])
    }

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

    #[test]
    fn a_failed_flush_is_reported_and_does_not_ask_for_another_run() -> Result<()> {
        if rustix::process::geteuid().is_root() {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let dir = home.path().join("bin");
        fs::create_dir(&dir)?;
        let new = home.path().join("new");
        fs::write(&new, b"new")?;
        let exe = dir.join(KLEYA);
        fs::write(&exe, b"old")?;
        let all = vec![staged(KLEYA, &exe, &new)?];
        // Files can be renamed in it, but it cannot be opened to be flushed.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300))?;
        let result = commit(all);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let text = result.err().map_or_default(|e| e.to_string());
        assert!(text.contains("cannot flush"), "{text}");
        assert!(text.contains("Replaced: kleya. All new"), "{text}");
        assert!(!text.contains("again"), "{text}");
        assert_eq!(fs::read(&exe)?, b"new");
        Ok(())
    }

    #[test]
    fn a_rename_that_fails_names_what_was_replaced_and_what_was_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let new = dir.path().join("new");
        fs::write(&new, b"new")?;
        let path = |name: &str| dir.path().join(name);
        for name in ["kleyad", "kleya-noded", "kleya"] {
            fs::write(path(name), b"old")?;
        }
        let all = || -> Result<Vec<Staged>> {
            ["kleyad", "kleya-noded", "kleya"]
                .into_iter()
                .map(|name| staged(name, &path(name), &new))
                .collect()
        };
        // A file cannot be renamed over a directory.
        let first = all()?;
        fs::remove_file(path("kleya-noded"))?;
        fs::create_dir(path("kleya-noded"))?;
        let text = commit(first).err().map_or_default(|e| e.to_string());
        assert!(text.contains("Replaced: kleyad. "), "{text}");
        assert!(
            text.contains("Not replaced: kleya-noded, kleya. "),
            "{text}"
        );
        assert_eq!(fs::read(path("kleyad"))?, b"new");
        assert_eq!(fs::read(path("kleya"))?, b"old");
        assert_eq!(fs::read_dir(dir.path())?.count(), 4);
        // Once the obstacle is gone, a second run completes.
        fs::remove_dir(path("kleya-noded"))?;
        commit(all()?)?;
        for name in ["kleyad", "kleya-noded", "kleya"] {
            assert_eq!(fs::read(path(name))?, b"new", "{name}");
        }
        let mode = fs::metadata(path("kleya-noded"))?.permissions().mode();
        assert_eq!(mode & 0o7777, NEW_MODE);
        assert_eq!(fs::read_dir(dir.path())?.count(), 4);
        Ok(())
    }
}

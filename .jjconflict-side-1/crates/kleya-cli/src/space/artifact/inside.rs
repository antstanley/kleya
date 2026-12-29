//! Files below one directory, reached so that no symbolic link leads out of it.
//!
//! Another host can publish a link, and a program can put one in place at any time. Links are
//! therefore resolved first, and the result is then walked from directory to directory without
//! following any.

use super::{failed, refused};
use kleya_core::Result;
use rustix::{
    fd::OwnedFd,
    fs::{mkdirat, open, openat, renameat, Mode, OFlags, CWD},
    io::Errno,
};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A directory that nothing here leads out of.
pub(super) struct Root {
    /// Without symbolic links.
    path: PathBuf,
}

impl Root {
    pub(super) fn new(path: &Path) -> Result<Self> {
        let real = path
            .canonicalize()
            .map_err(|err| failed("open", path, &err))?;
        assert!(real.is_absolute());
        Ok(Self { path: real })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Open the file at `key` to read it.
    pub(super) fn open_file(&self, key: &str) -> Result<File> {
        let path = self.path.join(key);
        let real = self.resolve(&path)?;
        let inside = real.strip_prefix(&self.path).unwrap_or(Path::new(""));
        let Some(name) = inside.file_name() else {
            return Err(refused(format!("'{}' is not a file", path.display())));
        };
        let dir = self.walk(inside.parent().unwrap_or(Path::new("")), false)?;
        // Whatever has taken the place of the file by now is opened without waiting for it.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = openat(&dir, name, flags, Mode::empty());
        let file = file.map_err(|err| failed("read", &path, &err.into()))?;
        Ok(File::from(file))
    }

    /// Give the file `from` the name `key`, and create the directories that this needs.
    pub(super) fn rename_to(&self, from: &Path, key: &str) -> Result<()> {
        let dest = self.path.join(key);
        let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
            return Err(refused(format!("'{}' is not a file", dest.display())));
        };
        let exists = |dir: &&Path| dir.exists();
        let existing = parent.ancestors().find(exists).unwrap_or(&self.path);
        let missing = parent.strip_prefix(existing).unwrap_or(Path::new(""));
        let real = self.resolve(existing)?;
        let inside = real.strip_prefix(&self.path).unwrap_or(Path::new(""));
        let dir = self.walk(&inside.join(missing), true)?;
        renameat(CWD, from, &dir, name).map_err(|err| failed("publish", &dest, &err.into()))
    }

    /// The path without symbolic links, if it is inside.
    fn resolve(&self, path: &Path) -> Result<PathBuf> {
        let real = path
            .canonicalize()
            .map_err(|err| failed("open", path, &err))?;
        if !real.starts_with(&self.path) {
            return Err(refused(format!(
                "'{}' leads out of the artifacts of the space, to '{}'",
                path.display(),
                real.display()
            )));
        }
        Ok(real)
    }

    /// Open the directory `inside`, name by name. A symbolic link on the way is an error.
    fn walk(&self, inside: &Path, create: bool) -> Result<OwnedFd> {
        assert!(inside.is_relative());
        let what = if create { "create" } else { "open" };
        let mut path = self.path.clone();
        let mut dir = open(&path, DIR_FLAGS, Mode::empty())
            .map_err(|err| failed("open", &path, &err.into()))?;
        for name in inside {
            path.push(name);
            let mut next = openat(&dir, name, DIR_FLAGS, Mode::empty());
            if create && matches!(next, Err(Errno::NOENT)) {
                // Another program may create it at the same time.
                match mkdirat(&dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(failed(what, &path, &io::Error::from(err))),
                }
                next = openat(&dir, name, DIR_FLAGS, Mode::empty());
            }
            dir = next.map_err(|err| failed(what, &path, &err.into()))?;
        }
        Ok(dir)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rustix::fs::{renameat_with, RenameFlags};
    use std::{
        fs,
        os::unix::fs::symlink,
        sync::atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn a_walk_follows_no_link() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("root/a/b")).unwrap();
        fs::create_dir(tmp.path().join("out")).unwrap();
        let root = Root::new(&tmp.path().join("root")).unwrap();
        symlink(tmp.path().join("out"), root.path().join("a/link")).unwrap();
        assert!(root.walk(Path::new("a/b"), false).is_ok());
        assert!(root.walk(Path::new("a/c"), false).is_err());
        for inside in ["a/link", "a/link/new"] {
            assert!(root.walk(Path::new(inside), true).is_err(), "{inside}");
        }
        assert!(root.walk(Path::new("a/c/d"), true).is_ok());
        assert!(root.path().join("a/c/d").is_dir());
        let outside = fs::read_dir(tmp.path().join("out")).unwrap();
        assert_eq!(outside.count(), 0);
    }

    #[test]
    fn a_link_that_is_put_in_place_meanwhile_leads_nowhere() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, out) = (tmp.path().join("root/dir"), tmp.path().join("out"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(out.join("file"), "secret").unwrap();
        fs::write(dir.join("file"), "public").unwrap();
        fs::write(tmp.path().join("root/file"), "public").unwrap();
        let root = Root::new(&tmp.path().join("root")).unwrap();
        let is_done = AtomicBool::new(false);
        let swap = |place: &Path, target: &Path, link: &Path| {
            symlink(target, link).unwrap();
            while !is_done.load(Ordering::Relaxed) {
                renameat_with(CWD, link, CWD, place, RenameFlags::EXCHANGE).unwrap();
            }
        };
        let followed = std::thread::scope(|scope| {
            scope.spawn(|| swap(&dir, &out, &tmp.path().join("link-1")));
            let (file, secret) = (root.path().join("file"), out.join("file"));
            let link = tmp.path().join("link-2");
            scope.spawn(move || swap(&file, &secret, &link));
            let staged = tmp.path().join("staged");
            let leads_out = |_: &u32| {
                fs::write(&staged, "new").unwrap();
                let _ = root.rename_to(&staged, "dir/key");
                let read = |key| {
                    root.open_file(key)
                        .and_then(|file| Ok(io::read_to_string(file)?))
                };
                ["dir/file", "file"]
                    .iter()
                    .any(|key| read(key).is_ok_and(|text| text != "public"))
            };
            let followed = (0..500).find(leads_out);
            is_done.store(true, Ordering::Relaxed);
            followed
        });
        assert_eq!(followed, None);
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    }
}

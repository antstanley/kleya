//! Reads the files of a Library, whose names, links and sizes can be hostile.

use super::invalid;
use kleya_core::{Error, Result};
use node_core::library::{
    is_ignored,
    limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_ENTRIES_MAX, LIBRARY_FILES_MAX},
    safe_path, LibraryFile, LibraryTree,
};
use rustix::{
    fs::{fstat, open, openat, statat, AtFlags, Dir, FileType, Mode, OFlags, Stat},
    io::Errno,
};
use std::{
    fs::File,
    io::Read as _,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
};

/// The open directory of a Library.
pub(super) struct LibraryDir {
    path: PathBuf,
    root: OwnedFd,
}

/// Reads directories of one Library, within its limits in all.
pub(super) struct Reader<'a> {
    dir: &'a LibraryDir,
    entries_left: usize,
    files_left: usize,
    bytes_left: usize,
}

impl LibraryDir {
    /// Open the directory after its links are resolved.
    pub fn open(path: &Path) -> Result<Self> {
        let found = path.canonicalize().map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                invalid(format!("there is no Library at {}", path.display()))
            }
            std::io::ErrorKind::NotADirectory => {
                invalid(format!("{} is not a directory", path.display()))
            }
            _ => Error::Io(error),
        })?;
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY;
        let root = open(&found, flags, Mode::empty()).map_err(|error| match error {
            Errno::NOTDIR => invalid(format!("{} is not a directory", found.display())),
            _ => Error::Io(error.into()),
        })?;
        check_owner(&fstat(&root).map_err(io)?, &found.display().to_string())?;
        assert!(found.is_absolute());
        Ok(Self { path: found, root })
    }

    /// The path without links.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read one file of at most `max` bytes.
    pub fn read_file(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.open_directory(parent)?;
        Ok(read_regular(&parent, name, path, max)?.contents)
    }

    pub fn reader(&self) -> Reader<'_> {
        Reader {
            dir: self,
            entries_left: LIBRARY_ENTRIES_MAX,
            files_left: LIBRARY_FILES_MAX,
            bytes_left: LIBRARY_BUNDLE_BYTES_MAX,
        }
    }

    /// Open a directory below that of the Library, without following a link anywhere.
    fn open_directory(&self, path: &str) -> Result<OwnedFd> {
        let mut directory = self.root.try_clone()?;
        for (at, part) in path.split('/').filter(|part| !part.is_empty()).enumerate() {
            let parts: Vec<_> = path.split('/').take(at + 1).collect();
            let shown = parts.join("/");
            if stat(&directory, part, &shown)?.1 != FileType::Directory {
                return Err(invalid(format!("'{shown}' is not a directory")));
            }
            let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY;
            directory = openat(&directory, part, flags, Mode::empty()).map_err(io)?;
            check_owner(&fstat(&directory).map_err(io)?, &shown)?;
        }
        Ok(directory)
    }
}

impl Reader<'_> {
    /// Read every file below the directory `path`, which is relative to the Library.
    pub fn read_tree(&mut self, path: &str) -> Result<LibraryTree> {
        safe_path(path)?;
        let mut tree = LibraryTree::new();
        let mut open = vec![path.to_owned()];
        while let Some(at) = open.pop() {
            let directory = self.dir.open_directory(&at)?;
            for name in self.names(&directory, &at)? {
                let entry = format!("{at}/{name}");
                let below = &entry[path.len() + 1..];
                safe_path(below)?;
                match stat(&directory, &name, &entry)?.1 {
                    FileType::Directory => open.push(entry),
                    FileType::RegularFile => {
                        let file = self.read_counted(&directory, &name, &entry)?;
                        tree.insert(below.to_owned(), file);
                    }
                    FileType::Symlink => {
                        return Err(invalid(format!("'{entry}' is a symlink")));
                    }
                    _ => return Err(invalid(format!("'{entry}' is a special file"))),
                }
            }
        }
        Ok(tree)
    }

    fn read_counted(&mut self, parent: &OwnedFd, name: &str, shown: &str) -> Result<LibraryFile> {
        if self.files_left == 0 {
            return Err(invalid(format!(
                "the Library has more than {LIBRARY_FILES_MAX} files"
            )));
        }
        let file = read_regular(parent, name, shown, self.bytes_left).map_err(|error| {
            if matches!(&error, Error::ConfigInvalid { reason } if reason.ends_with(TOO_LARGE)) {
                return invalid(format!(
                    "the Library has more than {LIBRARY_BUNDLE_BYTES_MAX} bytes"
                ));
            }
            error
        })?;
        self.files_left -= 1;
        self.bytes_left -= file.contents.len();
        Ok(file)
    }

    /// The names in a directory without the ignored ones, in order.
    fn names(&mut self, directory: &OwnedFd, shown: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in Dir::read_from(directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            self.entries_left = self.entries_left.checked_sub(1).ok_or_else(|| {
                invalid(format!(
                    "the Library has more than {LIBRARY_ENTRIES_MAX} files and directories"
                ))
            })?;
            let name = std::str::from_utf8(name)
                .map_err(|_| invalid(format!("'{shown}' has an entry that is not ASCII")))?;
            if !is_ignored(name) {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        Ok(names)
    }
}

const TOO_LARGE: &str = "is too large";

fn io(error: Errno) -> Error {
    Error::Io(error.into())
}

fn stat(parent: impl AsFd, name: &str, shown: &str) -> Result<(Stat, FileType)> {
    let found = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| match error {
        Errno::NOENT => invalid(format!("the Library has no '{shown}'")),
        _ => io(error),
    })?;
    let kind = FileType::from_raw_mode(found.st_mode);
    Ok((found, kind))
}

/// Accept what only the operator or `root` can change.
fn check_owner(found: &Stat, shown: &str) -> Result<()> {
    let operator = rustix::process::geteuid().as_raw();
    if found.st_uid != operator && found.st_uid != 0 {
        return Err(invalid(format!("'{shown}' belongs to another user")));
    }
    if Mode::from_raw_mode(found.st_mode).intersects(Mode::WGRP | Mode::WOTH) {
        return Err(invalid(format!(
            "'{shown}' is writable by its group or by others; run: chmod go-w"
        )));
    }
    Ok(())
}

/// Read a regular file, and look at its owner and type after it is open.
fn read_regular(parent: &OwnedFd, name: &str, shown: &str, max: usize) -> Result<LibraryFile> {
    // Before it is opened, because that alone can change something in a device or pipe.
    if stat(parent, name, shown)?.1 != FileType::RegularFile {
        return Err(invalid(format!("'{shown}' is not a regular file")));
    }
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = openat(parent, name, flags | OFlags::RDONLY, Mode::empty()).map_err(io)?;
    let found = fstat(&file).map_err(io)?;
    if FileType::from_raw_mode(found.st_mode) != FileType::RegularFile {
        return Err(invalid(format!("'{shown}' is not a regular file")));
    }
    check_owner(&found, shown)?;
    let mut contents = Vec::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    File::from(file).take(limit).read_to_end(&mut contents)?;
    if contents.len() > max {
        return Err(invalid(format!("'{shown}' {TOO_LARGE}")));
    }
    Ok(LibraryFile {
        contents,
        executable: Mode::from_raw_mode(found.st_mode).contains(Mode::XUSR),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    fn directory() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("skills/a/x")).unwrap();
        for (path, text) in [("skills/a/one", "1"), ("skills/a/x/two", "22")] {
            fs::write(root.path().join(path), text).unwrap();
            let mode = fs::Permissions::from_mode(0o600);
            fs::set_permissions(root.path().join(path), mode).unwrap();
        }
        for path in ["skills", "skills/a", "skills/a/x"] {
            let mode = fs::Permissions::from_mode(0o700);
            fs::set_permissions(root.path().join(path), mode).unwrap();
        }
        root
    }

    #[test]
    fn a_reader_counts_all_trees_together() {
        let root = directory();
        let dir = LibraryDir::open(root.path()).unwrap();
        let mut reader = dir.reader();
        let tree = reader.read_tree("skills/a").unwrap();
        assert_eq!(tree.keys().collect::<Vec<_>>(), ["one", "x/two"]);
        assert_eq!(reader.files_left, LIBRARY_FILES_MAX - 2);
        assert_eq!(reader.bytes_left, LIBRARY_BUNDLE_BYTES_MAX - 3);
        assert_eq!(reader.entries_left, LIBRARY_ENTRIES_MAX - 3);

        reader.bytes_left = 3;
        reader.read_tree("skills/a").unwrap();
        reader.bytes_left = 2;
        reader.read_tree("skills/a").unwrap_err();
        reader.bytes_left = 3;
        reader.files_left = 1;
        reader.read_tree("skills/a").unwrap_err();
    }

    #[test]
    fn only_the_operator_and_root_may_own_a_file() {
        let root = directory();
        let mut found = rustix::fs::stat(root.path().join("skills/a/one")).unwrap();
        let operator = found.st_uid;
        for owner in [operator, 0] {
            found.st_uid = owner;
            check_owner(&found, "one").unwrap();
        }
        found.st_uid = operator.wrapping_add(1).max(1);
        let refused = check_owner(&found, "one").unwrap_err().to_string();
        assert!(refused.contains("belongs to another user"), "{refused}");
    }
}

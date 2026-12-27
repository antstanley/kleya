//! Which directory is a copy, and which copy it is.
//!
//! The record says without a key where files are. It is written before the first of them and goes
//! after the last. The daemon reads, changes and deletes files only in a directory whose `copy-id`
//! is the one in the record.

use super::disk::{at, set_mode, Disk, COPY_ID_FILE, OWN_DIR};
use crate::{host_files::is_among_host_files, lease_marks::replace_file};
use nix::unistd::{geteuid, AccessFlags};
use space_core::{
    model::{LocalCopyRecord, SpaceId},
    Result, SpaceError,
};
use std::{
    fs,
    io::{self, ErrorKind, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Where the kernel says which boot this is.
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";
/// Mode of the root of a copy: nobody but its owner reads it, and nobody creates names in it.
const ROOT_MODE: u32 = 0o500;
const WORKSPACES_MODE: u32 = 0o555;

fn invalid(reason: String) -> SpaceError {
    SpaceError::Validation { reason }
}

/// A record for a new copy at `path`, which has to be absolute.
pub fn new_record(space_id: SpaceId, path: PathBuf) -> Result<LocalCopyRecord> {
    LocalCopyRecord::new(space_id, path, boot_id()?)
}

/// The boot that the kernel is in.
pub(super) fn boot_id() -> Result<String> {
    Ok(fs::read_to_string(BOOT_ID_FILE)?.trim().to_owned())
}

/// Store the record in `space_dir`, durably.
pub fn write_record(space_dir: &Path, record: &LocalCopyRecord) -> Result<()> {
    record.validate()?;
    let json = serde_json::to_vec(record).map_err(|err| SpaceError::Serialization {
        reason: format!("the record of the local copy: {err}"),
    })?;
    replace_file(&space_dir.join(LocalCopyRecord::FILE), &json)?;
    Ok(())
}

/// Delete the record in `space_dir`, after the last file of the copy.
pub fn delete_record(space_dir: &Path) -> Result<()> {
    match fs::remove_file(space_dir.join(LocalCopyRecord::FILE)) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

/// Fail unless a copy can be made at `path`: an empty directory of this user, or none, on a file
/// system that shows every change. Changes nothing.
pub fn check_place(path: &Path) -> Result<()> {
    let refused = |why: String| invalid(format!("no local copy at {}: {why}", path.display()));
    if !path.is_absolute() {
        return Err(refused("the path is not absolute".into()));
    }
    match fs::symlink_metadata(path) {
        Ok(there) if !there.is_dir() => return Err(refused("it is no directory".into())),
        Ok(there) if there.uid() != geteuid().as_raw() => {
            return Err(refused("it belongs to another user".into()));
        }
        Ok(_) if fs::read_dir(path)?.next().is_some() => {
            return Err(refused("the directory is not empty".into()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let there = path.ancestors().find(|dir| dir.is_dir());
    let there = there.ok_or_else(|| refused("nothing leads there".into()))?;
    if there != path && nix::unistd::access(there, AccessFlags::W_OK).is_err() {
        return Err(refused(format!("{} is not writable", there.display())));
    }
    if let Some(copy) = copy_around(&fs::canonicalize(there)?) {
        let around = copy.display();
        return Err(refused(format!("it is inside the local copy at {around}")));
    }
    if is_among_host_files(&resolved(path)?) {
        let why = "it is among the host files of a Space, which are deleted with it";
        return Err(refused(why.into()));
    }
    file_system::check(there).map_err(refused)
}

/// `path` without symbolic links. What is not there yet has none.
pub(crate) fn resolved(path: &Path) -> io::Result<PathBuf> {
    let there = path.ancestors().find(|dir| dir.is_dir());
    let there = there.unwrap_or(Path::new("/"));
    let missing = path.strip_prefix(there).unwrap_or(path);
    Ok(fs::canonicalize(there)?.join(missing))
}

/// The copy of any Space that `dir`, a path without links, is in. Its passes would store what is
/// written there for everybody who reads that Space.
pub(crate) fn copy_around(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .find(|above| fs::symlink_metadata(above.join(COPY_ID_FILE)).is_ok())
}

/// Create the directories of the copy in `record`, at a place that [`check_place`] has passed.
pub fn create_root(record: &LocalCopyRecord) -> Result<Disk> {
    let path = &record.path;
    fs::create_dir_all(path)?;
    let disk = Disk::open_root(path)?;
    let mut made = Vec::new();
    let mut create = || -> io::Result<()> {
        set_mode(disk.root(), ROOT_MODE | 0o200)?;
        for dir in [OWN_DIR, "ws"] {
            disk.create_dir(dir)?;
            made.push(dir);
        }
        disk.set_dir_mode("ws", WORKSPACES_MODE)?;
        // Last, because the directory is a copy from then on.
        let mut id = disk.create_file(COPY_ID_FILE)?;
        id.write_all(record.copy_id.as_bytes())?;
        id.sync_all()?;
        set_mode(disk.root(), ROOT_MODE)
    };
    if let Err(err) = create() {
        // Whatever is left would make the next try fail, because the directory is not empty. What
        // was there before stays.
        drop(set_mode(disk.root(), ROOT_MODE | 0o200));
        if made.contains(&OWN_DIR) {
            drop(disk.delete_file(COPY_ID_FILE));
        }
        for dir in made {
            drop(disk.delete_dir(dir));
        }
        return Err(at("create", &path.display().to_string(), &err));
    }
    Disk::open(path, &record.copy_id)
}

#[cfg(target_os = "linux")]
mod file_system {
    use nix::sys::statfs::{statfs, EXT4_SUPER_MAGIC, OVERLAYFS_SUPER_MAGIC, XFS_SUPER_MAGIC};
    use std::{fs, path::Path};

    /// Fail if changes to files in `dir` could go unnoticed.
    pub(super) fn check(dir: &Path) -> Result<(), String> {
        let kind = statfs(dir)
            .map_err(|err| err.to_string())?
            .filesystem_type();
        if kind == EXT4_SUPER_MAGIC || kind == XFS_SUPER_MAGIC {
            return Ok(());
        }
        if kind != OVERLAYFS_SUPER_MAGIC {
            return Err(
                "its file system is neither ext4, XFS nor an overlay, so changes could go \
                        unnoticed"
                    .into(),
            );
        }
        let dir = fs::canonicalize(dir).map_err(|err| err.to_string())?;
        let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|err| err.to_string())?;
        if is_volatile(&mounts, &dir) {
            return Err(
                "its overlay file system is mounted 'volatile', so changes could go \
                        unnoticed"
                    .into(),
            );
        }
        Ok(())
    }

    /// Whether the mount that has `dir` is `volatile`, by the lines of `mountinfo`. If its line is
    /// not found, it is taken for one.
    pub(super) fn is_volatile(mounts: &str, dir: &Path) -> bool {
        let mut found: Option<(usize, bool)> = None;
        for line in mounts.lines() {
            let Some((mount, file_system)) = line.split_once(" - ") else {
                continue;
            };
            let point = mount.split(' ').nth(4).unwrap_or_default();
            let point = point.replace("\\040", " ").replace("\\134", "\\");
            let options = file_system.split(' ').nth(2).unwrap_or_default();
            let options = options.split(',').any(|option| option == "volatile");
            // The last one at the same point covers the others.
            let is_nearer = found.is_none_or(|(len, _)| point.len() >= len);
            if dir.starts_with(&point) && is_nearer {
                found = Some((point.len(), options));
            }
        }
        found.is_none_or(|(_, is_volatile)| is_volatile)
    }
}

#[cfg(not(target_os = "linux"))]
mod file_system {
    use std::path::Path;

    /// Copies are made on Linux only.
    pub(super) fn check(_: &Path) -> Result<(), String> {
        Err("local copies are made on Linux only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_not_made_among_files_that_are_deleted_with_a_space() {
        let dir = tempfile::tempdir().unwrap();
        let space = space_core::model::Blake3Digest::hash(b"a Space").to_hex();
        let among = dir.path().join("kleya/workspaces").join(space);
        for (place, is_made) in [(among.join("agent-1/copy"), false), (among, true)] {
            if is_made {
                fs::create_dir_all(&place).unwrap();
            }
            let said = check_place(&place).unwrap_err().to_string();
            assert!(said.contains("among the host files"), "{said}");
        }
    }

    #[cfg(target_os = "linux")]
    fn record(path: &Path) -> Result<LocalCopyRecord> {
        let id = space_core::model::Blake3Digest::hash(b"a Space");
        let space_id = serde_json::from_value(serde_json::json!(id.to_hex())).unwrap();
        new_record(space_id, path.to_path_buf())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_record_is_there_until_it_is_deleted_and_only_for_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let written = record(Path::new("/somewhere")).unwrap();
        assert!(record(Path::new("somewhere")).is_err());
        write_record(dir.path(), &written).unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), Some(written));
        let path = dir.path().join(LocalCopyRecord::FILE);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        delete_record(dir.path()).unwrap();
        delete_record(dir.path()).unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_volatile_overlay_is_found_by_its_nearest_mount() {
        let mounts = "1 0 0:1 / / rw - overlay overlay rw,volatile\n\
                      2 1 0:2 / /a\\040b rw - overlay overlay rw,upperdir=/x\n\
                      3 1 0:3 / /c rw - overlay overlay rw\n\
                      4 1 0:4 / /c rw - overlay overlay rw,volatile\n";
        for (dir, is_volatile) in [
            ("/", true),
            ("/x", true),
            ("/a b/c", false),
            ("/a", true),
            ("/c/d", true),
        ] {
            let found = file_system::is_volatile(mounts, Path::new(dir));
            assert_eq!(found, is_volatile, "{dir}");
        }
        assert!(file_system::is_volatile("", Path::new("/")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_that_could_not_be_made_a_copy_is_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        // It has come after the place was checked.
        fs::create_dir_all(path.join("ws")).unwrap();
        fs::write(path.join("ws/x"), "x").unwrap();
        let record = record(&path).unwrap();
        assert!(create_root(&record).is_err());
        let names = fs::read_dir(&path).unwrap();
        let names: Vec<_> = names.map(|name| name.unwrap().file_name()).collect();
        assert_eq!(names, ["ws"]);
        assert!(path.join("ws/x").exists());
        fs::remove_dir_all(path.join("ws")).unwrap();
        let disk = create_root(&record).unwrap();
        // Its directories are closed, so whoever deletes `dir` could not delete them.
        crate::local_copy::close::discard(&disk, &path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn only_an_empty_directory_of_this_user_becomes_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        for (path, why) in [
            (PathBuf::from("relative"), "not absolute"),
            (dir.path().join("full"), "not empty"),
            (dir.path().join("file"), "no directory"),
            (dir.path().join("link"), "no directory"),
            #[cfg(target_os = "linux")]
            (PathBuf::from("/dev/shm/x"), "file system"),
        ] {
            fs::create_dir_all(dir.path().join("full/x")).unwrap();
            fs::write(dir.path().join("file"), "x").unwrap();
            let _ = std::os::unix::fs::symlink("full/x", dir.path().join("link"));
            let refused = check_place(&path).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
        }
    }
}

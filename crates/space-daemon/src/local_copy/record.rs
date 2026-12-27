//! Which directory is a copy, and which copy it is.
//!
//! The record says without a key where files are. It is written before the first of them and goes
//! after the last. The daemon reads, changes and deletes files only in a directory whose `copy-id`
//! is the one in the record.

use super::disk::{at, set_mode, Disk, COPY_ID_FILE, OWN_DIR};
use crate::lease_marks::replace_file;
use nix::unistd::{geteuid, AccessFlags};
use serde::{Deserialize, Serialize};
use space_core::{crypto::random_bytes, model::SpaceId, Result, SpaceError};
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Name of the record in the state directory of the Space.
pub const COPY_RECORD_FILE: &str = "copy.json";
/// Where the kernel says which boot this is.
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";
const RECORD_VERSION: u32 = 1;
/// Largest record that is read, in bytes: a path of 4,096, escaped, and the rest.
const RECORD_BYTES_MAX: u64 = 32 * 1024;
const COPY_ID_BYTES: usize = 16;
/// Mode of the root of a copy: nobody but its owner reads it, and nobody creates names in it.
const ROOT_MODE: u32 = 0o500;
const WORKSPACES_MODE: u32 = 0o555;

/// The plaintext record of a local copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalCopyRecord {
    /// Always `1`.
    pub version: u32,
    /// Identity of the Space.
    pub space_id: SpaceId,
    /// Absolute path of the copy.
    pub path: PathBuf,
    /// 16 random bytes as hex, also in the copy itself.
    pub copy_id: String,
    /// The boot in which the copy was made. After another one its files may be older than what the
    /// store has, and nothing tells which are, so no pass reads them any more.
    pub boot_id: String,
}

fn invalid(reason: String) -> SpaceError {
    SpaceError::Validation { reason }
}

/// The boot that this program runs in.
pub fn boot_id() -> Result<String> {
    let id = fs::read_to_string(BOOT_ID_FILE)?.trim().to_owned();
    if !is_boot_id(&id) {
        return Err(invalid(format!("{BOOT_ID_FILE} has no boot ID")));
    }
    Ok(id)
}

fn is_hex(text: &str, len: usize) -> bool {
    let is_digit = |digit: u8| digit.is_ascii_digit() || (b'a'..=b'f').contains(&digit);
    text.len() == len && text.bytes().all(is_digit)
}

fn is_boot_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    parts.len() == lengths.len()
        && parts
            .iter()
            .zip(lengths)
            .all(|(part, len)| is_hex(part, len))
}

impl LocalCopyRecord {
    /// A record for a new copy at `path`, which has to be absolute.
    pub fn new(space_id: SpaceId, path: PathBuf) -> Result<Self> {
        let id: [u8; COPY_ID_BYTES] = random_bytes()?;
        let record = Self {
            version: RECORD_VERSION,
            space_id,
            path,
            copy_id: format!("{:032x}", u128::from_be_bytes(id)),
            boot_id: boot_id()?,
        };
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<()> {
        let is_valid = self.version == RECORD_VERSION
            && self.path.is_absolute()
            && is_hex(&self.copy_id, COPY_ID_BYTES * 2)
            && is_boot_id(&self.boot_id);
        if is_valid {
            return Ok(());
        }
        Err(invalid("the record of the local copy is damaged".into()))
    }

    /// Read the record in `space_dir`. `None` if this host has no copy of the Space.
    pub fn read(space_dir: &Path) -> Result<Option<Self>> {
        let path = space_dir.join(COPY_RECORD_FILE);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut json = Vec::new();
        file.take(RECORD_BYTES_MAX).read_to_end(&mut json)?;
        let damaged = |reason: String| invalid(format!("{}: {reason}", path.display()));
        let record: Self = serde_json::from_slice(&json).map_err(|err| damaged(err.to_string()))?;
        record.validate().map_err(|err| damaged(err.to_string()))?;
        Ok(Some(record))
    }

    /// Store the record in `space_dir`, durably.
    pub fn write(&self, space_dir: &Path) -> Result<()> {
        self.validate()?;
        let json = serde_json::to_vec(self).map_err(|err| SpaceError::Serialization {
            reason: format!("the record of the local copy: {err}"),
        })?;
        replace_file(&space_dir.join(COPY_RECORD_FILE), &json)?;
        Ok(())
    }

    /// Delete the record in `space_dir`, after the last file of the copy.
    pub fn delete(space_dir: &Path) -> Result<()> {
        match fs::remove_file(space_dir.join(COPY_RECORD_FILE)) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// Whether the files may be older than what the store has.
    pub fn is_of_other_boot(&self) -> Result<bool> {
        Ok(boot_id()? != self.boot_id)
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
    file_system::check(there).map_err(refused)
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

    #[cfg(target_os = "linux")]
    fn record(path: &Path) -> LocalCopyRecord {
        let id = space_core::model::Blake3Digest::hash(b"a Space");
        let space_id = serde_json::from_value(serde_json::json!(id.to_hex())).unwrap();
        LocalCopyRecord::new(space_id, path.to_path_buf()).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_record_is_read_as_it_was_written_and_a_damaged_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), None);
        let written = record(Path::new("/somewhere"));
        written.write(dir.path()).unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), Some(written));
        let path = dir.path().join(COPY_RECORD_FILE);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let json = fs::read_to_string(&path).unwrap();
        for (from, to) in [
            ("\"version\":1", "\"version\":2"),
            ("/somewhere", "somewhere"),
            ("\"copy_id\":\"", "\"copy_id\":\"f"),
            ("\"boot_id\":\"", "\"boot_id\":\"f"),
            ("{", "{\"x\":1,"),
        ] {
            fs::write(&path, json.replacen(from, to, 1)).unwrap();
            assert!(LocalCopyRecord::read(dir.path()).is_err(), "{from}");
        }
        LocalCopyRecord::delete(dir.path()).unwrap();
        LocalCopyRecord::delete(dir.path()).unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_is_of_the_boot_in_which_it_was_made() {
        let mut record = record(Path::new("/somewhere"));
        assert!(!record.is_of_other_boot().unwrap());
        record.boot_id = "00000000-0000-0000-0000-000000000000".into();
        assert!(record.is_of_other_boot().unwrap());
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
        let record = record(&path);
        assert!(create_root(&record).is_err());
        let names = fs::read_dir(&path).unwrap();
        let names: Vec<_> = names.map(|name| name.unwrap().file_name()).collect();
        assert_eq!(names, ["ws"]);
        assert!(path.join("ws/x").exists());
        fs::remove_dir_all(path.join("ws")).unwrap();
        create_root(&record).unwrap();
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

//! Private, atomic state and transactional `.config/` `RemoteMachine` store.

use crate::{failure, invalid};
use kleya_core::Result;
use nix::libc::{O_NOFOLLOW, O_NONBLOCK};
use node_core::{blake3_hex, relative, RemoteJob, RemoteMachine, FILE_MAX, FRAME_MAX};
use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// Ensure `dir` exists as an owner-only (`0700`) non-symlink directory.
///
/// # Errors
///
/// Returns I/O or ownership/permission errors if `dir` is not private.
pub fn private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_symlink()
        || !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(failure("expected a private Kleya state directory"));
    }
    Ok(())
}

/// Read a bounded regular file without following symlinks or blocking on FIFOs.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if not a regular file or exceeding `max`.
pub fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max as u64 {
        return Err(invalid("expected a bounded regular file"));
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(invalid("file exceeded size limit"));
    }
    Ok(bytes)
}

/// Atomically write `data` to `path` with mode `0600` (tempfile default), fsyncing file and parent.
///
/// # Errors
///
/// Returns I/O errors if staging, fsync, or rename fails.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("missing parent directory"))?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn remove_durable(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Read an optional bounded regular file, returning `Ok(None)` on `NotFound`.
///
/// # Errors
///
/// Returns errors for non-regular files, symlinks, oversize files, or I/O failures.
pub fn read_optional(path: &Path, max: usize) -> Result<Option<Vec<u8>>> {
    match read_bounded(path, max) {
        Ok(data) => Ok(Some(data)),
        Err(kleya_core::Error::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn beneath(root: &Path, rel: &str, create: bool) -> Result<PathBuf> {
    relative(rel)?;
    let mut path = root.to_owned();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => return Err(invalid("symlinks are not allowed")),
            Ok(_) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if create && parts.peek().is_some() {
                    DirBuilder::new().mode(0o700).create(&path)?;
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}

/// Resolve a relative working directory strictly beneath `home` without symlink escape.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if escaping `home`, symlinked, or missing.
pub fn resolve_cwd(home: &Path, rel: Option<&str>) -> Result<PathBuf> {
    let path = beneath(home, rel.unwrap_or("."), false)?;
    if !path.is_dir() {
        return Err(invalid("remote working directory is missing"));
    }
    Ok(path)
}

/// Validated `RemoteJob` document plus optional UTF-8 script payload.
pub struct JobInput {
    /// Raw JSON document bytes (`<= FRAME_MAX`).
    pub document: Vec<u8>,
    /// Optional raw UTF-8 Bash script bytes (`<= FILE_MAX`).
    pub script: Option<Vec<u8>>,
}

impl JobInput {
    /// Validate document JSON and verify script presence, UTF-8 validity, and bounds.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if document or script violates bounds.
    pub fn validate(&self) -> Result<RemoteJob> {
        if self.document.len() > FRAME_MAX {
            return Err(invalid("job document exceeds 64 KiB limit"));
        }
        let job = RemoteJob::parse(&self.document)?;
        if job.script.is_some() != self.script.is_some()
            || self.script.as_ref().is_some_and(|s| {
                s.len() > FILE_MAX || s.contains(&0) || std::str::from_utf8(s).is_err()
            })
        {
            return Err(invalid("missing, unexpected or invalid job script"));
        }
        Ok(job)
    }
}

/// Transactional `.config/` `RemoteMachine` store with crash rollback journaling.
pub struct MachineStore<'a> {
    /// Development user's home directory.
    pub home: &'a Path,
    /// Private state directory holding `machine.json` and `pending-machine.json`.
    pub state: &'a Path,
}

const EMPTY_MACHINE: &[u8] = br#"{"version":1}"#;

impl MachineStore<'_> {
    fn active(&self) -> Result<Vec<u8>> {
        Ok(read_optional(&self.state.join("machine.json"), FILE_MAX)?
            .unwrap_or_else(|| EMPTY_MACHINE.to_vec()))
    }

    /// Recover any interrupted `pending-machine.json` transition (rolling forward
    /// if consistent, else rolling back to active) and return the active `RemoteMachine`.
    ///
    /// # Errors
    ///
    /// Returns errors on local edit conflicts or I/O failures.
    pub fn recover(&self) -> Result<RemoteMachine> {
        let intent = self.state.join("pending-machine.json");
        if let Some(next) = read_optional(&intent, FILE_MAX)? {
            if self.replace(&next, true).is_err() {
                self.rollback(&next)?;
            }
        }
        RemoteMachine::parse(&self.active()?)
    }

    fn rollback(&self, next: &[u8]) -> Result<()> {
        let intent = self.state.join("pending-machine.json");
        let old = RemoteMachine::parse(&self.active()?)?;
        let Ok(new) = RemoteMachine::parse(next) else {
            return remove_durable(&intent);
        };
        let paths: BTreeSet<&String> = old.files.keys().chain(new.files.keys()).collect();
        for name in paths {
            let file = beneath(self.home, name, false)?;
            let actual = read_optional(&file, FILE_MAX)?;
            let original = old.files.get(name).map(String::as_bytes);
            if actual.as_deref() == original {
                continue;
            }
            if actual.as_deref() != new.files.get(name).map(String::as_bytes) {
                return Err(failure(
                    "managed file conflict: preserve local edits before configuring",
                ));
            }
            if let Some(contents) = original {
                atomic_write(&beneath(self.home, name, true)?, contents)?;
            } else {
                remove_durable(&file)?;
            }
        }
        remove_durable(&intent)
    }

    /// Atomically replace the active `RemoteMachine` configuration.
    ///
    /// # Errors
    ///
    /// Returns errors if validation fails, local edits conflict, or writes fail
    /// (rolling back partial writes to leave the previous revision intact).
    pub fn apply(&self, next: &[u8]) -> Result<()> {
        self.recover()?;
        self.replace(next, false)
    }

    fn replace(&self, next: &[u8], recovering: bool) -> Result<()> {
        let current = self.active()?;
        let old = RemoteMachine::parse(&current)?;
        let new = RemoteMachine::parse(next)?;
        resolve_cwd(self.home, new.cwd.as_deref())?;
        let mut changes = Vec::new();
        let paths: BTreeSet<&String> = old.files.keys().chain(new.files.keys()).collect();
        for name in paths {
            let file = beneath(self.home, name, false)?;
            let actual = read_optional(&file, FILE_MAX)?;
            let original = old.files.get(name).map(String::as_bytes);
            let wanted = new.files.get(name).map(String::as_bytes);
            if actual.as_deref() != original && !(recovering && actual.as_deref() == wanted) {
                return Err(failure(
                    "managed file conflict: preserve local edits before configuring",
                ));
            }
            let exposed = actual.is_some() && fs::symlink_metadata(&file)?.mode() & 0o077 != 0;
            if actual.as_deref() != wanted || exposed {
                changes.push((name, wanted));
            }
        }
        if !recovering && changes.is_empty() && blake3_hex(next) == blake3_hex(&current) {
            return Ok(());
        }
        let intent = self.state.join("pending-machine.json");
        if !recovering {
            atomic_write(&intent, next)?;
        }
        let write = || -> Result<()> {
            for (name, wanted) in changes {
                let file = beneath(self.home, name, true)?;
                if let Some(contents) = wanted {
                    atomic_write(&file, contents)?;
                } else {
                    remove_durable(&file)?;
                }
            }
            atomic_write(&self.state.join("machine.json"), next)
        };
        if let Err(e) = write() {
            if !recovering {
                let _ = self.rollback(next);
            }
            return Err(e);
        }
        remove_durable(&intent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    const FIRST: &[u8] =
        br#"{"version":1,"files":{".config/example/a":"one",".config/example/b":"two"}}"#;
    const NEXT: &[u8] = br#"{"version":1,"files":{".config/example/a":"changed"}}"#;
    const ONE: &[u8] = br#"{"version":1,"files":{".config/example/a":"one"}}"#;
    const TWO: &[u8] =
        br#"{"version":1,"files":{".config/example/a":"changed",".config/other/x":"new"}}"#;

    #[test]
    fn conflict_recovery_and_removal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = MachineStore {
            home: root.path(),
            state: root.path(),
        };
        let a = root.path().join(".config/example/a");
        let b = a.with_file_name("b");
        store.apply(FIRST)?;
        fs::set_permissions(&a, fs::Permissions::from_mode(0o644))?;
        store.apply(FIRST)?;
        assert_eq!(fs::metadata(&a)?.mode() & 0o777, 0o600);

        fs::write(&b, "local")?;
        assert!(store.apply(NEXT).is_err());
        assert_eq!(fs::read(&a)?, b"one");

        fs::write(&b, "two")?;
        atomic_write(&root.path().join("pending-machine.json"), NEXT)?;
        atomic_write(&a, b"changed")?;
        assert_eq!(store.recover()?.files.len(), 1);
        assert!(!b.exists());

        store.apply(EMPTY_MACHINE)?;
        assert!(!a.exists());
        Ok(())
    }

    #[test]
    fn failed_change_rolls_back_cleanly() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let store = MachineStore {
            home: root.path(),
            state: state.path(),
        };
        store.apply(ONE)?;
        let a = root.path().join(".config/example/a");
        let other = root.path().join(".config/other");
        let intent = state.path().join("pending-machine.json");
        fs::create_dir(&other)?;
        fs::set_permissions(&other, fs::Permissions::from_mode(0o500))?;
        assert!(store.apply(TWO).is_err());
        assert_eq!(fs::read(&a)?, b"one");
        assert!(!intent.exists());

        fs::set_permissions(&other, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn refuses_symlinks_and_unowned_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = MachineStore {
            home: root.path(),
            state: root.path(),
        };
        let config = root.path().join(".config");
        fs::create_dir(&config)?;
        symlink(root.path(), config.join("example"))?;
        assert!(store.apply(FIRST).is_err());

        fs::remove_file(config.join("example"))?;
        fs::create_dir(config.join("example"))?;
        fs::write(config.join("example/a"), "one")?;
        assert!(store.apply(FIRST).is_err());
        Ok(())
    }
}

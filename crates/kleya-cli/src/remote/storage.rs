//! Private, atomic state and recoverable machine configuration.
use super::{digest, failure, invalid};
use kleya_core::{
    remote::{RemoteJob, RemoteMachine, FILE_MAX, FRAME_MAX},
    Result,
};
use nix::libc::{O_NOFOLLOW, O_NONBLOCK};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub fn private_dir(dir: &Path) -> Result<()> {
    if let Err(e) = DirBuilder::new().mode(0o700).recursive(true).create(dir) {
        return Err(e.into());
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(failure("expected a private Kleya state directory"));
    }
    Ok(())
}

pub fn read(path: &Path, max: usize) -> Result<Vec<u8>> {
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

pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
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

fn remove(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn optional(path: &Path, max: usize) -> Result<Option<Vec<u8>>> {
    match read(path, max) {
        Ok(data) => Ok(Some(data)),
        Err(kleya_core::Error::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn beneath(root: &Path, relative: &str, create: bool) -> Result<PathBuf> {
    kleya_core::remote::relative(relative)?;
    let mut path = root.to_owned();
    let mut parts = Path::new(relative).components().peekable();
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

pub fn cwd(home: &Path, relative: Option<&str>) -> Result<PathBuf> {
    let path = beneath(home, relative.unwrap_or("."), false)?;
    if !path.is_dir() {
        return Err(invalid("remote working directory is missing"));
    }
    Ok(path)
}

/// Snapshots are read once before the first provisioning side effect.
pub struct JobInput {
    pub document: Vec<u8>,
    pub script: Option<Vec<u8>>,
}

impl JobInput {
    pub fn load(path: &Path) -> Result<Self> {
        let document = read(path, FRAME_MAX)?;
        let job = RemoteJob::parse(&document)?;
        let script = job
            .script
            .as_deref()
            .map(|name| {
                let root = path
                    .parent()
                    .ok_or_else(|| invalid("missing job directory"))?;
                read(&beneath(root, name, false)?, FILE_MAX)
            })
            .transpose()?;
        let input = Self { document, script };
        input.validate()?;
        Ok(input)
    }

    pub fn validate(&self) -> Result<RemoteJob> {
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

/// A single writer holds the service lock. A durable intent contains the complete
/// next revision. After a crash every managed file must match either revision.
pub struct MachineStore<'a> {
    pub home: &'a Path,
    pub state: &'a Path,
}

const EMPTY: &[u8] = br#"{"version":1}"#;
impl MachineStore<'_> {
    fn active(&self) -> Result<Vec<u8>> {
        Ok(optional(&self.state.join("machine.json"), FILE_MAX)?.unwrap_or_else(|| EMPTY.to_vec()))
    }

    pub fn recover(&self) -> Result<RemoteMachine> {
        let intent = self.state.join("pending-machine.json");
        if let Some(next) = optional(&intent, FILE_MAX)? {
            // Roll forward when possible. Otherwise restore the active revision,
            // so an unfinished change can never block later work.
            if self.replace(&next, true).is_err() {
                self.rollback(&next)?;
            }
        }
        RemoteMachine::parse(&self.active()?)
    }

    /// Return every managed file to the active revision and discard the intent.
    fn rollback(&self, next: &[u8]) -> Result<()> {
        let intent = self.state.join("pending-machine.json");
        let old = RemoteMachine::parse(&self.active()?)?;
        // Intents are validated before they are journaled. An unreadable one
        // was never applied.
        let Ok(new) = RemoteMachine::parse(next) else {
            return remove(&intent);
        };
        let paths = old
            .files
            .keys()
            .chain(new.files.keys())
            .collect::<std::collections::BTreeSet<_>>();
        for name in paths {
            let file = beneath(self.home, name, false)?;
            let actual = optional(&file, FILE_MAX)?;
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
                atomic(&beneath(self.home, name, true)?, contents)?;
            } else {
                remove(&file)?;
            }
        }
        remove(&intent)
    }

    pub fn apply(&self, next: &[u8]) -> Result<()> {
        self.recover()?;
        self.replace(next, false)
    }

    fn replace(&self, next: &[u8], recovering: bool) -> Result<()> {
        let current = self.active()?;
        let old = RemoteMachine::parse(&current)?;
        let new = RemoteMachine::parse(next)?;
        cwd(self.home, new.cwd.as_deref())?;
        let mut changes = Vec::new();
        let paths = old
            .files
            .keys()
            .chain(new.files.keys())
            .collect::<std::collections::BTreeSet<_>>();
        for name in paths {
            let file = beneath(self.home, name, false)?;
            let actual = optional(&file, FILE_MAX)?;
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
        if !recovering && changes.is_empty() && digest(next) == digest(&current) {
            return Ok(());
        }
        let intent = self.state.join("pending-machine.json");
        if !recovering {
            atomic(&intent, next)?;
        }
        let write = || -> Result<()> {
            for (name, wanted) in changes {
                let file = beneath(self.home, name, true)?;
                if let Some(contents) = wanted {
                    atomic(&file, contents)?;
                } else {
                    remove(&file)?;
                }
            }
            atomic(&self.state.join("machine.json"), next)
        };
        if let Err(e) = write() {
            // Recovery decides for itself. A fresh change must leave the active
            // revision in place and report the original failure.
            if !recovering {
                let _ = self.rollback(next);
            }
            return Err(e);
        }
        remove(&intent)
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
        atomic(&root.path().join("pending-machine.json"), NEXT)?;
        atomic(&a, b"changed")?;
        assert_eq!(store.recover()?.files.len(), 1);
        assert!(!b.exists());
        store.apply(EMPTY)?;
        assert!(!a.exists());
        Ok(())
    }
    #[test]
    fn failed_change_rolls_back_and_never_blocks_later_work() -> Result<()> {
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
        assert_eq!(store.recover()?.files.len(), 1);
        // A crash left the journal and a partial write behind.
        atomic(&intent, TWO)?;
        atomic(&a, b"changed")?;
        assert_eq!(store.recover()?.files.len(), 1);
        assert_eq!(fs::read(&a)?, b"one");
        assert!(!intent.exists());
        store.apply(EMPTY)?;
        assert!(!a.exists());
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
    #[test]
    fn freezes_script_and_rejects_link() -> Result<()> {
        let root = tempfile::tempdir()?;
        let job = root.path().join("job");
        let script = root.path().join("setup");
        fs::write(&job, br#"{"version":1,"script":"setup"}"#)?;
        fs::write(&script, "true")?;
        let snapshot = JobInput::load(&job)?;
        fs::remove_file(&script)?;
        symlink(&job, &script)?;
        assert!(JobInput::load(&job).is_err());
        assert_eq!(snapshot.script.as_deref(), Some(b"true".as_slice()));
        Ok(())
    }
}

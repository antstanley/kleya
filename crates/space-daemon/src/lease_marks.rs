//! `lease-marks.json`: the newest lease this host has accepted for each workspace, and the newest
//! root of each shared slice.
//!
//! The file lives beside the local store, and stays when that is deleted. Only the
//! daemon that holds `<state_dir>/<space>/lock` writes it; the worker reads it.

use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{LEASE_MARKS_BYTES_MAX, LEASE_MARKS_MAX},
    model::{
        AccessLease, LeaseMark, RootMark, RootMarks, SharedSlice, SpaceId, SpaceName, WorkspaceName,
    },
    ports::{LeaseMarkStore, RootMarkStore},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// File name inside `<state_dir>/<space>/`.
pub(crate) use kleya_ipc::store_place::LEASE_MARKS_FILE;
/// Length of a `<ws_mac>` token in characters.
const WS_MAC_CHARS: usize = 64;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarksDocument {
    version: u32,
    space_id: SpaceId,
    marks: BTreeMap<String, LeaseMark>,
    #[serde(default, skip_serializing_if = "RootMarks::is_empty")]
    roots: RootMarks,
}

/// What the file holds, in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Marks {
    leases: BTreeMap<String, LeaseMark>,
    roots: RootMarks,
}

/// Marks of one Space on this host.
pub struct LeaseMarksFile {
    path: PathBuf,
    space_id: SpaceId,
    keys: SpaceDomainKeys,
    writable: bool,
    marks: Mutex<Marks>,
}

impl LeaseMarksFile {
    /// Load the marks for the daemon, which saves new ones.
    pub fn open(
        state_dir: &Path,
        space: &SpaceName,
        space_id: SpaceId,
        keys: &SpaceDomainKeys,
    ) -> Result<Self> {
        Self::load(state_dir, space, space_id, keys, true)
    }

    /// Load the marks for the worker. Saving does nothing.
    pub fn open_read_only(
        state_dir: &Path,
        space: &SpaceName,
        space_id: SpaceId,
        keys: &SpaceDomainKeys,
    ) -> Result<Self> {
        Self::load(state_dir, space, space_id, keys, false)
    }

    fn load(
        state_dir: &Path,
        space: &SpaceName,
        space_id: SpaceId,
        keys: &SpaceDomainKeys,
        writable: bool,
    ) -> Result<Self> {
        let path = state_dir.join(space.as_str()).join(LEASE_MARKS_FILE);
        let marks = read_marks(&path, space_id)?;
        assert!(marks.leases.len() <= LEASE_MARKS_MAX);
        Ok(Self {
            path,
            space_id,
            keys: keys.clone(),
            writable,
            marks: Mutex::new(marks),
        })
    }

    /// Object keys of every lease this host has a mark for.
    #[must_use]
    pub fn lease_keys(&self) -> Vec<String> {
        let marks = self.lock();
        marks
            .leases
            .keys()
            .map(|mac| format!("leases/ws-{mac}.sealed"))
            .collect()
    }

    /// Take over the marks that `previous` holds in memory and that are newer than the ones in the
    /// file, and save them.
    ///
    /// The file is read again when a Space is attached again. It may have been read before the
    /// last mark was saved, or have been replaced by an older copy since.
    pub fn keep_newer(&self, previous: &Self) -> Result<()> {
        if self.space_id != previous.space_id {
            return Err(SpaceError::Validation {
                reason: "lease marks of another Space cannot be taken over".into(),
            });
        }
        let held = previous.lock().clone();
        let mut current = self.lock();
        let mut marks = current.clone();
        for (mac, mark) in held.leases {
            let old = marks.leases.get(&mac);
            if old.is_none_or(|old| mark.is_newer_than(old)) {
                self.check_room(&marks, &mac)?;
                marks.leases.insert(mac, mark);
            }
        }
        for root in held.roots.named() {
            marks.roots.raise(root.slice, root.mark);
        }
        if marks == *current {
            return Ok(());
        }
        *current = self.write(marks)?;
        Ok(())
    }

    /// Write `marks` to disk and return them. They count in memory only once they are there.
    fn write(&self, marks: Marks) -> Result<Marks> {
        assert!(self.writable && marks.leases.len() <= LEASE_MARKS_MAX);
        let document = MarksDocument {
            version: 1,
            space_id: self.space_id,
            marks: marks.leases,
            roots: marks.roots,
        };
        write_marks(&self.path, &document)?;
        Ok(Marks {
            leases: document.marks,
            roots: document.roots,
        })
    }

    /// The marks of both roots.
    #[must_use]
    pub fn roots(&self) -> RootMarks {
        self.lock().roots
    }

    fn lock(&self) -> MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mac(&self, workspace: &WorkspaceName) -> String {
        self.keys.anonymize_token(workspace.as_str())
    }

    fn check_room(&self, marks: &Marks, mac: &str) -> Result<()> {
        if marks.leases.len() >= LEASE_MARKS_MAX && !marks.leases.contains_key(mac) {
            return Err(SpaceError::Validation {
                reason: format!(
                    "'{}' already remembers {LEASE_MARKS_MAX} workspaces; \
                     another workspace cannot be used on this host",
                    self.path.display()
                ),
            });
        }
        Ok(())
    }
}

impl RootMarkStore for LeaseMarksFile {
    fn root_mark(&self, slice: SharedSlice) -> Result<Option<RootMark>> {
        Ok(self.lock().roots.get(slice))
    }

    fn save_root(&self, slice: SharedSlice, mark: RootMark) -> Result<()> {
        mark.validate()?;
        let mut current = self.lock();
        let mut marks = current.clone();
        if self.writable && marks.roots.raise(slice, mark) {
            *current = self.write(marks)?;
        }
        Ok(())
    }
}

impl LeaseMarkStore for LeaseMarksFile {
    fn mark(&self, workspace: &WorkspaceName) -> Result<Option<LeaseMark>> {
        Ok(self.lock().leases.get(&self.mac(workspace)).copied())
    }

    fn ensure_room(&self, workspace: &WorkspaceName) -> Result<()> {
        self.check_room(&self.lock(), &self.mac(workspace))
    }

    fn save(&self, workspace: &WorkspaceName, mark: LeaseMark) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        let mac = self.mac(workspace);
        let mut current = self.lock();
        if current
            .leases
            .get(&mac)
            .is_some_and(|old| !mark.is_newer_than(old))
        {
            return Ok(());
        }
        self.check_room(&current, &mac)?;
        let mut marks = current.clone();
        marks.leases.insert(mac, mark);
        *current = self.write(marks)?;
        Ok(())
    }
}

/// The marks of this host and the last good leases that the access record keeps.
///
/// Of two marks for one workspace the newer one counts, and this host's if neither is newer.
/// Only the worker uses this, so nothing is ever saved.
pub struct JointMarks {
    host: LeaseMarksFile,
    kept: BTreeMap<WorkspaceName, LeaseMark>,
}

impl JointMarks {
    /// Join the marks of `host` with the `kept` ones.
    #[must_use]
    pub fn new(host: LeaseMarksFile, kept: Vec<AccessLease>) -> Self {
        let kept = kept.into_iter().map(|lease| (lease.workspace, lease.mark));
        Self {
            host,
            kept: kept.collect(),
        }
    }

    /// Object keys of every lease that one of the marks is for.
    #[must_use]
    pub fn lease_keys(&self) -> BTreeSet<String> {
        let kept = self.kept.keys();
        let mut keys: BTreeSet<String> = kept.map(|workspace| self.lease_key(workspace)).collect();
        keys.extend(self.host.lease_keys());
        keys
    }

    /// Object key of the lease of `workspace`.
    #[must_use]
    pub fn lease_key(&self, workspace: &WorkspaceName) -> String {
        s3_keys::workspace_lease(&self.host.keys, workspace)
    }

    /// The marks that the access record keeps.
    #[must_use]
    pub const fn kept(&self) -> &BTreeMap<WorkspaceName, LeaseMark> {
        &self.kept
    }

    /// Marks that this host has for the roots of the shared slices.
    #[must_use]
    pub fn roots(&self) -> RootMarks {
        self.host.roots()
    }

    /// Both marks of `workspace`: this host's and the kept one.
    pub fn both(&self, workspace: &WorkspaceName) -> Result<[Option<LeaseMark>; 2]> {
        Ok([
            self.host.mark(workspace)?,
            self.kept.get(workspace).copied(),
        ])
    }
}

impl RootMarkStore for JointMarks {
    fn root_mark(&self, slice: SharedSlice) -> Result<Option<RootMark>> {
        self.host.root_mark(slice)
    }

    fn save_root(&self, _slice: SharedSlice, _mark: RootMark) -> Result<()> {
        Ok(())
    }
}

impl LeaseMarkStore for JointMarks {
    fn mark(&self, workspace: &WorkspaceName) -> Result<Option<LeaseMark>> {
        let [host, kept] = self.both(workspace)?;
        Ok(newer_mark(kept, host))
    }

    fn ensure_room(&self, _workspace: &WorkspaceName) -> Result<()> {
        Ok(())
    }

    fn save(&self, _workspace: &WorkspaceName, _mark: LeaseMark) -> Result<()> {
        Ok(())
    }
}

/// The newer of two marks, or the `preferred` one if neither is newer.
pub(crate) const fn newer_mark(
    other: Option<LeaseMark>,
    preferred: Option<LeaseMark>,
) -> Option<LeaseMark> {
    match (other, preferred) {
        (Some(other), Some(preferred)) if other.is_newer_than(&preferred) => Some(other),
        (_, Some(preferred)) => Some(preferred),
        (other, None) => other,
    }
}

fn damaged(path: &Path, reason: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("lease marks file '{}' {reason}", path.display()),
    }
}

/// The Space whose marks are in the file at `path`, if there is one. It needs no key.
pub(crate) fn space_of_marks(path: &Path) -> Result<Option<SpaceId>> {
    Ok(read_document(path)?.map(|document| document.space_id))
}

/// Add the marks in the file at `other` to those at `own`: the newer one for each lease and root.
/// The names of workspaces are hashed the same way on every host, so this needs no key.
pub(crate) fn merge_marks(own: &Path, other: &Path) -> Result<()> {
    let Some(theirs) = read_document(other)? else {
        return Ok(());
    };
    let Some(mut document) = read_document(own)? else {
        return write_marks(own, &theirs);
    };
    if document.space_id != theirs.space_id {
        return Err(damaged(other, "belongs to another Space"));
    }
    for (mac, mark) in theirs.marks {
        let old = document.marks.get(&mac);
        if old.is_none_or(|old| mark.is_newer_than(old)) {
            document.marks.insert(mac, mark);
        }
    }
    for root in theirs.roots.named() {
        document.roots.raise(root.slice, root.mark);
    }
    if document.marks.len() > LEASE_MARKS_MAX {
        return Err(damaged(own, "would have too many entries"));
    }
    write_marks(own, &document)
}

/// Read and check the file. A missing file means that this host has no history.
fn read_marks(path: &Path, space_id: SpaceId) -> Result<Marks> {
    let Some(document) = read_document(path)? else {
        return Ok(Marks::default());
    };
    if document.space_id != space_id {
        return Err(damaged(path, "belongs to another Space"));
    }
    Ok(Marks {
        leases: document.marks,
        roots: document.roots,
    })
}

/// The same for the marks of any Space.
fn read_document(path: &Path) -> Result<Option<MarksDocument>> {
    // Without `O_NONBLOCK`, opening a named pipe would wait for a writer.
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(damaged(path, &format!("cannot be opened: {e}"))),
    };
    if !file.metadata()?.is_file() {
        return Err(damaged(path, "is not a regular file"));
    }
    let limit = u64::try_from(LEASE_MARKS_BYTES_MAX + 1).unwrap_or(u64::MAX);
    let mut raw = Vec::new();
    file.take(limit).read_to_end(&mut raw)?;
    if raw.len() > LEASE_MARKS_BYTES_MAX {
        let reason = format!("is larger than {LEASE_MARKS_BYTES_MAX} bytes");
        return Err(damaged(path, &reason));
    }
    let document: MarksDocument =
        serde_json::from_slice(&raw).map_err(|e| damaged(path, &format!("is damaged: {e}")))?;
    if document.version != 1 {
        return Err(damaged(path, "has an unsupported version"));
    }
    if document.marks.len() > LEASE_MARKS_MAX {
        return Err(damaged(path, "has too many entries"));
    }
    for (mac, mark) in &document.marks {
        let hex = mac.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if mac.len() != WS_MAC_CHARS || !hex || mark.validate().is_err() {
            return Err(damaged(path, "is damaged: invalid entry"));
        }
    }
    if document.roots.validate().is_err() {
        return Err(damaged(path, "is damaged: invalid entry"));
    }
    Ok(Some(document))
}

fn write_marks(path: &Path, document: &MarksDocument) -> Result<()> {
    let bytes = serde_json::to_vec(document).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode lease marks: {e}"),
    })?;
    assert!(bytes.len() <= LEASE_MARKS_BYTES_MAX);
    replace_file(path, &bytes)
}

/// Replace the file at `path` atomically and flush it and its directory to disk.
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    assert_ne!(tmp, path);
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        crypto::HybridSigningKeyPair,
        model::{Blake3Digest, KeyId},
    };
    use std::os::unix::fs::PermissionsExt;

    struct Host {
        dir: tempfile::TempDir,
        space: SpaceName,
        space_id: SpaceId,
        keys: SpaceDomainKeys,
    }

    impl Host {
        fn new() -> Self {
            let host = Self {
                dir: tempfile::tempdir().unwrap(),
                space: SpaceName::new("alpha").unwrap(),
                space_id: HybridSigningKeyPair::generate().unwrap().space_id(),
                keys: SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST),
            };
            fs::create_dir(host.dir.path().join("alpha")).unwrap();
            host
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("alpha").join(LEASE_MARKS_FILE)
        }

        fn open(&self) -> Result<LeaseMarksFile> {
            LeaseMarksFile::open(self.dir.path(), &self.space, self.space_id, &self.keys)
        }

        /// Write a file with `count` entries of the largest possible size.
        fn fill(&self, count: usize) {
            let marks = (0..count).map(|n| (format!("{n:064x}"), mark(u64::MAX - 1)));
            let document = MarksDocument {
                version: 1,
                space_id: self.space_id,
                marks: marks.collect(),
                roots: RootMarks::default(),
            };
            fs::write(self.path(), serde_json::to_vec(&document).unwrap()).unwrap();
        }

        fn refusal(&self) -> String {
            match self.open() {
                Err(SpaceError::Validation { reason }) => reason,
                other => panic!("expected a refusal, got {:?}", other.err()),
            }
        }
    }

    fn mark(epoch: u64) -> LeaseMark {
        LeaseMark {
            epoch,
            updated_at: u64::MAX,
            root_snapshot: Blake3Digest::hash(b"snapshot"),
        }
    }

    fn ws(name: &str) -> WorkspaceName {
        WorkspaceName::new(name).unwrap()
    }

    #[test]
    fn marks_survive_a_restart_without_naming_the_workspace() {
        let host = Host::new();
        let marks = host.open().unwrap();
        assert_eq!(marks.mark(&ws("agent-1")).unwrap(), None);
        marks.save(&ws("agent-1"), mark(4)).unwrap();
        marks.save(&ws("agent-1"), mark(3)).unwrap();

        let reopened = host.open().unwrap();
        assert_eq!(reopened.mark(&ws("agent-1")).unwrap(), Some(mark(4)));
        assert_eq!(reopened.lease_keys().len(), 1);
        let text = fs::read_to_string(host.path()).unwrap();
        assert!(!text.contains("agent-1"));
        let mode = fs::metadata(host.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let (dir, id) = (host.dir.path(), host.space_id);
        let worker = LeaseMarksFile::open_read_only(dir, &host.space, id, &host.keys).unwrap();
        worker.save(&ws("agent-1"), mark(9)).unwrap();
        assert_eq!(worker.mark(&ws("agent-1")).unwrap(), Some(mark(4)));
        assert_eq!(fs::read_to_string(host.path()).unwrap(), text);
    }

    #[test]
    fn root_marks_survive_a_restart_and_only_go_up() {
        let host = Host::new();
        let marks = host.open().unwrap();
        let at = |seq| RootMark {
            seq,
            updated_at: 7,
            root_snapshot: Blake3Digest::hash(b"snapshot"),
        };
        let slice = SharedSlice::Coord;
        assert!(marks.roots().is_empty());
        marks.save_root(slice, at(4)).unwrap();
        marks.save_root(slice, at(3)).unwrap();
        assert!(marks.save_root(slice, at(0)).is_err());
        let reopened = host.open().unwrap();
        assert_eq!(reopened.root_mark(slice).unwrap(), Some(at(4)));
        assert_eq!(reopened.root_mark(SharedSlice::UnionCas).unwrap(), None);
        assert_eq!(reopened.lease_keys(), [""; 0]);

        // Marks that were saved since the file was read are taken over with it.
        marks.save_root(SharedSlice::UnionCas, at(9)).unwrap();
        reopened.keep_newer(&marks).unwrap();
        assert_eq!(reopened.roots(), marks.roots());

        let (dir, id) = (host.dir.path(), host.space_id);
        let worker = LeaseMarksFile::open_read_only(dir, &host.space, id, &host.keys).unwrap();
        worker.save_root(slice, at(5)).unwrap();
        assert_eq!(worker.root_mark(slice).unwrap(), Some(at(4)));

        let text = fs::read_to_string(host.path()).unwrap();
        fs::write(host.path(), text.replace("\"seq\":4", "\"seq\":0")).unwrap();
        assert!(host.refusal().contains("invalid entry"));
    }

    #[test]
    fn the_file_holds_4096_workspaces_and_refuses_the_next() {
        let host = Host::new();
        host.fill(LEASE_MARKS_MAX - 2);
        let marks = host.open().unwrap();
        for (name, accepted) in [("at-4095", true), ("at-4096", true), ("at-4097", false)] {
            assert_eq!(marks.ensure_room(&ws(name)).is_ok(), accepted, "{name}");
            assert_eq!(marks.save(&ws(name), mark(1)).is_ok(), accepted, "{name}");
        }
        // Workspaces that are already remembered still move on.
        marks.save(&ws("at-4096"), mark(2)).unwrap();
        let reopened = host.open().unwrap();
        assert_eq!(reopened.mark(&ws("at-4096")).unwrap(), Some(mark(2)));
        assert_eq!(reopened.mark(&ws("at-4097")).unwrap(), None);
        host.fill(LEASE_MARKS_MAX + 1);
        assert!(host.refusal().contains("too many entries"));
    }

    #[test]
    fn the_file_may_have_1048576_bytes_and_no_more() {
        let host = Host::new();
        host.fill(1);
        let mut raw = fs::read(host.path()).unwrap();
        raw.resize(LEASE_MARKS_BYTES_MAX, b' ');
        fs::write(host.path(), &raw).unwrap();
        assert_eq!(host.open().unwrap().lease_keys().len(), 1);
        raw.push(b' ');
        fs::write(host.path(), &raw).unwrap();
        assert!(host.refusal().contains("is larger than 1048576 bytes"));
    }

    #[test]
    fn a_damaged_or_foreign_file_is_refused_by_name() {
        let host = Host::new();
        host.fill(1);
        let good = fs::read_to_string(host.path()).unwrap();
        let other_space = HybridSigningKeyPair::generate().unwrap().space_id();
        let mac = format!("{:064x}", 0);
        for bad in [
            String::new(),
            good[..good.len() - 1].to_owned(),
            good.replace("\"version\":1", "\"version\":2"),
            good.replace("\"version\":1", "\"version\":1,\"extra\":1"),
            good.replace(&host.space_id.to_string(), &other_space.to_string()),
            good.replace(&mac, &mac[1..]),
            good.replace(&mac, &mac.replacen('0', "A", 1)),
            good.replace(&(u64::MAX - 1).to_string(), "0"),
        ] {
            assert_ne!(bad, good);
            fs::write(host.path(), &bad).unwrap();
            let named = host.path().display().to_string();
            assert!(host.refusal().contains(&named), "{bad}");
        }
        fs::remove_file(host.path()).unwrap();
        std::os::unix::fs::symlink("/dev/null", host.path()).unwrap();
        assert!(host.refusal().contains("cannot be opened"));
        fs::remove_file(host.path()).unwrap();
        nix::unistd::mkfifo(&host.path(), nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(host.refusal().contains("is not a regular file"));
    }

    #[test]
    fn marks_in_memory_outlive_an_older_file() {
        let host = Host::new();
        let marks = host.open().unwrap();
        marks.save(&ws("moved-on"), mark(1)).unwrap();
        let older = fs::read(host.path()).unwrap();
        marks.save(&ws("moved-on"), mark(2)).unwrap();
        marks.save(&ws("created"), mark(1)).unwrap();
        fs::write(host.path(), older).unwrap();

        let reread = host.open().unwrap();
        assert_eq!(reread.mark(&ws("moved-on")).unwrap(), Some(mark(1)));
        reread.keep_newer(&marks).unwrap();
        for marks in [reread, host.open().unwrap()] {
            assert_eq!(marks.mark(&ws("moved-on")).unwrap(), Some(mark(2)));
            assert_eq!(marks.mark(&ws("created")).unwrap(), Some(mark(1)));
        }

        // Older marks in memory change nothing, not even the file.
        let current = host.open().unwrap();
        fs::remove_file(host.path()).unwrap();
        current.keep_newer(&marks).unwrap();
        assert!(!host.path().exists());
    }

    #[test]
    fn a_failed_save_is_reported_and_not_remembered() {
        let host = Host::new();
        let marks = host.open().unwrap();
        marks.save(&ws("agent-1"), mark(1)).unwrap();
        fs::remove_dir_all(host.dir.path().join("alpha")).unwrap();
        assert!(marks.save(&ws("agent-1"), mark(2)).is_err());
        assert_eq!(marks.mark(&ws("agent-1")).unwrap(), Some(mark(1)));
    }
}

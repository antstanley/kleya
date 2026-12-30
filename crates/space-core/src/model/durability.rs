//! What of a Space is stored in the bucket, and what exists on one host only.

use crate::{
    crypto::random_bytes,
    error::{Result, SpaceError},
    format::Outdated,
    limits::{AEAD_SALT_BYTES, LOCAL_STORE_RECORD_BYTES_MAX},
    model::{SpaceId, SpaceName, WorkspaceName},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

/// Directory of the local store inside `<state_dir>/<space>/`.
pub const LOCAL_STORE_DIR: &str = "store";
/// File of the [`LocalStoreRecord`] inside the local store.
pub const LOCAL_STORE_RECORD_FILE: &str = "store.json";

/// Part of a Space that can be read only on the host that wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnpublishedArea {
    /// `repo/`: Git and Jujutsu objects, refs and operations.
    Repo,
    /// `artifacts/`.
    Artifacts,
    /// `shared/`.
    Shared,
    /// `ws/.quarantine/`: edits of fenced workspaces. The bucket has them too, but files that a
    /// workspace keeps on its host are only here, and they stay until the user deletes them.
    Quarantine,
}

impl UnpublishedArea {
    /// Directory of the area at the top of the mount, as users see it.
    #[must_use]
    pub const fn dir(self) -> &'static str {
        match self {
            Self::Repo => "repo/",
            Self::Artifacts => "artifacts/",
            Self::Shared => "shared/",
            Self::Quarantine => "ws/.quarantine/",
        }
    }
}

/// Where the edits of a workspace are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceFlushState {
    /// Every edit is in a confirmed snapshot.
    Clean,
    /// There are edits that no confirmed snapshot contains.
    Pending,
    /// A flush is storing them.
    Flushing,
    /// The last flush failed, or the disk of the local store has. The edits are kept.
    Failing,
    /// The workspace is read-only, because its lease could not be checked for as long as `strict`
    /// allows. A successful check ends that. There may be edits.
    Paused,
    /// Another host has taken the workspace. Its former edits here are quarantined.
    Fenced,
    /// The edits wait for a grant.
    Suspended,
}

impl std::fmt::Display for WorkspaceFlushState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Clean => "clean",
            Self::Pending => "pending",
            Self::Flushing => "flushing",
            Self::Failing => "failing",
            Self::Paused => "paused",
            Self::Fenced => "fenced",
            Self::Suspended => "suspended",
        })
    }
}

/// Whether programs may go on in a workspace on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceLeaseState {
    /// This host holds it.
    Held,
    /// This host holds it, but could not check the lease for too long. It is read-only until a
    /// check succeeds.
    Paused,
    /// Another host has taken it. This lasts until it is attached here again.
    Fenced,
    /// It is not attached here, or its Space is not.
    Absent,
}

/// What of one workspace is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDurability {
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Where its edits are.
    pub state: WorkspaceFlushState,
    /// Files whose content is in no confirmed snapshot. Deletions, renames and changed metadata
    /// do not count, so this can be `0` although edits are waiting.
    pub unflushed_files: u64,
    /// Total size of those files.
    pub unflushed_bytes: u64,
    /// Time of the last confirmed flush by this host, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_flush_at: Option<u64>,
    /// Why the last flush failed, unless one has succeeded since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl WorkspaceDurability {
    /// Whether edits of the workspace may exist on this host only.
    #[must_use]
    pub const fn has_unflushed_edits(&self) -> bool {
        match self.state {
            WorkspaceFlushState::Clean | WorkspaceFlushState::Fenced => false,
            WorkspaceFlushState::Pending
            | WorkspaceFlushState::Flushing
            | WorkspaceFlushState::Failing
            | WorkspaceFlushState::Paused
            | WorkspaceFlushState::Suspended => true,
        }
    }
}

/// Whether what this host has changed in the shared areas is stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedPublicationState {
    /// Everything that this host can publish is stored.
    #[default]
    Clean,
    /// There are changes that are not stored yet.
    Pending,
    /// They are being stored.
    Publishing,
    /// The last attempt to store them failed.
    Failing,
    /// This host has nothing to store, but it cannot show branches of others, because commits of
    /// them are missing here.
    Incomplete,
    /// The Space has a newer format than this host knows. Nothing is published or applied.
    Outdated,
}

impl std::fmt::Display for SharedPublicationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Clean => "clean",
            Self::Pending => "pending",
            Self::Publishing => "publishing",
            Self::Failing => "failing",
            Self::Incomplete => "incomplete",
            Self::Outdated => "outdated",
        })
    }
}

/// How other hosts see what this one changes in the shared areas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedPublicationScope {
    /// Below the name of the workspace whose snapshots have it.
    #[default]
    Contribution,
    /// Where this host has them, because its grant is not limited to workspaces.
    Shared,
}

/// What is known about the shared areas on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedPublicationStatus {
    /// Where the changes of this host are.
    pub state: SharedPublicationState,
    /// How other hosts see them.
    pub scope: SharedPublicationScope,
    /// When this host last stored its changes, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_published_at: Option<u64>,
    /// When this host last looked for changes of others and had applied them, with the commits of
    /// every branch. On a host with a mount that may only contribute, the time since when both the
    /// shared data and the contributions of others are complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_at: Option<u64>,
    /// Why something is not stored, or a change of another host not applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Copies of branches that came with a workspace, and of which this host had another value.
    pub diverged_refs: Vec<String>,
    /// Copies of files that came with a workspace, and of which this host had another version.
    pub conflict_paths: Vec<String>,
    /// Refs, settings and other parts of the repository that stay on this host, and paths of files
    /// in `artifacts/` that were not renamed into place.
    pub unpublished: Vec<String>,
}

impl SharedPublicationStatus {
    /// Whether changes exist on this host only that it is about to store, or that it stores once
    /// Kleya is updated here.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        match self.state {
            SharedPublicationState::Clean | SharedPublicationState::Incomplete => false,
            SharedPublicationState::Pending
            | SharedPublicationState::Publishing
            | SharedPublicationState::Failing => true,
            // The message is all that says it.
            SharedPublicationState::Outdated => self
                .last_error
                .as_deref()
                .is_some_and(Outdated::says_that_changes_wait),
        }
    }

    fn is_valid(&self) -> bool {
        let is_list = |names: &Vec<String>| {
            let distinct: std::collections::BTreeSet<&String> = names.iter().collect();
            distinct.len() == names.len() && !names.iter().any(String::is_empty)
        };
        self.last_error.as_deref() != Some("")
            && [&self.diverged_refs, &self.conflict_paths, &self.unpublished]
                .into_iter()
                .all(is_list)
    }
}

/// What of a Space exists on this host only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurabilityStatus {
    /// The workspaces that this host holds, or held until it was fenced.
    pub workspaces: Vec<WorkspaceDurability>,
    /// Areas that clients have written to, and that are not published. Each is listed once.
    pub unpublished_areas: Vec<UnpublishedArea>,
    /// What has become of changes in the shared areas.
    pub shared: SharedPublicationStatus,
}

impl DurabilityStatus {
    /// Workspaces with edits that exist on this host only.
    pub fn unflushed(&self) -> impl Iterator<Item = &WorkspaceDurability> {
        self.workspaces.iter().filter(|ws| ws.has_unflushed_edits())
    }

    /// Check what the types do not say.
    pub fn validate(&self) -> Result<()> {
        let mut areas = self.unpublished_areas.clone();
        areas.sort_unstable();
        areas.dedup();
        let no_error = |ws: &WorkspaceDurability| ws.last_error.as_deref() == Some("");
        if areas.len() != self.unpublished_areas.len()
            || self.workspaces.iter().any(no_error)
            || !self.shared.is_valid()
        {
            return Err(SpaceError::Validation {
                reason: "durability lists something twice or has an empty text".into(),
            });
        }
        Ok(())
    }
}

/// `store.json`: what can be known of a local store without its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalStoreRecord {
    /// Version of the store's layout (`1`).
    pub version: u32,
    /// The Space that the store belongs to.
    pub space_id: SpaceId,
    /// Base64 of the random 32-byte salt from which `k_local` is derived. It is not secret.
    pub local_disk_salt_b64: String,
    /// Whether every workspace edit and commit attestation in the store is in the bucket too, and
    /// no edit is in quarantine. It is true only while the store is closed or locked.
    pub flushed: bool,
}

/// The one field that every version of the record has. Another version may have other fields.
#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

impl LocalStoreRecord {
    /// Version of the layout that this program writes and reads.
    pub const VERSION: u32 = 1;

    /// Record of a store that is about to be created, with a salt of its own.
    pub fn new(space_id: SpaceId) -> Result<Self> {
        let salt: [u8; AEAD_SALT_BYTES] = random_bytes()?;
        Ok(Self {
            version: Self::VERSION,
            space_id,
            local_disk_salt_b64: B64.encode(salt),
            flushed: false,
        })
    }

    /// The decoded salt.
    pub fn salt(&self) -> Result<[u8; AEAD_SALT_BYTES]> {
        let salt = B64.decode(&self.local_disk_salt_b64).ok();
        let salt = salt.and_then(|salt| <[u8; AEAD_SALT_BYTES]>::try_from(salt).ok());
        salt.ok_or_else(|| SpaceError::Validation {
            reason: format!("local_disk_salt_b64 must decode to {AEAD_SALT_BYTES} bytes"),
        })
    }

    /// Path of the local store of `space` below the base directory for Space state.
    #[must_use]
    pub fn store_dir(state_dir: &Path, space: &SpaceName) -> PathBuf {
        state_dir.join(space.as_str()).join(LOCAL_STORE_DIR)
    }

    /// Read the record of the store at `store_dir`. `None` means that there is no store: a
    /// directory without the record is left over from an interrupted creation or deletion.
    pub fn read(store_dir: &Path) -> Result<Option<Self>> {
        let path = store_dir.join(LOCAL_STORE_RECORD_FILE);
        let unusable = |why: &str| SpaceError::Validation {
            reason: format!(
                "the local store at '{}' cannot be used: {why}",
                store_dir.display()
            ),
        };
        // Whatever else is in its place is not read, and opening it must not block.
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unusable(&format!("{LOCAL_STORE_RECORD_FILE}: {e}"))),
            Ok(meta) if !meta.is_file() => {
                return Err(unusable("store.json is not a regular file"));
            }
            Ok(_) => {}
        }
        let mut raw = Vec::new();
        let limit = u64::try_from(LOCAL_STORE_RECORD_BYTES_MAX + 1).unwrap_or(u64::MAX);
        let file = OpenOptions::new().read(true).open(&path)?;
        file.take(limit).read_to_end(&mut raw)?;
        if raw.len() > LOCAL_STORE_RECORD_BYTES_MAX {
            return Err(unusable("store.json is too large"));
        }
        let versioned: Versioned =
            serde_json::from_slice(&raw).map_err(|_| unusable("store.json is damaged"))?;
        if versioned.version != Self::VERSION {
            let why = format!(
                "it has version {}, not {}",
                versioned.version,
                Self::VERSION
            );
            return Err(unusable(&why));
        }
        let record: Self =
            serde_json::from_slice(&raw).map_err(|_| unusable("store.json is damaged"))?;
        record.salt().map_err(|_| unusable("its salt is damaged"))?;
        Ok(Some(record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::HybridSigningKeyPair;

    fn record() -> LocalStoreRecord {
        LocalStoreRecord::new(HybridSigningKeyPair::generate().unwrap().space_id()).unwrap()
    }

    fn read_as(content: &[u8]) -> Result<Option<LocalStoreRecord>> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOCAL_STORE_RECORD_FILE), content).unwrap();
        LocalStoreRecord::read(dir.path())
    }

    #[test]
    fn states_and_areas_are_shown_as_they_are_sent() {
        for state in [
            WorkspaceFlushState::Clean,
            WorkspaceFlushState::Pending,
            WorkspaceFlushState::Flushing,
            WorkspaceFlushState::Failing,
            WorkspaceFlushState::Fenced,
            WorkspaceFlushState::Suspended,
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), state.to_string());
        }
        for (area, name) in [
            (UnpublishedArea::Repo, "repo"),
            (UnpublishedArea::Artifacts, "artifacts"),
            (UnpublishedArea::Shared, "shared"),
        ] {
            assert_eq!(serde_json::to_value(area).unwrap(), name);
            assert_eq!(area.dir(), format!("{name}/"));
        }
        let quarantine = UnpublishedArea::Quarantine;
        assert_eq!(serde_json::to_value(quarantine).unwrap(), "quarantine");
        assert_eq!(quarantine.dir(), "ws/.quarantine/");
    }

    #[test]
    fn an_outdated_host_waits_only_with_changes_of_its_own() {
        use SharedPublicationState::{Clean, Failing, Incomplete, Outdated as Old, Pending};
        let status = |state, last_error: Option<String>| SharedPublicationStatus {
            state,
            last_error,
            ..SharedPublicationStatus::default()
        };
        let outdated = |changes_wait| Outdated {
            space: SpaceName::new("work").unwrap(),
            format: 3,
            known: 2,
            changes_wait,
        };
        let said = |changes_wait| Some(outdated(changes_wait).to_string());
        assert!(status(Old, said(true)).is_pending());
        assert!(!status(Old, said(false)).is_pending());
        assert!(!status(Old, None).is_pending());
        // The text counts for this state only.
        assert!(!status(Clean, said(true)).is_pending());
        assert!(!status(Incomplete, said(true)).is_pending());
        assert!(status(Pending, None).is_pending() && status(Failing, None).is_pending());
        assert_eq!(serde_json::to_value(Old).unwrap(), "outdated");
        assert_eq!(Old.to_string(), "outdated");
    }

    #[test]
    fn every_store_has_its_own_salt() {
        let (first, second) = (record(), record());
        assert_ne!(first.salt().unwrap(), second.salt().unwrap());
        assert_eq!(first.local_disk_salt_b64.len(), 44);
        let read = read_as(&serde_json::to_vec(&first).unwrap()).unwrap();
        assert_eq!(read, Some(first));
    }

    #[test]
    fn a_directory_without_a_record_is_no_store() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(LocalStoreRecord::read(dir.path()).unwrap(), None);
        let absent = dir.path().join("absent");
        assert_eq!(LocalStoreRecord::read(&absent).unwrap(), None);
        // Not if that cannot be found out.
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(LocalStoreRecord::read(&file).is_err());
    }

    #[test]
    fn a_record_that_cannot_be_used_is_refused_and_named() {
        let good = serde_json::to_value(record()).unwrap();
        let with = |key: &str, value: serde_json::Value| {
            let mut changed = good.clone();
            changed[key] = value;
            serde_json::to_vec(&changed).unwrap()
        };
        let mut largest = serde_json::to_vec(&good).unwrap();
        largest.resize(LOCAL_STORE_RECORD_BYTES_MAX, b' ');
        assert!(read_as(&largest).unwrap().is_some());
        largest.push(b' ');
        for (content, why) in [
            (largest, "too large"),
            (b"{".to_vec(), "damaged"),
            (with("version", 2.into()), "version 2, not 1"),
            (
                with("local_disk_salt_b64", "AAAA".into()),
                "salt is damaged",
            ),
            (with("flushed", "yes".into()), "damaged"),
            (with("another", 1.into()), "damaged"),
        ] {
            let refused = read_as(&content).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
            assert!(refused.contains("local store at '/"), "{refused}");
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(LOCAL_STORE_RECORD_FILE)).unwrap();
        assert!(LocalStoreRecord::read(dir.path()).is_err());
    }

    #[test]
    fn only_some_states_mean_that_edits_are_here_alone() {
        use WorkspaceFlushState::{Clean, Failing, Fenced, Flushing, Paused, Pending, Suspended};
        let status = |state| WorkspaceDurability {
            workspace: WorkspaceName::new("main").unwrap(),
            state,
            unflushed_files: 0,
            unflushed_bytes: 0,
            last_flush_at: None,
            last_error: None,
        };
        for state in [Clean, Fenced] {
            assert!(!status(state).has_unflushed_edits(), "{state}");
        }
        for state in [Pending, Flushing, Failing, Paused, Suspended] {
            assert!(status(state).has_unflushed_edits(), "{state}");
        }
    }

    #[test]
    fn an_area_is_listed_once_and_an_error_is_not_empty() {
        let mut status = DurabilityStatus {
            workspaces: Vec::new(),
            unpublished_areas: vec![UnpublishedArea::Repo, UnpublishedArea::Shared],
            shared: SharedPublicationStatus::default(),
        };
        status.validate().unwrap();
        status.shared.unpublished = vec!["refs/stash".into(), "refs/tags/v1".into()];
        status.shared.last_error = Some("offline".into());
        status.validate().unwrap();
        let mut twice = status.clone();
        twice.unpublished_areas.push(UnpublishedArea::Repo);
        assert!(twice.validate().is_err());
        for name in ["refs/stash", ""] {
            let mut bad = status.clone();
            bad.shared.unpublished.push(name.into());
            assert!(bad.validate().is_err(), "{name:?}");
        }
        status.shared.last_error = Some(String::new());
        assert!(status.validate().is_err());
    }

    #[test]
    fn only_some_states_have_something_to_store() {
        use SharedPublicationState::{Clean, Failing, Incomplete, Pending, Publishing};
        for (state, is_pending) in [
            (Clean, false),
            (Incomplete, false),
            (Pending, true),
            (Publishing, true),
            (Failing, true),
        ] {
            let shared = SharedPublicationStatus {
                state,
                ..Default::default()
            };
            assert_eq!(shared.is_pending(), is_pending, "{state}");
            // People and programs read the same names.
            let name = serde_json::to_value(state).unwrap();
            assert_eq!(name, state.to_string());
        }
    }
}

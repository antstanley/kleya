//! Creating, opening, closing and deleting the one local store of a Space on this host.
//!
//! | In `<state_dir>/<space>/store/` | Meaning |
//! |---|---|
//! | no `store.json` | No store. Anything else there was left by an interrupted creation or deletion |
//! | `store.json` without a database | A damaged store, because the database is stored first |
//! | both, `flushed` is false | Edits or commit attestations may exist here only |
//! | both, `flushed` is true | Every edit and commit attestation is in the bucket too |

use crate::{lease_marks::replace_file, publication::scope};
use kleya_ipc::ensure_private_dir;
use space_core::{
    crypto::SpaceDomainKeys,
    model::{
        CacheStatus, LocalStoreRecord, SpaceId, SpaceName, UnpublishedArea, LOCAL_STORE_RECORD_FILE,
    },
    Result, SpaceError,
};
use space_nfs::{crash_point, EncryptedLocalStore};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::warn;

/// Where the local store of a Space is, whether or not there is one.
#[derive(Debug, Clone)]
pub(crate) struct StoreDir {
    path: PathBuf,
}

/// The open or locked local store of a Space.
#[derive(Clone)]
pub(crate) struct LocalStore {
    dir: StoreDir,
    record: LocalStoreRecord,
    store: Arc<EncryptedLocalStore>,
}

/// A store that was just opened.
pub(crate) struct OpenedStore {
    /// The store. Nothing in it may be changed before [`LocalStore::begin_use`].
    pub local: LocalStore,
    /// Whether it did not exist before.
    pub is_new: bool,
}

impl StoreDir {
    /// The place for the local store of `space` below `state_dir`.
    #[must_use]
    pub(crate) fn new(state_dir: &Path, space: &SpaceName) -> Self {
        Self {
            path: LocalStoreRecord::store_dir(state_dir, space),
        }
    }

    /// Path of the directory.
    #[must_use]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// What is known of the store without its key, or `None` if there is no store. Fails, and
    /// names the path, if there is one that this program cannot use.
    pub(crate) fn record(&self) -> Result<Option<LocalStoreRecord>> {
        LocalStoreRecord::read(&self.path)
    }

    /// Whether there is a store, also one that cannot be used.
    #[must_use]
    pub(crate) fn has_store(&self) -> bool {
        !matches!(self.record(), Ok(None))
    }

    /// Fail, and name the path, if there is a store that cannot belong to `space_id`.
    pub(crate) fn check_space(&self, space_id: &SpaceId) -> Result<()> {
        match self.record()? {
            Some(record) if record.space_id != *space_id => {
                Err(self.unusable("it belongs to another Space with the same name"))
            }
            _ => Ok(()),
        }
    }

    /// Open the store of `space_id`, or create one if there is none.
    pub(crate) fn open(
        &self,
        space_id: SpaceId,
        keys: &SpaceDomainKeys,
        cache_max_bytes: u64,
    ) -> Result<OpenedStore> {
        self.check_space(&space_id)?;
        let existing = self.record()?;
        let is_new = existing.is_none();
        let record = existing.map_or_else(|| self.prepare(space_id), Ok)?;
        if !is_new && !EncryptedLocalStore::exists(&self.path)? {
            return Err(self.unusable("its database is missing"));
        }
        let k_local = keys.derive_local_key(&record.salt()?);
        let store = EncryptedLocalStore::open(&self.path, *k_local, cache_max_bytes);
        let store = store.map_err(|err| match err {
            SpaceError::Unauthorized { .. } => {
                self.unusable("its content does not belong to the key of this Space")
            }
            other if is_new => other,
            other => self.unusable(&other.to_string()),
        })?;
        assert_eq!(record.space_id, space_id);
        if is_new {
            // Last, because programs without the key take whatever has a record for a store.
            self.write(&record)?;
        }
        let local = LocalStore {
            dir: self.clone(),
            record,
            store: Arc::new(store),
        };
        Ok(OpenedStore { local, is_new })
    }

    /// Clear what an interrupted creation or deletion has left, and make the record of a new
    /// store.
    fn prepare(&self, space_id: SpaceId) -> Result<LocalStoreRecord> {
        self.delete()?;
        ensure_private_dir(&self.path)
            .map_err(|err| SpaceError::Io(io::Error::other(err.to_string())))?;
        sync_names_of(&self.path)?;
        crash_point();
        LocalStoreRecord::new(space_id)
    }

    fn write(&self, record: &LocalStoreRecord) -> Result<()> {
        let bytes = serde_json::to_vec(record).map_err(|err| SpaceError::Serialization {
            reason: format!("failed to encode {LOCAL_STORE_RECORD_FILE}: {err}"),
        })?;
        replace_file(&self.path.join(LOCAL_STORE_RECORD_FILE), &bytes)?;
        crash_point();
        Ok(())
    }

    /// Delete the store and everything in it. The record goes first, so that a crash cannot
    /// leave a part that looks like a store.
    pub(crate) fn delete(&self) -> Result<()> {
        match fs::remove_file(self.path.join(LOCAL_STORE_RECORD_FILE)) {
            Ok(()) => File::open(&self.path)?.sync_all()?,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        crash_point();
        match fs::remove_dir_all(&self.path) {
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        crash_point();
        assert!(!self.has_store());
        Ok(())
    }

    /// Why the store stays untouched.
    pub(crate) fn unusable(&self, why: &str) -> SpaceError {
        SpaceError::Validation {
            reason: format!(
                "the local store at '{}' cannot be used: {why}; it is left as it is, and \
                 `kleya space unmount --discard` deletes it",
                self.path.display()
            ),
        }
    }
}

/// Directories above a store that belong to this program: that of the Space, and that of all.
const OWN_DIRS: usize = 2;

/// Make a directory survive a power failure with its name. The ones above it may be as new, also
/// from an earlier run, up to one that this user has not made and need not be able to read.
fn sync_names_of(path: &Path) -> Result<()> {
    assert!(path.file_name().is_some());
    for (above, dir) in path.ancestors().skip(1).enumerate() {
        match File::open(dir).and_then(|dir| dir.sync_all()) {
            Err(_) if above >= OWN_DIRS => break,
            synced => synced?,
        }
    }
    Ok(())
}

impl LocalStore {
    /// Its database, extents and cache.
    #[must_use]
    pub(crate) const fn store(&self) -> &Arc<EncryptedLocalStore> {
        &self.store
    }

    /// Size and history of its cache, also while it is locked.
    pub(crate) fn cache_status(&self) -> CacheStatus {
        let stats = self.store.cache_stats();
        CacheStatus {
            used_bytes: stats.used_bytes,
            limit_bytes: stats.limit_bytes,
            evicted_chunks: stats.evicted_chunks,
            uncached_chunks: stats.uncached_chunks,
        }
    }

    /// Accept the keys of a new grant for a store that was locked.
    pub(crate) fn unlock(&self, keys: &SpaceDomainKeys) -> Result<()> {
        let k_local = keys.derive_local_key(&self.record.salt()?);
        self.store.unlock(k_local)
    }

    /// Note durably that the store may get edits that are nowhere else. Comes before the first
    /// of them.
    pub(crate) fn begin_use(&self) -> Result<()> {
        assert!(!self.store.is_locked());
        self.set_flushed(false)
    }

    /// Lock the store, and then note whether everything in it is in the bucket too. Nothing
    /// serves the store any more, so nothing changes in between.
    ///
    /// The store is locked in any case. If this fails, the note stays that edits may be here
    /// only.
    pub(crate) fn seal(&self) -> Result<()> {
        if self.store.is_locked() {
            return Ok(());
        }
        // The record must not be ahead of the store that it speaks about.
        let is_flushed = self.store.sync().and_then(|()| self.is_flushed());
        self.store.lock();
        crash_point();
        self.set_flushed(is_flushed?)
    }

    /// Whether every edit and commit attestation in the open store is in the bucket too, and none
    /// is in quarantine, from where only this store can show it.
    fn is_flushed(&self) -> Result<bool> {
        let edits = self.store.edits()?;
        let has_edits = edits.unflushed().next().is_some()
            || edits.unpublished().contains(&UnpublishedArea::Quarantine);
        // What a workspace contributes is asked for with its leases.
        let has_shared = scope(&self.store)? == Some(true)
            && (edits.has_unpublished_changes() || edits.operations_wait());
        Ok(!has_edits && !has_shared && self.store.journal_keys()?.is_empty())
    }

    fn set_flushed(&self, flushed: bool) -> Result<()> {
        let record = LocalStoreRecord {
            flushed,
            ..self.record.clone()
        };
        self.dir.write(&record)
    }

    /// Note that something of what the locked store speaks of may be on this host only.
    pub(crate) fn note_unflushed(&self) {
        assert!(self.store.is_locked());
        if let Err(err) = self.set_flushed(false) {
            warn!(error = %err, "the record of the local store says that everything is flushed");
        }
    }

    /// Keep the locked store, without the chunk cache.
    pub(crate) fn retain(&self) {
        if let Err(err) = self.store.close_cache() {
            warn!(error = %err, "cached chunks stay in the retained local store");
        }
    }

    /// Delete the locked store and everything in it.
    pub(crate) fn delete(&self) -> Result<()> {
        // The cache writes files of its own accord, which could make this fail.
        self.retain();
        self.dir.delete()
    }
}

#[cfg(test)]
mod tests;

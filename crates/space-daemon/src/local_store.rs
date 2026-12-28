//! Creating, opening, closing and deleting the one local store of a Space on this host.
//!
//! [`settle`] decides where it is. Whoever uses it asks for the place each time, because a chosen
//! one can be on a disk that is unplugged.
//!
//! | In the directory `store/` of its place | Meaning |
//! |---|---|
//! | no `store.json` | No store. The rest is what an interrupted creation or deletion has left |
//! | `store.json` without a database | A damaged store, because the database is stored first |
//! | both, `flushed` is false | Edits or commit attestations may exist here only |
//! | both, `flushed` is true | Every edit and commit attestation is in the bucket too |

use crate::{
    lease_marks::{replace_file, space_of_marks, LEASE_MARKS_FILE},
    publication::scope,
};
use kleya_core::Blake3Digest as PlaceId;
use kleya_ipc::{
    ensure_private_dir,
    store_place::{
        counting_place, store_in, ChosenPlace, StoreLocation, StorePlace, StorePlaceMarker,
        STORE_LOCATION_FILE, STORE_PLACE_FILE,
    },
};
use nix::fcntl::Flock;
use space_core::{
    crypto::{random_bytes, SpaceDomainKeys},
    model::{
        CacheStatus, LocalStoreRecord, SpaceId, SpaceName, UnpublishedArea, LOCAL_STORE_RECORD_FILE,
    },
    Result, SpaceError,
};
use space_nfs::{crash_point, full_disk_point, EncryptedLocalStore};
use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use tracing::warn;

mod leftover;
mod settle;
mod takeover;
mod target;
mod transfer;
pub(crate) mod volume;

use leftover::text_of;
pub(crate) use settle::{Setting, Settled, Wish};
pub(crate) use transfer::{stopped, Progress, Stop};

/// Lock in the state directory of a Space, and in the place of an earlier version.
pub(crate) const LOCK_FILE: &str = "lock";

/// A place of an earlier version, and its lock.
type HeldPlace = (PathBuf, Flock<File>);

/// Where the local store of a Space is, whether or not there is one.
#[derive(Debug, Clone)]
pub(crate) struct StoreDir {
    state_dir: PathBuf,
    space: SpaceName,
    /// The lock of a place that an earlier version has used, and that place.
    held: Arc<Mutex<Option<HeldPlace>>>,
}

/// The open or locked local store of a Space.
#[derive(Clone)]
pub(crate) struct LocalStore {
    dir: StoreDir,
    /// The directory that was opened. It stays the same for as long as the store is open.
    path: PathBuf,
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
    /// The local store of `space`, whose state is below `state_dir`.
    #[must_use]
    pub(crate) fn new(state_dir: &Path, space: &SpaceName) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            space: space.clone(),
            held: Arc::default(),
        }
    }

    pub(super) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn space(&self) -> &str {
        self.space.as_str()
    }

    fn default_place(&self) -> PathBuf {
        self.state_dir.join(self.space())
    }

    fn path_of(&self, place: &StorePlace) -> PathBuf {
        place.path(&self.state_dir, self.space())
    }

    /// The place that counts, for messages. It may be missing.
    #[must_use]
    pub(crate) fn place(&self) -> PathBuf {
        let counts = counting_place(&self.state_dir, self.space());
        self.path_of(&counts.unwrap_or(StorePlace::DEFAULT))
    }

    /// The same without symbolic links. A chosen place never has any on its path.
    pub(crate) fn resolved_place(&self) -> PathBuf {
        let place = self.place();
        if place != self.default_place() {
            return place;
        }
        fs::canonicalize(&place).unwrap_or(place)
    }

    /// Whether the store, or what this host records about it, is in `dir`, a path without
    /// symbolic links.
    pub(crate) fn is_below(&self, dir: &Path) -> bool {
        let own = self.default_place();
        let own = fs::canonicalize(&own).unwrap_or(own);
        own.starts_with(dir) || self.resolved_place().starts_with(dir)
    }

    /// Path of the directory of the store, for messages.
    #[must_use]
    pub(crate) fn path(&self) -> PathBuf {
        store_in(&self.place())
    }

    /// The directory of the store. Fails if its place is missing.
    fn found(&self) -> Result<PathBuf> {
        let at = kleya_ipc::store_place(&self.state_dir, self.space());
        at.map(|at| at.store()).map_err(place_err)
    }

    /// What is known of the store without its key, or `None` if there is no store. Fails, and
    /// names the path, if there is one that this program cannot use, or its place is missing.
    pub(crate) fn record(&self) -> Result<Option<LocalStoreRecord>> {
        LocalStoreRecord::read(&self.found()?)
    }

    /// Whether there is a store, also one that cannot be used, or whose place is missing.
    #[must_use]
    pub(crate) fn has_store(&self) -> bool {
        !matches!(self.record(), Ok(None))
    }

    /// The Spaces that this host has had under this name, as far as its records tell.
    pub(crate) fn known_spaces(&self) -> Vec<SpaceId> {
        let stored = self.record().ok().flatten().map(|record| record.space_id);
        let marks = self.default_place().join(LEASE_MARKS_FILE);
        let marked = space_of_marks(&marks).ok().flatten();
        stored.into_iter().chain(marked).collect()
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
        if self.location()?.is_none() {
            self.write_location(&StoreLocation::new(StorePlace::DEFAULT))?;
        }
        let path = self.found()?;
        self.hold_place(&self.place(), false)?;
        let existing = LocalStoreRecord::read(&path)?;
        let is_new = existing.is_none();
        let record = existing.map_or_else(|| self.prepare(&path, space_id), Ok)?;
        if !is_new && !EncryptedLocalStore::exists(&path)? {
            return Err(self.unusable("its database is missing"));
        }
        let k_local = keys.derive_local_key(&record.salt()?);
        let store = EncryptedLocalStore::open(&path, *k_local, cache_max_bytes);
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
            write_record(&path, &record)?;
        }
        let local = LocalStore {
            dir: self.clone(),
            path,
            record,
            store: Arc::new(store),
        };
        Ok(OpenedStore { local, is_new })
    }

    /// Clear what an interrupted creation or deletion has left, and make the record of a new
    /// store. Nothing above a chosen place is ever created, because its volume may be gone.
    fn prepare(&self, path: &Path, space_id: SpaceId) -> Result<LocalStoreRecord> {
        self.delete_at(path)?;
        if path.starts_with(self.default_place()) {
            ensure_private_dir(path).map_err(place_err)?;
        } else {
            DirBuilder::new().mode(0o700).create(path)?;
        }
        sync_names_of(path)?;
        crash_point();
        LocalStoreRecord::new(space_id)
    }

    /// Delete the store that counts and everything in it, but not its place.
    pub(crate) fn delete(&self) -> Result<()> {
        self.delete_at(&self.found()?)
    }

    /// Delete the store at `path`, if it is the one that counts.
    fn delete_at(&self, path: &Path) -> Result<()> {
        // Without this look, a volume that has vanished would count as a store that is deleted.
        if self.found()? != path {
            return Err(self.unusable("another one counts now"));
        }
        let place = path.parent().unwrap_or(path);
        delete_store_in(place)?;
        self.found().map(drop)
    }

    /// Why the store stays untouched.
    pub(crate) fn unusable(&self, why: &str) -> SpaceError {
        SpaceError::Validation {
            reason: format!(
                "the local store at '{}' cannot be used: {why}; it is left as it is, and \
                 `kleya space unmount --discard` deletes it",
                self.path().display()
            ),
        }
    }

    /// Replace the record of the place, durably.
    fn write_location(&self, location: &StoreLocation) -> Result<()> {
        let valid = location.validate(self.space());
        valid.map_err(|why| SpaceError::Validation {
            reason: format!("the place of the local store cannot be recorded: {why}"),
        })?;
        let own = self.default_place();
        DirBuilder::new().mode(0o700).recursive(true).create(&own)?;
        let path = own.join(STORE_LOCATION_FILE);
        full_disk_point()?;
        replace_file(&path, &encoded(location)?)?;
        crash_point();
        Ok(())
    }

    /// Hold the lock of an earlier version in `place`, so that no older daemon uses it. Without
    /// `is_taken_over`, only if there is one. It is held until another place counts.
    fn hold_place(&self, place: &Path, is_taken_over: bool) -> Result<()> {
        let is_own = place == self.default_place();
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let is_held = held.as_ref().is_some_and(|(at, _)| at == place);
        if is_own || is_held || !(is_taken_over || place.join(LOCK_FILE).exists()) {
            return Ok(());
        }
        *held = Some((place.to_path_buf(), self.lock_earlier(place)?));
        Ok(())
    }

    /// Take the lock of an earlier version in `place`.
    fn lock_earlier(&self, place: &Path) -> Result<Flock<File>> {
        crate::run::lock_in(place).map_err(|err| match err {
            SpaceError::Conflict { .. } => SpaceError::Validation {
                reason: format!(
                    "a kleya-spaced of an earlier version still uses '{}'. Nothing was changed. \
                     Unmount the Space with that version, or run `kleya space daemon stop {}`",
                    place.display(),
                    self.space
                ),
            },
            other => other,
        })
    }

    /// Give the lock of an earlier version in `place` to the caller, if it is held.
    fn take_hold_of(&self, place: &Path) -> Option<Flock<File>> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let is_held = held.take_if(|(at, _)| at == place);
        is_held.map(|(_, lock)| lock)
    }

    pub(crate) fn release_place(&self) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Take over an error of what `kleya` and `kleyad` share.
pub(crate) fn place_err(err: kleya_core::Error) -> SpaceError {
    match err {
        kleya_core::Error::ConfigInvalid { reason } => SpaceError::Validation { reason },
        kleya_core::Error::Io(err) => SpaceError::Io(err),
        other => SpaceError::Io(io::Error::other(other.to_string())),
    }
}

fn encoded(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|err| SpaceError::Serialization {
        reason: format!("failed to encode a record of the local store: {err}"),
    })
}

/// A random identifier. It has the form of a digest, and is not one of anything.
fn new_place_id() -> Result<PlaceId> {
    Ok(PlaceId::from_bytes(&random_bytes::<32>()?))
}

/// Create the directory of an empty place, and then its marker.
fn make_place(place: &ChosenPlace) -> Result<()> {
    let path = Path::new(&place.path);
    full_disk_point()?;
    match DirBuilder::new().mode(0o700).create(path) {
        // An empty one, which was looked at before.
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        created => created?,
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))?;
    crash_point();
    write_marker(place)?;
    sync_names_of(path)
}

fn write_marker(place: &ChosenPlace) -> Result<()> {
    let marker = StorePlaceMarker::new(place.place_id.clone());
    let path = Path::new(&place.path).join(STORE_PLACE_FILE);
    full_disk_point()?;
    replace_file(&path, &encoded(&marker)?)?;
    crash_point();
    Ok(())
}

fn remove_marker(place: &Path) -> Result<()> {
    match fs::remove_file(place.join(STORE_PLACE_FILE)) {
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        removed => removed?,
    }
    Ok(File::open(place)?.sync_all()?)
}

fn write_record(store: &Path, record: &LocalStoreRecord) -> Result<()> {
    replace_file(&store.join(LOCAL_STORE_RECORD_FILE), &encoded(record)?)?;
    crash_point();
    Ok(())
}

/// Delete the store in `place`. The record goes first, so that a crash cannot leave a part that
/// looks like a store.
fn delete_store_in(place: &Path) -> Result<()> {
    let store = store_in(place);
    match fs::remove_file(store.join(LOCAL_STORE_RECORD_FILE)) {
        Ok(()) => File::open(&store)?.sync_all()?,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    crash_point();
    match fs::remove_dir_all(&store) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    crash_point();
    assert!(!kleya_ipc::store_place::has_store_in(place).unwrap_or(false));
    Ok(())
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
        write_record(&self.path, &record)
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
        self.dir.delete_at(&self.path)
    }
}

#[cfg(test)]
mod tests;

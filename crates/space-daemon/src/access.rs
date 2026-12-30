//! The access record as one host follows it.
//!
//! [`AccessFollower`] reads `access.signed`, keeps this host's copy of the record in
//! `<state_dir>/<space>/access.signed`, and does what "Access record and key generations" in
//! `03-sparse-storage-and-s3.md` asks of a host whose copy differs from what the store has. It
//! never needs the daemon's state, so that the record is also read while a flush is running.

use crate::{format::FormatFollower, lease_marks::replace_file, limits::ACCESS_READ_TIMEOUT};
use space_core::{
    access::{
        read_saved_access, AccessOrder, AccessState, AccessStep, KnownAccess, Revocations,
        StoredAccess, VerifiedAccess,
    },
    authority::put_record,
    crypto::{s3_keys, SpaceDomainKeys},
    limits::ACCESS_POLL_SECONDS,
    model::{HybridSigningPublicKey, KeyId, SpaceGrant, SpaceId, SpaceName},
    ports::{ConditionalObject, ObjectData, ObjectStore, PutCondition},
    Result, SpaceError,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard},
    time::Duration,
};
use tokio::{
    sync::{watch, Notify},
    time::Instant,
};
use tracing::{info, warn};

/// File name inside `<state_dir>/<space>/`.
pub const ACCESS_FILE: &str = "access.signed";

/// Record that was found at a place of an earlier version and differs from [`ACCESS_FILE`].
pub(crate) const ACCESS_OTHER_FILE: &str = "access.other";

const POLL_INTERVAL: Duration = Duration::from_secs(ACCESS_POLL_SECONDS);
const DAMAGED_COPY_ADVICE: &str =
    "delete it only if it is certain that no newer record than the stored one existed, and then \
     attach the Space again";

/// Path of this host's copy of the access record.
#[must_use]
pub fn saved_access_path(state_dir: &Path, space: &SpaceName) -> PathBuf {
    state_dir.join(space.as_str()).join(ACCESS_FILE)
}

/// Verify the object that was read as `access.signed`.
#[must_use]
pub fn judge_stored(
    object: ConditionalObject,
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
) -> StoredAccess {
    let ObjectData { bytes, etag, .. } = match object {
        ConditionalObject::Found(object) => object,
        ConditionalObject::Absent | ConditionalObject::Unchanged => return StoredAccess::Absent,
    };
    match VerifiedAccess::decode(&bytes, space_id, root_public_key) {
        Ok(record) => StoredAccess::Record { etag, record },
        Err(err) => StoredAccess::Unusable {
            etag,
            reason: err.to_string(),
        },
    }
}

/// Store `record` as `access.signed` again.
pub async fn put_back(
    store: &dyn ObjectStore,
    record: &VerifiedAccess,
    condition: PutCondition,
) -> Result<String> {
    warn!(
        key_id = %record.key_id(),
        "the store has an older access record, none, or one that does not verify; storing the \
         newer one again"
    );
    put_record(store, s3_keys::access(), record.encode()?, condition).await
}

/// Make sure that `record` is under `access-held/`, where the owner's machines look for it.
pub async fn hold_aside(store: &dyn ObjectStore, record: &VerifiedAccess) -> Result<()> {
    let key = s3_keys::access_held(&record.key_id());
    let bytes = record.encode()?;
    let condition = match store.get(&key).await? {
        Some(held) if held.bytes == bytes => return Ok(()),
        Some(other) => PutCondition::IfMatch(other.etag),
        None => PutCondition::IfNoneMatchStar,
    };
    put_record(store, &key, bytes, condition).await?;
    Ok(())
}

/// Give up on a request after [`ACCESS_READ_TIMEOUT`], as if the store could not be reached.
pub(crate) async fn in_time<T>(request: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    let answer = tokio::time::timeout(ACCESS_READ_TIMEOUT, request).await;
    answer.unwrap_or_else(|_| {
        let late = std::io::Error::from(std::io::ErrorKind::TimedOut);
        Err(SpaceError::storage("object-store", late))
    })
}

/// Where the access record of the attached Space is read, and by what it is judged.
pub struct AccessSource {
    /// Object store of the Space.
    pub store: Arc<dyn ObjectStore>,
    /// Space identity.
    pub space_id: SpaceId,
    /// Root verifying key.
    pub root_public_key: HybridSigningPublicKey,
    /// Keys of any generation; only `k_name` is used.
    pub keys: SpaceDomainKeys,
    /// The format of the Space.
    pub format: Arc<FormatFollower>,
}

impl AccessSource {
    /// Fail with `Outdated` if the Space has a newer format than this host knows. Whoever has read
    /// what other hosts have stored calls this afterwards, and only then uses it.
    pub async fn check_format(&self) -> Result<()> {
        let store = self.store.as_ref();
        self.format.check(store, &self.root_public_key).await
    }
}

/// The access record that this host follows, and the object it was compared with.
#[derive(Debug)]
pub struct Followed {
    state: AccessState,
    etag: Option<String>,
    in_conflict: bool,
}

impl Followed {
    /// `state` as if it had been read from the store.
    #[cfg(test)]
    pub(crate) const fn for_tests(state: AccessState) -> Self {
        Self {
            state,
            etag: None,
            in_conflict: false,
        }
    }

    /// The record.
    #[must_use]
    pub const fn state(&self) -> &AccessState {
        &self.state
    }

    /// The revocations, bound to what `access.signed` was when it was read.
    #[must_use]
    pub fn known(&self) -> KnownAccess {
        self.state.known(self.etag.clone())
    }

    /// Fail with `AccessRecordRejected` while the stored record is in conflict with this one.
    pub fn check_no_conflict(&self) -> Result<()> {
        if self.in_conflict {
            return Err(SpaceError::AccessRecordRejected {
                reason: "the stored access record is in conflict with the one that this host \
                         follows, because neither was made from the other; on a machine with the \
                         root key, run `kleya space rotate-keys` for this Space"
                    .into(),
            });
        }
        Ok(())
    }

    fn is_same_as(&self, other: &Self) -> bool {
        self.state.key_id() == other.state.key_id()
            && self.etag == other.etag
            && self.in_conflict == other.in_conflict
    }
}

/// Progress that only the reader of the record needs.
#[derive(Default)]
struct Reading {
    /// When the store was asked last.
    last: Option<Instant>,
    /// Whether everything that the last answer asked for was done. If not, the next one must not
    /// be shortened to "unchanged".
    settled: bool,
}

/// Follows the access record of one Space.
pub struct AccessFollower {
    path: PathBuf,
    /// Held from a read until its result is saved and published, so that two reads cannot save
    /// their records in the wrong order.
    reading: tokio::sync::Mutex<Reading>,
    followed: watch::Sender<Option<Arc<Followed>>>,
    source: Mutex<Option<Arc<AccessSource>>>,
    current: Arc<CurrentAccess>,
}

impl AccessFollower {
    /// Follow the record saved at `path`, once a source is given.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            reading: tokio::sync::Mutex::default(),
            followed: watch::channel(None).0,
            source: Mutex::new(None),
            current: Arc::new(CurrentAccess::default()),
        }
    }

    /// What peer sessions are judged by.
    #[must_use]
    pub const fn current(&self) -> &Arc<CurrentAccess> {
        &self.current
    }

    /// The record as it was read last, without asking the store.
    #[must_use]
    pub fn followed(&self) -> Option<Arc<Followed>> {
        self.followed.borrow().clone()
    }

    /// Source of the attached Space.
    #[must_use]
    pub fn source(&self) -> Option<Arc<AccessSource>> {
        self.lock_source().clone()
    }

    /// Poll `source` from now on, or stop polling.
    pub fn set_source(&self, source: Option<Arc<AccessSource>>) {
        if source.is_none() {
            self.current.clear();
        }
        *self.lock_source() = source;
    }

    /// Only admit peers that hold the generation `key_id`, and judge them by `known` or by what
    /// was read since.
    pub fn admit_peers(&self, key_id: KeyId, known: &Followed) {
        self.current.set(key_id, || {
            let newest = self.followed();
            let state = newest
                .as_ref()
                .map_or(known.state(), |newest| newest.state());
            state.revocations().clone()
        });
    }

    fn lock_source(&self) -> std::sync::MutexGuard<'_, Option<Arc<AccessSource>>> {
        self.source.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the saved copy for a new attach. A file that cannot be used stops the attach.
    ///
    /// A record that this process follows already stays, unless the file has a newer one.
    pub async fn load(&self, source: &AccessSource) -> Result<()> {
        let mut reading = self.reading.lock().await;
        self.load_saved(&mut reading, source)?;
        self.judge_other(&mut reading, source).await
    }

    /// Judge the record that an earlier version has kept elsewhere, as if it had been read from
    /// the store, and delete it.
    async fn judge_other(&self, reading: &mut Reading, source: &AccessSource) -> Result<()> {
        let path = self.path.with_file_name(ACCESS_OTHER_FILE);
        let (id, root) = (&source.space_id, &source.root_public_key);
        let stored = match read_saved_access(&path, id, root, "it is not used") {
            Ok(None) => return Ok(()),
            Ok(Some(record)) => StoredAccess::Record {
                etag: String::new(),
                record,
            },
            Err(err) => {
                // One that cannot be read now may still be the newer one.
                std::fs::read(&path)?;
                warn!(error = %err, "deleting an access record that cannot be used");
                return Ok(std::fs::remove_file(&path)?);
            }
        };
        let followed = self.followed();
        let copy = followed.as_ref().and_then(|f| f.state.record());
        let accepted = AccessState::accept(copy, &stored, None, &source.keys);
        match (&accepted.step, accepted.state.record(), &stored) {
            (AccessStep::Save, Some(record), _) => {
                replace_file(&self.path, &record.encode()?)?;
                reading.settled = false;
                self.followed.send_replace(Some(Arc::new(Followed {
                    state: accepted.state,
                    etag: None,
                    in_conflict: false,
                })));
            }
            // The owner's machines decide between the two, so neither may be lost.
            (AccessStep::HoldAside, _, StoredAccess::Record { record, .. }) => {
                warn!(key_id = %record.key_id(), "two access records are in conflict");
                in_time(hold_aside(source.store.as_ref(), record)).await?;
            }
            _ => {}
        }
        Ok(std::fs::remove_file(&path)?)
    }

    fn load_saved(&self, reading: &mut Reading, source: &AccessSource) -> Result<()> {
        let (id, root) = (&source.space_id, &source.root_public_key);
        let saved = read_saved_access(&self.path, id, root, DAMAGED_COPY_ADVICE)?;
        let followed = self.followed();
        let copy = followed.as_ref().and_then(|f| f.state.record());
        if let Some(copy) = copy.filter(|copy| copy.record().space_id == *id) {
            let order = VerifiedAccess::compare(saved.as_ref(), Some(copy));
            if order == AccessOrder::Same {
                return Ok(());
            }
            if order != AccessOrder::Newer {
                return replace_file(&self.path, &copy.encode()?);
            }
        }
        // Without an answer of the store, the state is that of the copy.
        let state = {
            let nothing = StoredAccess::Unreachable;
            AccessState::accept(saved.as_ref(), &nothing, None, &source.keys).state
        };
        reading.settled = false;
        self.followed.send_replace(Some(Arc::new(Followed {
            state,
            etag: None,
            in_conflict: false,
        })));
        Ok(())
    }

    /// Read `access.signed`, decide which record to follow, and do what that asks for.
    ///
    /// Fails if the store cannot be reached, or if a new record cannot be saved: it does not
    /// count before it is on disk.
    pub async fn refresh(&self, source: &AccessSource) -> Result<Arc<Followed>> {
        let mut reading = self.reading.lock().await;
        let before = self.followed();
        let known = before.as_ref().filter(|_| reading.settled);
        let etag = known.and_then(|followed| followed.etag.clone());
        let store = source.store.as_ref();
        reading.last = Some(Instant::now());
        let reply = in_time(store.get_if_changed(s3_keys::access(), etag.as_deref())).await?;
        if let (ConditionalObject::Unchanged, Some(known)) = (&reply.object, known) {
            return Ok(Arc::clone(known));
        }
        reading.settled = false;
        let stored = judge_stored(reply.object, &source.space_id, &source.root_public_key);
        let copy = before.as_ref().and_then(|followed| followed.state.record());
        let accepted = AccessState::accept(copy, &stored, None, &source.keys);
        let (etag, settled) = self
            .carry_out(source, &stored, &accepted.state, &accepted.step)
            .await?;
        let now = Arc::new(Followed {
            state: accepted.state,
            etag,
            in_conflict: accepted.step == AccessStep::HoldAside,
        });
        reading.settled = settled;
        if let Some(before) = before.filter(|before| before.is_same_as(&now)) {
            return Ok(before);
        }
        // In this order, so that `admit_peers` cannot go back to older revocations.
        self.followed.send_replace(Some(Arc::clone(&now)));
        self.current.revoke(now.state.revocations());
        Ok(now)
    }

    /// Do what follows from comparing the stored record with the copy. Returns the `ETag` of
    /// `access.signed` afterwards, and whether nothing is left to do.
    async fn carry_out(
        &self,
        source: &AccessSource,
        stored: &StoredAccess,
        state: &AccessState,
        step: &AccessStep,
    ) -> Result<(Option<String>, bool)> {
        let store = source.store.as_ref();
        let etag = stored.etag().map(str::to_owned);
        let Some(record) = state.record() else {
            if let AccessStep::WarnUnusable { reason } = step {
                warn!(%reason, "access.signed does not verify, and this host has no copy");
            }
            return Ok((etag, true));
        };
        match step {
            AccessStep::Nothing | AccessStep::WarnUnusable { .. } => Ok((etag, true)),
            AccessStep::Save => {
                replace_file(&self.path, &record.encode()?)?;
                info!(key_id = %record.key_id(), "accepted a new access record");
                Ok((etag, true))
            }
            AccessStep::PutBack(condition) => {
                if let Err(error) = source.check_format().await {
                    // What this host cannot read may be newer, and is not replaced.
                    warn!(%error, "the access record is not stored again");
                    return Ok((etag, false));
                }
                match put_back(store, record, condition.clone()).await {
                    Ok(etag) => Ok((Some(etag), true)),
                    Err(err) => {
                        warn!(error = %err, "the access record was not stored again");
                        Ok((etag, false))
                    }
                }
            }
            AccessStep::HoldAside => {
                warn!(key_id = %record.key_id(), "two access records are in conflict");
                if let Err(err) = in_time(hold_aside(store, record)).await {
                    warn!(error = %err, "this host's access record is not under access-held/ yet");
                }
                Ok((etag, false))
            }
        }
    }

    /// Whether the store was not asked for `ACCESS_POLL_SECONDS`.
    pub async fn is_due(&self) -> bool {
        let last = self.reading.lock().await.last;
        last.is_none_or(|last| last.elapsed() >= POLL_INTERVAL)
    }

    /// Read the record if that is due or `at_once` is set. Returns whether it was read.
    pub async fn poll(&self, at_once: bool) -> bool {
        matches!(self.try_poll(at_once).await, Some(Ok(())))
    }

    /// Like [`AccessFollower::poll`], but tell a failure from a read that was not due.
    pub async fn try_poll(&self, at_once: bool) -> Option<Result<()>> {
        let source = self.source()?;
        if !at_once && !self.is_due().await {
            return None;
        }
        let read = self.refresh(&source).await.map(drop);
        if let Err(err) = &read {
            warn!(error = %err, "the access record could not be read");
        }
        Some(read)
    }
}

/// Generation and revocations by which every peer session is judged, also while it is open.
#[derive(Default)]
pub struct CurrentAccess {
    held: RwLock<Option<(KeyId, Revocations)>>,
    hint: Notify,
}

impl CurrentAccess {
    /// Judge sessions by `revocations`, and only admit peers that hold the generation `key_id`.
    ///
    /// `revocations` is called while no session can be judged, so that newer ones, which
    /// [`AccessFollower::refresh`] puts in place itself, are never replaced by older ones.
    pub fn set(&self, key_id: KeyId, revocations: impl FnOnce() -> Revocations) {
        let mut held = self.write();
        *held = Some((key_id, revocations()));
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<(KeyId, Revocations)>> {
        self.held.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Judge sessions by newer revocations at once, before this host has the keys that go with
    /// them. Without an attached Space there are no sessions.
    fn revoke(&self, newer: &Revocations) {
        if let Some((_, revocations)) = self.write().as_mut() {
            revocations.clone_from(newer);
        }
    }

    fn clear(&self) {
        *self.write() = None;
    }

    /// Fail if a revocation ends the grant of a peer.
    pub fn check_grant(&self, grant: &SpaceGrant) -> Result<()> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (_, revocations) = held.as_ref().ok_or_else(not_attached)?;
        revocations.check_grant(grant)
    }

    /// The revocations.
    pub fn revocations(&self) -> Result<Revocations> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (_, revocations) = held.as_ref().ok_or_else(not_attached)?;
        Ok(revocations.clone())
    }

    /// Fail unless a peer with `grant` that holds the generation `key_id` is still admitted.
    pub fn check_peer(&self, grant: &SpaceGrant, key_id: &KeyId) -> Result<()> {
        self.check_grant(grant)?;
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        if held.as_ref().is_none_or(|(current, _)| current != key_id) {
            return Err(SpaceError::Unauthorized {
                reason: "the peer holds another key generation of the Space".into(),
            });
        }
        Ok(())
    }

    /// Have the access record read at once. A peer has named another generation, which by itself
    /// changes nothing.
    pub fn suggest_read(&self) {
        self.hint.notify_one();
    }

    /// Wait until a read is suggested.
    pub async fn read_suggested(&self) {
        self.hint.notified().await;
    }
}

fn not_attached() -> SpaceError {
    SpaceError::Unauthorized {
        reason: "the Space is not attached".into(),
    }
}

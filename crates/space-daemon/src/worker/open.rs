//! What every worker request except `init-check` and `init` begins with: the access record, which
//! decides whether the keys in the request are the current ones, and then the manifest.

use crate::{
    access::{in_time, judge_stored},
    lease_marks::{JointMarks, LeaseMarksFile},
    records::{read_manifest, StoredManifest},
    recover::RecoverContext,
    worker::format::FormatRule,
};
use async_trait::async_trait;
use space_core::{
    access::{AccessHeads, KnownAccess, StoredAccess, VerifiedAccess},
    authority::RecordAuthority,
    crypto::{s3_keys, AttachSubkeys, SpaceDomainKeys},
    model::{worker::WorkerResponse, AccessLease, KeyId, SpaceConfig},
    ports::{
        Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, RangeParts, StoredRecord,
    },
    Result, SpaceError,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tracing::warn;

/// Object store that notes whether the request has changed anything, and lets it do so only while
/// this program knows the format of what it has read before.
///
/// The Git lock does not count: the request takes and releases it itself.
pub(super) struct WatchedStore {
    inner: Arc<dyn ObjectStore>,
    changed: AtomicBool,
    format: FormatRule,
    /// Whether something was read since the format was.
    has_read: AtomicBool,
    /// Held while the format is read.
    checking: tokio::sync::Mutex<()>,
}

impl WatchedStore {
    pub(super) fn new(inner: Arc<dyn ObjectStore>, format: FormatRule) -> Self {
        Self {
            inner,
            changed: AtomicBool::new(false),
            format,
            has_read: AtomicBool::new(true),
            checking: tokio::sync::Mutex::default(),
        }
    }

    /// Fail with `OutdatedCommand` if the Space has a newer format than this program knows.
    pub(super) async fn check_format(&self) -> Result<()> {
        self.format.check(self.inner.as_ref()).await
    }

    /// Put what a newer format explains in place of the outcome of a request that `may_harm`.
    pub(super) async fn explain(&self, outcome: Result<WorkerResponse>) -> Result<WorkerResponse> {
        if outcome.is_ok() && self.has_changed() {
            // Each change came after a look at the format.
            return outcome;
        }
        match self.check_format().await {
            Err(SpaceError::OutdatedCommand { .. }) if self.has_changed() => {
                Err(SpaceError::Io(std::io::Error::other(
                    "the Space got a newer format while this command was running, which has \
                     stopped before it was done; update this kleya with `kleya update`, and \
                     repeat the command",
                )))
            }
            Err(outdated @ SpaceError::OutdatedCommand { .. }) => Err(outdated),
            // A plan stands without this look: the repair has one of its own.
            Ok(()) | Err(_) => outcome,
        }
    }

    fn note_read(&self, key: &str) {
        if key != s3_keys::git_lock() {
            self.has_read.store(true, Ordering::SeqCst);
        }
    }

    /// Fail if what the change of `key` is based on may be newer than this program.
    async fn before_change(&self, key: &str) -> Result<()> {
        if key == s3_keys::git_lock() {
            return Ok(());
        }
        let _one = self.checking.lock().await;
        if self.has_read.swap(false, Ordering::SeqCst) {
            let checked = self.check_format().await;
            if checked.is_err() {
                self.has_read.store(true, Ordering::SeqCst);
            }
            checked?;
        }
        // Noted before the request, whose outcome may stay unknown.
        self.changed.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Whether anything was stored or deleted, or may have been.
    pub(super) fn has_changed(&self) -> bool {
        self.changed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ObjectStore for WatchedStore {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.note_read(key);
        self.inner.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.note_read(key);
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.note_read(key);
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.note_read(key);
        self.inner.get_range(key, start, end_inclusive).await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        self.note_read(key);
        self.inner.get_range_parts(key, start, end_inclusive).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.before_change(key).await?;
        self.inner.put(key, body, condition).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.note_read(prefix);
        self.inner.list(prefix).await
    }

    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        self.note_read(prefix);
        self.inner.list_first(prefix, max).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.before_change(key).await?;
        self.inner.delete(key).await
    }
}

/// Object store of one Space, its access record and its verified manifest.
pub(super) struct OpenedSpace<'a> {
    pub(super) config: &'a SpaceConfig,
    subkeys: &'a AttachSubkeys,
    /// The keys of the request and those of every earlier generation.
    keys: SpaceDomainKeys,
    access: KnownAccess,
    /// Last good leases that the access record keeps.
    kept: Vec<AccessLease>,
    pub(super) store: Arc<WatchedStore>,
    manifest: Option<StoredManifest>,
}

impl<'a> OpenedSpace<'a> {
    /// Open the Space, or return the answer to a request whose keys are not of the current
    /// record.
    pub(super) async fn open(
        config: &'a SpaceConfig,
        subkeys: &'a AttachSubkeys,
        store: Arc<WatchedStore>,
    ) -> Result<std::result::Result<Self, WorkerResponse>> {
        check_root_key(config, subkeys)?;
        let stored = read_access(store.as_ref(), config, subkeys).await?;
        let current = stored.record().map_or(KeyId::FIRST, VerifiedAccess::key_id);
        if current != subkeys.domain_keys.key_id {
            return Ok(Err(changed_to(&stored)));
        }
        if let StoredAccess::Unusable { reason, .. } = &stored {
            warn!(%reason, "access.signed does not verify, and this machine has no copy");
        }
        let keys = subkeys.domain_keys.clone();
        let heads = AccessHeads::join(None, stored.record(), &[], &keys);
        let access = heads.known(stored.etag().map(str::to_owned));
        let (keys, kept) = heads.open_details(keys)?;
        assert_eq!(keys.key_id, current);
        let manifest = read_manifest(store.as_ref(), &keys, &config.space_id).await?;
        Ok(Ok(Self {
            config,
            subkeys,
            keys,
            access,
            kept,
            store,
            manifest,
        }))
    }

    pub(super) fn authority(&self) -> RecordAuthority<'_> {
        let manifest = self.manifest.as_ref();
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.keys,
            store_copies: manifest.map_or(&[], |stored| &stored.manifest.store_copies),
            access: &self.access,
        }
    }

    pub(super) fn marks(&self, state_dir: &Path) -> Result<JointMarks> {
        let (space, id) = (&self.config.space_name, self.config.space_id);
        let host = LeaseMarksFile::open_read_only(state_dir, space, id, &self.keys)?;
        Ok(JointMarks::new(host, self.kept.clone()))
    }

    pub(super) fn recover_context(&self, state_dir: &Path) -> Result<RecoverContext<'_>> {
        Ok(RecoverContext {
            store: self.store.as_ref(),
            authority: self.authority(),
            marks: self.marks(state_dir)?,
            manifest: self.manifest.as_ref(),
        })
    }

    /// Answer `access-changed` in place of a refusal if a newer access record explains it and
    /// the request has changed nothing.
    ///
    /// The refusal stands if the record cannot be read now. A store that has stopped answering
    /// must not keep it from the operator.
    pub(super) async fn explain(&self, outcome: Result<WorkerResponse>) -> Result<WorkerResponse> {
        let refused = match &outcome {
            Err(_)
            | Ok(WorkerResponse::RecoverPlan(_) | WorkerResponse::CommitNotVerified { .. }) => true,
            Ok(WorkerResponse::RecoverReport { failures_total, .. }) => *failures_total > 0,
            Ok(_) => false,
        };
        if !refused || self.store.has_changed() {
            return outcome;
        }
        let read = read_access(self.store.as_ref(), self.config, self.subkeys);
        let Ok(stored) = in_time(read).await else {
            return outcome;
        };
        let current = stored.record().map_or(KeyId::FIRST, VerifiedAccess::key_id);
        let was_told = matches!(outcome, Err(SpaceError::AccessChanged));
        if was_told || current != self.keys.key_id {
            return Ok(changed_to(&stored));
        }
        outcome
    }
}

/// The answer that names the record in the store. It has none if there is none that verifies.
fn changed_to(stored: &StoredAccess) -> WorkerResponse {
    let record = stored.record().map(|record| record.record().clone());
    WorkerResponse::AccessChanged {
        records: record.into_iter().collect(),
    }
}

async fn read_access(
    store: &dyn ObjectStore,
    config: &SpaceConfig,
    subkeys: &AttachSubkeys,
) -> Result<StoredAccess> {
    let reply = store.get_if_changed(s3_keys::access(), None).await?;
    let (id, root) = (&config.space_id, &subkeys.root_public_key);
    Ok(judge_stored(reply.object, id, root))
}

pub(super) fn check_root_key(config: &SpaceConfig, subkeys: &AttachSubkeys) -> Result<()> {
    if subkeys.root_public_key.space_id()? != config.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys.root_public_key does not match config.space_id".into(),
        });
    }
    Ok(())
}

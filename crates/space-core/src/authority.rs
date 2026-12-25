//! Acceptance of signed records read from the object store.
//!
//! The domain keys that seal control records are shared by every grantee, so opening a record
//! proves nothing about who may write it. [`RecordAuthority`] applies the rules of
//! "Authority of stored records" and is the only source of [`Accepted`] records; only an
//! accepted record can name the snapshot that is loaded next.

use crate::{
    access::{KnownAccess, Revocations},
    crypto::{
        open_envelope, s3_keys, seal_envelope, verify_claim_record, verify_commit_attestation,
        verify_commit_signing_cert, verify_git_ref_lock, verify_op_head_record,
        verify_peer_presence, verify_quarantine_record, verify_slice_root, verify_workspace_lease,
        SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::RECORD_PUT_TIMEOUT_SECONDS,
    model::{
        Blake3Digest, ClaimRecord, CommitAttestation, CommitSigningCert, GitRefLock,
        HybridSigningPublicKey, LeaseMark, NamedRootMark, OpHeadRecord, PeerPresence,
        QuarantineRecord, RootMark, SealedEnvelope, SharedSlice, SliceKind, SliceRoot,
        SnapshotHeader, SpaceId, SpaceName, StoreCopyWindow, WorkspaceLease, WorkspaceName,
    },
    ports::{ObjectStore, PutCondition, StoredRecord},
    record_time::RecordTime,
};
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

/// AEAD associated data for `leases/ws-<ws_mac>.sealed` envelopes.
pub const LEASE_AAD: &[u8] = b"kleya-space-lease-v1";
/// AEAD associated data for `quarantine/<quarantine_mac>.sealed` envelopes.
pub const QUARANTINE_AAD: &[u8] = b"kleya-space-quarantine-v1";
/// AEAD associated data for `refs/git_lock.sealed` envelopes.
pub const GIT_LOCK_AAD: &[u8] = b"kleya-space-git-lock-v1";
/// AEAD associated data for `refs/op_heads/<op_mac>.sealed` envelopes.
pub const OP_HEAD_AAD: &[u8] = b"kleya-space-op-head-v1";
/// AEAD associated data for `refs/claims/<claim_mac>.sealed` envelopes.
pub const CLAIM_AAD: &[u8] = b"kleya-space-claim-v1";
/// AEAD associated data for `roots/{union_cas,coord}.sealed` envelopes.
pub const SLICE_ROOT_AAD: &[u8] = b"kleya-space-slice-root-v1";
/// AEAD associated data for `commits/certs/<cert_mac>.sealed` envelopes.
pub const COMMIT_CERT_AAD: &[u8] = b"kleya-space-commit-cert-v1";
/// AEAD associated data for `commits/sigs/<payload_mac>.sealed` envelopes.
pub const COMMIT_SIG_AAD: &[u8] = b"kleya-space-commit-sig-v1";
/// AEAD associated data for `peers/<endpoint_mac>.sealed` envelopes.
pub const PEER_PRESENCE_AAD: &[u8] = b"kleya-space-peer-presence-v1";

/// A signed record that passed the rules for stored records, with the `ETag` it was read at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted<T> {
    record: T,
    etag: String,
}

impl<T> Accepted<T> {
    /// Borrow the record.
    pub const fn record(&self) -> &T {
        &self.record
    }

    /// `ETag` of the object the record was read from.
    pub fn etag(&self) -> &str {
        &self.etag
    }

    /// Return the record.
    pub fn into_record(self) -> T {
        self.record
    }
}

/// A [`WorkspaceLease`] that passed the rules for stored records and every mark it was compared
/// with, or that this host has just written. A workspace can be loaded only from this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedLease(Accepted<WorkspaceLease>);

impl AcceptedLease {
    /// The lease this host has just stored at `etag`.
    pub(crate) const fn written(lease: WorkspaceLease, etag: String) -> Self {
        Self(Accepted {
            record: lease,
            etag,
        })
    }

    /// Borrow the lease record.
    #[must_use]
    pub const fn lease(&self) -> &WorkspaceLease {
        &self.0.record
    }

    /// `ETag` of the stored lease.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.0.etag
    }

    /// Mark of this lease.
    #[must_use]
    pub const fn mark(&self) -> LeaseMark {
        LeaseMark::of(&self.0.record)
    }

    /// Snapshot named by this lease.
    #[must_use]
    pub fn snapshot(&self) -> NamedSnapshot {
        NamedSnapshot::from(&self.0)
    }
}

/// A [`SliceRoot`] that passed the rules for stored records and this host's mark, or that this
/// host has just written. A shared slice can be loaded only from this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedRoot(Accepted<SliceRoot>);

impl AcceptedRoot {
    /// The root this host has just stored at `etag`.
    pub(crate) const fn written(root: SliceRoot, etag: String) -> Self {
        Self(Accepted { record: root, etag })
    }

    /// Borrow the root record.
    #[must_use]
    pub const fn root(&self) -> &SliceRoot {
        &self.0.record
    }

    /// `ETag` of the stored root.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.0.etag
    }

    /// Mark of this root.
    #[must_use]
    pub const fn mark(&self) -> RootMark {
        RootMark::of(&self.0.record)
    }

    /// Snapshot named by this root.
    #[must_use]
    pub fn snapshot(&self) -> NamedSnapshot {
        NamedSnapshot::from(&self.0)
    }
}

/// Digest of a snapshot together with what the record that names it says about the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSnapshot {
    digest: Blake3Digest,
    slice: SliceKind,
    workspace: Option<WorkspaceName>,
    epoch_max: u64,
    /// Whether an accepted record names it, and not only a mark.
    has_record: bool,
    /// Whether it is a part of the listing of another snapshot.
    is_part: bool,
}

impl NamedSnapshot {
    /// Snapshot named only by a mark of `workspace`, or found without a record.
    #[must_use]
    pub fn from_mark(workspace: &WorkspaceName, mark: &LeaseMark) -> Self {
        Self {
            digest: mark.root_snapshot,
            slice: SliceKind::LeasedWorkspace,
            workspace: Some(workspace.clone()),
            epoch_max: mark.epoch,
            has_record: false,
            is_part: false,
        }
    }

    /// Snapshot of `slice` that is named only by a mark, or was found without a record.
    #[must_use]
    pub const fn of_slice(slice: SharedSlice, digest: Blake3Digest) -> Self {
        // Headers of shared slices always have epoch 0.
        Self {
            digest,
            slice: slice.kind(),
            workspace: None,
            epoch_max: 0,
            has_record: false,
            is_part: false,
        }
    }

    /// This snapshot as a part of the listing of another one, whose own name is not known.
    #[must_use]
    pub const fn as_part(mut self) -> Self {
        self.is_part = true;
        self
    }

    /// The snapshots that `hdr`, the header of this one, lists as its parts. They count as much
    /// as this one.
    #[must_use]
    pub fn parts(&self, hdr: &SnapshotHeader) -> Vec<Self> {
        let parts = hdr.parts.iter();
        let part = |digest: &Blake3Digest| Self {
            digest: *digest,
            is_part: true,
            ..self.clone()
        };
        parts.map(part).collect()
    }

    /// Whether an accepted record names the snapshot.
    #[must_use]
    pub const fn has_record(&self) -> bool {
        self.has_record
    }

    /// `BLAKE3` digest of the `.snap` object.
    #[must_use]
    pub const fn digest(&self) -> &Blake3Digest {
        &self.digest
    }

    /// Workspace of the naming record (`None` for a shared slice).
    #[must_use]
    pub const fn workspace(&self) -> Option<&WorkspaceName> {
        self.workspace.as_ref()
    }

    /// Check that `hdr` belongs to the slice and workspace of the naming record and that its
    /// epoch does not exceed the record's.
    pub fn check_header(&self, hdr: &SnapshotHeader) -> Result<()> {
        if hdr.slice != self.slice || hdr.workspace != self.workspace {
            return Err(SpaceError::Validation {
                reason: format!(
                    "snapshot {} belongs to another slice or workspace than the record naming it",
                    self.digest
                ),
            });
        }
        if hdr.is_part != self.is_part {
            return Err(SpaceError::Validation {
                reason: format!(
                    "snapshot {} is {}a part of another one's listing",
                    self.digest,
                    if hdr.is_part { "" } else { "not " }
                ),
            });
        }
        if hdr.epoch > self.epoch_max {
            return Err(SpaceError::Validation {
                reason: format!(
                    "snapshot {} has epoch {}, above epoch {} of the record naming it",
                    self.digest, hdr.epoch, self.epoch_max
                ),
            });
        }
        Ok(())
    }
}

impl From<&Accepted<WorkspaceLease>> for NamedSnapshot {
    fn from(accepted: &Accepted<WorkspaceLease>) -> Self {
        let mark = LeaseMark::of(&accepted.record);
        Self {
            has_record: true,
            ..Self::from_mark(&accepted.record.workspace, &mark)
        }
    }
}

impl From<&Accepted<QuarantineRecord>> for NamedSnapshot {
    fn from(accepted: &Accepted<QuarantineRecord>) -> Self {
        Self {
            digest: accepted.record.orphaned_snapshot,
            slice: SliceKind::LeasedWorkspace,
            workspace: Some(accepted.record.workspace.clone()),
            epoch_max: accepted.record.fenced_epoch,
            has_record: true,
            is_part: false,
        }
    }
}

impl From<&Accepted<SliceRoot>> for NamedSnapshot {
    fn from(accepted: &Accepted<SliceRoot>) -> Self {
        // Headers of shared slices always have epoch 0.
        Self {
            digest: accepted.record.root_snapshot,
            slice: accepted.record.slice,
            workspace: None,
            epoch_max: 0,
            has_record: true,
            is_part: false,
        }
    }
}

/// Space, root key, revocations and storage time by which one record is judged.
type Judged<'j> = (
    SpaceId,
    &'j HybridSigningPublicKey,
    &'j Revocations,
    &'j RecordTime,
);

/// Everything needed to decide whether a stored record of one Space counts.
#[derive(Clone, Copy)]
pub struct RecordAuthority<'a> {
    /// Space identity.
    pub space_id: SpaceId,
    /// Space handle, used in messages that name a repair command.
    pub space_name: &'a SpaceName,
    /// Root verifying key.
    pub root_public_key: &'a HybridSigningPublicKey,
    /// Domain subkeys that open the records and derive their object keys.
    pub keys: &'a SpaceDomainKeys,
    /// Copy windows of the verified manifest (empty without a manifest).
    pub store_copies: &'a [StoreCopyWindow],
    /// The access record that was read for this operation.
    pub access: &'a KnownAccess,
}

impl<'a> RecordAuthority<'a> {
    /// The same Space judged with other copy windows.
    #[must_use]
    pub const fn with_store_copies<'b>(
        &self,
        store_copies: &'b [StoreCopyWindow],
    ) -> RecordAuthority<'b>
    where
        'a: 'b,
    {
        RecordAuthority {
            space_id: self.space_id,
            space_name: self.space_name,
            root_public_key: self.root_public_key,
            keys: self.keys,
            store_copies,
            access: self.access,
        }
    }

    /// The same Space judged by another reading of the access record.
    #[must_use]
    pub const fn with_access<'b>(&self, access: &'b KnownAccess) -> RecordAuthority<'b>
    where
        'a: 'b,
    {
        RecordAuthority {
            space_id: self.space_id,
            space_name: self.space_name,
            root_public_key: self.root_public_key,
            keys: self.keys,
            store_copies: self.store_copies,
            access,
        }
    }

    /// The revocations by which records are judged.
    #[must_use]
    pub const fn revocations(&self) -> &'a Revocations {
        self.access.revocations()
    }

    /// Open `stored`, run `verify`, and require that the object is at `expected_key`.
    fn accept<T: DeserializeOwned>(
        &self,
        key: &str,
        aad: &[u8],
        stored: &StoredRecord,
        verify: impl FnOnce(&T, &Judged<'_>) -> Result<()>,
        expected_key: impl FnOnce(&T) -> Option<String>,
    ) -> Result<Accepted<T>> {
        let record: T = open_record(self.keys, key, aad, &stored.bytes)?;
        let time = RecordTime::stored(key, stored, self.store_copies);
        let judged = (
            self.space_id,
            self.root_public_key,
            self.revocations(),
            &time,
        );
        verify(&record, &judged).map_err(|e| name_refused_record(key, e))?;
        if expected_key(&record).as_deref() != Some(key) {
            return Err(SpaceError::Validation {
                reason: format!("record '{key}' does not belong at this object key"),
            });
        }
        Ok(Accepted {
            record,
            etag: stored.etag.clone(),
        })
    }

    /// Accept a workspace lease, before any mark is considered.
    pub fn lease(&self, key: &str, stored: &StoredRecord) -> Result<Accepted<WorkspaceLease>> {
        self.accept(
            key,
            LEASE_AAD,
            stored,
            |r, (id, root, access, time)| verify_workspace_lease(r, id, root, access, time),
            |r| Some(s3_keys::workspace_lease(self.keys, &r.workspace)),
        )
    }

    /// Compare the stored lease of `workspace` with `mark`.
    ///
    /// A lease that does not pass the mark, and a missing one where a mark exists, are refused.
    pub fn check_mark(
        &self,
        workspace: &WorkspaceName,
        found: Option<Accepted<WorkspaceLease>>,
        mark: Option<LeaseMark>,
    ) -> Result<Option<AcceptedLease>> {
        let found_mark = found.as_ref().map(|lease| LeaseMark::of(&lease.record));
        if let Some(mark) = mark {
            if !found_mark.is_some_and(|found| found.passes(&mark)) {
                return Err(SpaceError::LeaseRolledBack {
                    space: self.space_name.clone(),
                    workspace: workspace.clone(),
                    found: found_mark.map(Box::new),
                    mark: Box::new(mark),
                });
            }
        }
        Ok(found.map(AcceptedLease))
    }

    /// Accept a quarantine record.
    pub fn quarantine(
        &self,
        key: &str,
        stored: &StoredRecord,
    ) -> Result<Accepted<QuarantineRecord>> {
        self.accept(
            key,
            QUARANTINE_AAD,
            stored,
            |r, (id, root, access, time)| verify_quarantine_record(r, id, root, access, time),
            |r| {
                let keys = self.keys;
                Some(s3_keys::quarantine(
                    keys,
                    &r.workspace,
                    r.fenced_epoch,
                    &r.holder,
                ))
            },
        )
    }

    /// Accept an operation-head marker.
    pub fn op_head(&self, key: &str, stored: &StoredRecord) -> Result<Accepted<OpHeadRecord>> {
        self.accept(
            key,
            OP_HEAD_AAD,
            stored,
            |r, (id, root, access, time)| verify_op_head_record(r, id, root, access, time),
            |r| Some(s3_keys::op_head(self.keys, &r.op_id)),
        )
    }

    /// Accept a claim record. Whether it counts as a claim depends on the time as well.
    pub fn claim(&self, key: &str, stored: &StoredRecord) -> Result<Accepted<ClaimRecord>> {
        self.accept(
            key,
            CLAIM_AAD,
            stored,
            |r, (id, root, access, time)| verify_claim_record(r, id, root, access, time),
            |r| Some(s3_keys::claim(self.keys, &r.name)),
        )
    }

    /// Accept the root of a shared slice.
    pub fn slice_root(&self, key: &str, stored: &StoredRecord) -> Result<Accepted<SliceRoot>> {
        self.accept(
            key,
            SLICE_ROOT_AAD,
            stored,
            |r, (id, root, access, time)| verify_slice_root(r, id, root, access, time),
            |r| s3_keys::slice_root(r.slice).map(str::to_owned),
        )
    }

    /// Compare the stored root of `slice` with `mark`.
    ///
    /// A root that does not pass the mark, and a missing one where a mark exists, are refused.
    pub fn check_root_mark(
        &self,
        slice: SharedSlice,
        found: Option<Accepted<SliceRoot>>,
        mark: Option<RootMark>,
    ) -> Result<Option<AcceptedRoot>> {
        let found_mark = found.as_ref().map(|root| RootMark::of(&root.record));
        if let Some(mark) = mark {
            if !found_mark.is_some_and(|found| found.passes(&mark)) {
                return Err(SpaceError::RootRolledBack {
                    space: self.space_name.clone(),
                    found: found_mark.map(Box::new),
                    mark: Box::new(NamedRootMark { slice, mark }),
                });
            }
        }
        Ok(found.map(AcceptedRoot))
    }

    /// Accept a commit-signing certificate.
    pub fn commit_cert(
        &self,
        key: &str,
        stored: &StoredRecord,
    ) -> Result<Accepted<CommitSigningCert>> {
        self.accept(
            key,
            COMMIT_CERT_AAD,
            stored,
            |r, (id, root, access, time)| verify_commit_signing_cert(r, id, root, access, time),
            |r| Some(s3_keys::commit_cert(self.keys, &r.cert_id)),
        )
    }

    /// Accept a commit attestation made under `cert`, which must have been accepted itself.
    pub fn attestation(
        &self,
        key: &str,
        stored: &StoredRecord,
        cert: &Accepted<CommitSigningCert>,
    ) -> Result<Accepted<CommitAttestation>> {
        self.accept(
            key,
            COMMIT_SIG_AAD,
            stored,
            |r, (_, _, access, time)| verify_commit_attestation(r, &cert.record, access, time),
            |r| Some(s3_keys::commit_sig(self.keys, &r.payload_blake3)),
        )
    }

    /// Accept a peer presence record. To connect to the peer, its grant must also be live now.
    pub fn peer_presence(
        &self,
        key: &str,
        stored: &StoredRecord,
    ) -> Result<Accepted<PeerPresence>> {
        self.accept(
            key,
            PEER_PRESENCE_AAD,
            stored,
            |r, (id, root, access, time)| verify_peer_presence(r, id, root, access, time),
            |r| Some(s3_keys::peer_presence(self.keys, &r.endpoint_id)),
        )
    }

    /// Accept a Git ref lock. A lock that is refused still blocks until it has aged.
    pub fn git_lock(&self, stored: &StoredRecord) -> Result<Accepted<GitRefLock>> {
        self.accept(
            s3_keys::git_lock(),
            GIT_LOCK_AAD,
            stored,
            |r, (id, root, access, time)| verify_git_ref_lock(r, id, root, access, time),
            |_| Some(s3_keys::git_lock().to_owned()),
        )
    }
}

/// Add the object key and the repair command to a refusal that has neither.
fn name_refused_record(key: &str, err: SpaceError) -> SpaceError {
    match err {
        SpaceError::Unauthorized { reason } => SpaceError::Unauthorized {
            reason: format!(
                "record '{key}' refused: {reason}; check the Space with `kleya space recover`"
            ),
        },
        other => other,
    }
}

/// Decrypt and decode the sealed record at `key` without judging it.
pub fn open_record<T: DeserializeOwned>(
    keys: &SpaceDomainKeys,
    key: &str,
    aad: &[u8],
    bytes: &[u8],
) -> Result<T> {
    let env: SealedEnvelope =
        serde_json::from_slice(bytes).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to decode SealedEnvelope at '{key}': {e}"),
        })?;
    open_envelope(keys, aad, &env)
}

/// Seal `value` into a fresh-salt envelope ready to be stored.
pub fn seal_record<T: Serialize>(keys: &SpaceDomainKeys, aad: &[u8], value: &T) -> Result<Vec<u8>> {
    let env = seal_envelope(keys, aad, value)?;
    serde_json::to_vec(&env).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode SealedEnvelope: {e}"),
    })
}

/// Store one sealed record, limited to `RECORD_PUT_TIMEOUT_SECONDS` including retries.
///
/// When the outcome is unclear, because the request timed out or a repeated request may have
/// found its own first attempt, the record is read back. The write counts as done only if the
/// store holds exactly the bytes that were sent; every envelope has a fresh salt, so equal bytes
/// carry the same signature and could not have come from another write.
///
/// `PreconditionFailed` and `AlreadyExists` mean that the store holds something else, which
/// `condition` rules out. If that cannot be seen, the result is `Storage`: the record may be
/// stored, or may still arrive.
pub async fn put_record(
    store: &dyn ObjectStore,
    key: &str,
    body: Vec<u8>,
    condition: PutCondition,
) -> Result<String> {
    assert_ne!(key, "");
    let limit = Duration::from_secs(RECORD_PUT_TIMEOUT_SECONDS);
    let sent = body.clone();
    let put = store.put(key, body, condition.clone());
    let refusal = match tokio::time::timeout(limit, put).await {
        Ok(Err(e @ (SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. }))) => {
            Some(e)
        }
        Ok(done) => return done,
        Err(_) => None,
    };
    let found = match tokio::time::timeout(limit, store.get_record(key)).await {
        Ok(Ok(Some(stored))) if stored.bytes == sent => return Ok(stored.etag),
        Ok(found) => found,
        Err(_) => Err(late("reading it back")),
    };
    let Some(refusal) = refusal else {
        return Err(unclear(key, &late("writing it")));
    };
    match found {
        Ok(stored) if explains_refusal(&condition, stored.as_ref()) => Err(refusal),
        Ok(_) => Err(unclear(key, &refusal)),
        // An object that is empty or came in several parts is not the one that was sent.
        Err(SpaceError::RecordTimeRejected { .. } | SpaceError::Serialization { .. }) => {
            Err(refusal)
        }
        Err(err) => Err(unclear(key, &err)),
    }
}

/// Whether a store that holds `found` has to refuse a write under `condition`.
fn explains_refusal(condition: &PutCondition, found: Option<&StoredRecord>) -> bool {
    match condition {
        PutCondition::Unconditional => false,
        PutCondition::IfNoneMatchStar => found.is_some(),
        PutCondition::IfMatch(etag) => found.is_none_or(|stored| stored.etag != *etag),
    }
}

fn late(what: &str) -> SpaceError {
    let reason = format!("{what} took longer than {RECORD_PUT_TIMEOUT_SECONDS} s");
    let late = std::io::Error::new(std::io::ErrorKind::TimedOut, reason);
    SpaceError::storage("object-store", late)
}

/// The error of a write that may have taken effect or may still do so.
fn unclear(key: &str, why: &SpaceError) -> SpaceError {
    let reason = format!("it is not known whether '{key}' was stored: {why}");
    SpaceError::storage("object-store", std::io::Error::other(reason))
}

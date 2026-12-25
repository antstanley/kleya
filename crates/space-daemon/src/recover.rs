//! Worker side of `kleya space recover`.
//!
//! Checks every stored record against the rules for stored records, and the snapshots they name
//! for completeness, and accepts copied buckets. `repair` replaces a lease that fails.

use crate::{
    complete::{missing_chunks, read_snapshot_object},
    lease_marks::JointMarks,
    records::{put_sealed, StoredManifest, MANIFEST_AAD},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
    worker::list_records,
};
use space_core::{
    authority::{open_record, Accepted, NamedSnapshot, RecordAuthority, COMMIT_SIG_AAD, LEASE_AAD},
    crypto::{s3_keys, verify_space_manifest},
    limits::{RECOVER_FAILURES_MAX, RECOVER_FAILURE_KEYS_BYTES_MAX},
    merkle::SnapshotBundle,
    model::{
        worker::{LeaseFailureReason, RecordFailure, RecordFailureReason, WorkerResponse},
        Blake3Digest, CommitAttestation, CommitSigningCert, SharedSlice, SpaceManifest,
        StoreCopyWindow, WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectStore, PutCondition, StoredRecord},
    snapshot_parts::StoredSnapshot,
    RecordTimeReason, Result, SpaceError,
};
use std::collections::{BTreeMap, BTreeSet};

/// What every `recover` request works with.
pub struct RecoverContext<'a> {
    /// Object store of the Space.
    pub store: &'a dyn ObjectStore,
    /// Rules, keys and the copy windows of the stored manifest.
    pub authority: RecordAuthority<'a>,
    /// Lease marks of this host and of the access record.
    pub marks: JointMarks,
    /// Verified `manifest.sealed`, if there is one.
    pub manifest: Option<&'a StoredManifest>,
}

impl<'a> RecoverContext<'a> {
    fn require_manifest(&self) -> Result<&'a StoredManifest> {
        self.manifest.ok_or_else(|| SpaceError::Validation {
            reason: format!(
                "Space '{}' has no manifest.sealed; only a single workspace can be recovered, \
                 with --ws",
                self.authority.space_name
            ),
        })
    }
}

/// Record kinds that `recover-check` judges, in listing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Lease,
    Quarantine,
    OpHead,
    SliceRoot,
    CommitCert,
    Attestation,
    PeerPresence,
}

const KINDS: [(Kind, &str); 7] = [
    (Kind::Lease, "leases/"),
    (Kind::Quarantine, "quarantine/"),
    (Kind::OpHead, "refs/op_heads/"),
    (Kind::SliceRoot, "roots/"),
    (Kind::CommitCert, "commits/certs/"),
    (Kind::Attestation, "commits/sigs/"),
    (Kind::PeerPresence, "peers/"),
];

/// Why a record failed, and its storage time if a copy window would make it pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Failure {
    reason: RecordFailureReason,
    copied_at: Option<u64>,
}

impl Failure {
    const fn of(reason: RecordFailureReason) -> Self {
        Self {
            reason,
            copied_at: None,
        }
    }
}

/// Result of checking every record.
#[derive(Debug, Default)]
struct Findings {
    records_checked: u64,
    listed: Vec<RecordFailure>,
    listed_key_bytes: usize,
    failures_total: u64,
    window: Option<StoreCopyWindow>,
    /// Snapshots named by the records that passed.
    named: Vec<NamedBy>,
}

/// Snapshot named by an accepted record, for the check that it is complete.
#[derive(Debug)]
struct NamedBy {
    kind: Kind,
    key: String,
    snapshot: NamedSnapshot,
}

impl Findings {
    fn add(&mut self, key: &str, failure: Failure) {
        self.failures_total += 1;
        let key_bytes = self.listed_key_bytes + key.len();
        if self.listed.len() < RECOVER_FAILURES_MAX && key_bytes <= RECOVER_FAILURE_KEYS_BYTES_MAX {
            self.listed_key_bytes = key_bytes;
            self.listed.push(RecordFailure {
                key: key.to_owned(),
                reason: failure.reason,
            });
        }
        if let Some(at) = failure.copied_at {
            let window = self.window.get_or_insert(StoreCopyWindow {
                copied_after: at,
                copied_before: at,
            });
            window.copied_after = window.copied_after.min(at);
            window.copied_before = window.copied_before.max(at);
        }
    }

    fn into_report(self, stored: &StoredManifest) -> WorkerResponse {
        assert!(self.listed.len() <= RECOVER_FAILURES_MAX);
        assert!(self.failures_total > 0 || self.window.is_none());
        WorkerResponse::RecoverReport {
            records_checked: self.records_checked,
            failures: self.listed,
            failures_total: self.failures_total,
            proposed_window: self.window,
            manifest: Box::new(stored.manifest.clone()),
            manifest_etag: stored.etag.clone(),
        }
    }
}

/// Classify a refusal that no copy window would lift.
pub(crate) const fn reason_of(err: &SpaceError) -> RecordFailureReason {
    match err {
        SpaceError::RecordTimeRejected { reason, .. } => match reason {
            RecordTimeReason::Multipart => RecordFailureReason::Multipart,
            RecordTimeReason::OutsideValidity { .. } => RecordFailureReason::Grant,
            RecordTimeReason::Revoked { .. } => RecordFailureReason::Revoked,
            RecordTimeReason::Skew { .. } | RecordTimeReason::StoredTooLate { .. } => {
                RecordFailureReason::Time
            }
        },
        SpaceError::Unauthorized { .. } | SpaceError::GrantExpired { .. } => {
            RecordFailureReason::Grant
        }
        SpaceError::GrantRevoked { .. } => RecordFailureReason::Revoked,
        SpaceError::LeaseRolledBack { .. } | SpaceError::RootRolledBack { .. } => {
            RecordFailureReason::RolledBack
        }
        _ => RecordFailureReason::Invalid,
    }
}

/// Certificates that attestations refer to; many attestations share one.
type Certs = BTreeMap<Blake3Digest, std::result::Result<Accepted<CommitSigningCert>, Failure>>;

struct Checker<'a> {
    store: &'a dyn ObjectStore,
    authority: RecordAuthority<'a>,
    marks: &'a JointMarks,
}

impl Checker<'_> {
    async fn check_all(&self) -> Result<Findings> {
        let mut findings = Findings::default();
        let mut certs = Certs::new();
        let mut found_keys = BTreeSet::new();
        let mut missing = self.marks.lease_keys();
        let roots = self.marks.roots();
        missing.extend(roots.named().map(|root| root.slice.root_key().to_owned()));
        for (kind, prefix) in KINDS {
            for key in list_records(self.store, prefix).await? {
                let found = self.check_one(kind, &key, &mut certs, &mut findings);
                if found.await? {
                    missing.remove(&key);
                    found_keys.insert(key);
                }
            }
        }
        // Refs without the list of their objects: it was lost, whether this host knows it or not.
        let [union_cas, coord] = SharedSlice::ALL.map(SharedSlice::root_key);
        if found_keys.contains(coord) && !found_keys.contains(union_cas) {
            missing.insert(union_cas.to_owned());
        }
        for key in missing {
            findings.add(&key, Failure::of(RecordFailureReason::RolledBack));
        }
        Ok(findings)
    }

    /// Read one record, or the reason why it cannot be read as one. `Ok(None)` if it is gone.
    ///
    /// The store lists every key, also one that no Space would use and that the adapter refuses
    /// to request. Such an object fails like any other and does not end the check.
    async fn read(&self, key: &str) -> Result<Option<std::result::Result<StoredRecord, Failure>>> {
        match self.store.get_record(key).await {
            Ok(stored) => Ok(stored.map(Ok)),
            Err(
                e @ (SpaceError::RecordTimeRejected { .. }
                | SpaceError::Serialization { .. }
                | SpaceError::Validation { .. }),
            ) => Ok(Some(Err(Failure::of(reason_of(&e))))),
            Err(e) => Err(e),
        }
    }

    /// Judge the record at `key`. Returns whether there still is one.
    async fn check_one(
        &self,
        kind: Kind,
        key: &str,
        certs: &mut Certs,
        findings: &mut Findings,
    ) -> Result<bool> {
        // A record that was deleted since it was listed is not a failure.
        let Some(read) = self.read(key).await? else {
            return Ok(false);
        };
        findings.records_checked += 1;
        let outcome = match (kind, read) {
            (_, Err(failure)) => Err(failure),
            (Kind::Attestation, Ok(stored)) => {
                let checked = self.check_attestation(key, &stored, certs).await?;
                checked.map(|()| None)
            }
            (_, Ok(stored)) => {
                let judged = self.judge(&stored, |authority| {
                    self.accept(authority, kind, key, &stored)
                });
                if kind == Kind::Lease && judged.is_err() {
                    self.name_workspace(key, &stored);
                }
                judged
            }
        };
        match outcome {
            Ok(Some(snapshot)) => findings.named.push(NamedBy {
                kind,
                key: key.to_owned(),
                snapshot,
            }),
            Ok(None) => {}
            Err(failure) => findings.add(key, failure),
        }
        Ok(true)
    }

    /// Check that the snapshot of every record that passed is completely stored. Of a
    /// quarantine record only the `.snap` objects have to be there.
    async fn check_completeness(&self, findings: &mut Findings) -> Result<()> {
        let mut opened = Vec::new();
        let mut wanted = BTreeSet::new();
        for named in std::mem::take(&mut findings.named) {
            let digest = named.snapshot.digest();
            if *digest == empty_workspace_digest() {
                continue;
            }
            if named.kind == Kind::Quarantine && self.has_objects(&named.snapshot).await? {
                continue;
            }
            let Some(chunks) = self.chunks_of(&named.snapshot).await? else {
                add_incomplete(findings, &named);
                continue;
            };
            wanted.extend(chunks.iter().copied());
            opened.push((named, chunks));
        }
        let missing = missing_chunks(self.store, self.authority.keys, wanted).await?;
        for (named, chunks) in &opened {
            if !chunks.is_disjoint(&missing) {
                add_incomplete(findings, named);
            }
        }
        Ok(())
    }

    /// Whether a snapshot can be read and each of its parts is there.
    async fn has_objects(&self, named: &NamedSnapshot) -> Result<bool> {
        let Some(bundle) = self.open(named).await? else {
            return Ok(false);
        };
        for part in bundle.header.all_parts() {
            if read_snapshot_object(self.store, part).await?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn open(&self, named: &NamedSnapshot) -> Result<Option<SnapshotBundle>> {
        let bytes = read_snapshot_object(self.store, named.digest()).await?;
        let open = |bytes: Vec<u8>| open_named_snapshot(&self.authority, named, None, &bytes).ok();
        Ok(bytes.and_then(open))
    }

    /// The chunks of a snapshot and its parts, or `None` if one of them cannot be read, or if they
    /// are not what the snapshot of a workspace says.
    async fn chunks_of(&self, named: &NamedSnapshot) -> Result<Option<BTreeSet<Blake3Digest>>> {
        let Some(top) = self.open(named).await? else {
            return Ok(None);
        };
        let mut chunks = top.chunk_digests();
        let parts = named.parts(&top.header);
        let mut stored = if named.workspace().is_some() {
            let Ok(stored) = StoredSnapshot::new(top) else {
                return Ok(None);
            };
            Some(stored)
        } else {
            None
        };
        for named in parts {
            let Some(part) = self.open(&named).await? else {
                return Ok(None);
            };
            chunks.append(&mut part.chunk_digests());
            let added = stored.as_mut().map(|it| it.add(*named.digest(), part));
            if added.is_some_and(|added| added.is_err()) {
                return Ok(None);
            }
        }
        let is_whole = stored.is_none_or(|stored| stored.whole().is_ok());
        Ok(is_whole.then_some(chunks))
    }

    /// Say on stderr which workspace a refused lease is for: its key holds only a keyed hash.
    fn name_workspace(&self, key: &str, stored: &StoredRecord) {
        let opened: Result<WorkspaceLease> =
            open_record(self.authority.keys, key, LEASE_AAD, &stored.bytes);
        if let Ok(lease) = opened {
            tracing::warn!(workspace = %lease.workspace, key, "lease refused");
        }
    }

    /// Judge a record as it is, and if it fails, as if its bucket had been copied.
    ///
    /// The second look is not for a record whose own time agrees with the store's and that came
    /// after its writer's revocation: that is no sign of a copy, and a copy window would let the
    /// writer back in.
    fn judge<T>(
        &self,
        stored: &StoredRecord,
        accept: impl Fn(&RecordAuthority<'_>) -> Result<T>,
    ) -> std::result::Result<T, Failure> {
        match accept(&self.authority).map_err(|e| reason_of(&e)) {
            Ok(accepted) => return Ok(accepted),
            Err(RecordFailureReason::Revoked) => {
                return Err(Failure::of(RecordFailureReason::Revoked));
            }
            Err(_) => {}
        }
        let as_copied = [StoreCopyWindow {
            copied_after: stored.stored_at_unix,
            copied_before: stored.stored_at_unix,
        }];
        match accept(&self.authority.with_store_copies(&as_copied)) {
            Ok(_) => Err(Failure {
                reason: RecordFailureReason::Time,
                copied_at: Some(stored.stored_at_unix),
            }),
            Err(e) => Err(Failure::of(reason_of(&e))),
        }
    }

    fn accept(
        &self,
        authority: &RecordAuthority<'_>,
        kind: Kind,
        key: &str,
        stored: &StoredRecord,
    ) -> Result<Option<NamedSnapshot>> {
        match kind {
            Kind::Lease => {
                let found = authority.lease(key, stored)?;
                let workspace = found.record().workspace.clone();
                let mark = self.marks.mark(&workspace)?;
                let lease = authority.check_mark(&workspace, Some(found), mark)?;
                Ok(lease.map(|lease| lease.snapshot()))
            }
            Kind::Quarantine => {
                let record = authority.quarantine(key, stored)?;
                Ok(Some(NamedSnapshot::from(&record)))
            }
            Kind::SliceRoot => {
                let root = authority.slice_root(key, stored)?;
                let slice = SharedSlice::ALL.into_iter().find(|s| s.root_key() == key);
                let slice = slice.ok_or_else(|| SpaceError::Validation {
                    reason: format!("'{key}' is not the key of a root"),
                })?;
                let mark = self.marks.roots().get(slice);
                let root = authority.check_root_mark(slice, Some(root), mark)?;
                Ok(root.map(|root| root.snapshot()))
            }
            Kind::OpHead => authority.op_head(key, stored).map(|_| None),
            Kind::CommitCert => authority.commit_cert(key, stored).map(|_| None),
            Kind::PeerPresence => authority.peer_presence(key, stored).map(|_| None),
            Kind::Attestation => Err(SpaceError::Validation {
                reason: "an attestation is judged with its certificate".into(),
            }),
        }
    }

    /// Judge an attestation by its own storage time. A certificate that fails only because of
    /// time is reported itself, so it does not make its attestations fail as well.
    async fn check_attestation(
        &self,
        key: &str,
        stored: &StoredRecord,
        certs: &mut Certs,
    ) -> Result<std::result::Result<(), Failure>> {
        let opened: Result<CommitAttestation> =
            open_record(self.authority.keys, key, COMMIT_SIG_AAD, &stored.bytes);
        let Ok(attestation) = opened else {
            return Ok(Err(Failure::of(RecordFailureReason::Invalid)));
        };
        let cert_id = attestation.cert_id;
        if let std::collections::btree_map::Entry::Vacant(slot) = certs.entry(cert_id) {
            slot.insert(self.read_cert(&cert_id).await?);
        }
        let cert = match certs.get(&cert_id) {
            Some(Ok(cert)) => cert,
            Some(Err(failure)) => return Ok(Err(*failure)),
            None => return Ok(Err(Failure::of(RecordFailureReason::Invalid))),
        };
        let judged = self.judge(stored, |authority| authority.attestation(key, stored, cert));
        Ok(judged.map(drop))
    }

    async fn read_cert(
        &self,
        cert_id: &Blake3Digest,
    ) -> Result<std::result::Result<Accepted<CommitSigningCert>, Failure>> {
        let key = s3_keys::commit_cert(self.authority.keys, cert_id);
        let stored = match self.read(&key).await? {
            Some(Ok(stored)) => stored,
            Some(Err(failure)) => return Ok(Err(failure)),
            None => return Ok(Err(Failure::of(RecordFailureReason::Invalid))),
        };
        if let Ok(cert) = self.authority.commit_cert(&key, &stored) {
            return Ok(Ok(cert));
        }
        let as_copied = [StoreCopyWindow {
            copied_after: stored.stored_at_unix,
            copied_before: stored.stored_at_unix,
        }];
        let lenient = self.authority.with_store_copies(&as_copied);
        let accepted = lenient.commit_cert(&key, &stored);
        Ok(accepted.map_err(|e| Failure::of(reason_of(&e))))
    }
}

/// Report a record whose snapshot is not complete, and say on stderr which workspace it is for.
fn add_incomplete(findings: &mut Findings, named: &NamedBy) {
    if let Some(workspace) = named.snapshot.workspace() {
        tracing::warn!(%workspace, key = %named.key, "snapshot is not complete");
    }
    findings.add(&named.key, Failure::of(RecordFailureReason::Incomplete));
}

/// Check every record under the stored manifest, and that the snapshots they name are complete.
/// Changes nothing.
pub async fn recover_check(context: &RecoverContext<'_>) -> Result<WorkerResponse> {
    let stored = context.require_manifest()?;
    let checker = Checker {
        store: context.store,
        authority: context.authority,
        marks: &context.marks,
    };
    let mut findings = checker.check_all().await?;
    checker.check_completeness(&mut findings).await?;
    Ok(findings.into_report(stored))
}

/// Replace the manifest with `manifest`, which has a copy window added, if every record passes
/// under it. Otherwise report what fails and change nothing. Whether snapshots are complete is
/// not checked, so that a damaged one does not hold up the rest of the bucket.
pub async fn recover_copied(
    context: &RecoverContext<'_>,
    manifest: &SpaceManifest,
    if_match: &str,
) -> Result<WorkerResponse> {
    let stored = context.require_manifest()?;
    let changed = || SpaceError::Conflict {
        reason: "manifest.sealed was replaced while it was being recovered; run the command again"
            .into(),
    };
    if stored.etag != if_match {
        return Err(changed());
    }
    let keys = context.authority.keys;
    verify_space_manifest(manifest, &context.authority.space_id, keys)?;
    let checker = Checker {
        store: context.store,
        authority: context.authority.with_store_copies(&manifest.store_copies),
        marks: &context.marks,
    };
    let findings = checker.check_all().await?;
    if findings.failures_total > 0 {
        return Ok(findings.into_report(stored));
    }
    let replace = put_sealed(
        context.store,
        keys,
        s3_keys::manifest(),
        MANIFEST_AAD,
        manifest,
        PutCondition::IfMatch(if_match.to_owned()),
    );
    match replace.await {
        Ok(_) => Ok(WorkerResponse::Ok),
        Err(SpaceError::PreconditionFailed { .. }) => Err(changed()),
        Err(e) => Err(e),
    }
}

/// The stored lease of a workspace, judged by every rule except the marks and completeness.
pub(crate) struct ExaminedLease {
    /// The lease, or why it is refused.
    pub(crate) found: std::result::Result<Accepted<WorkspaceLease>, LeaseFailureReason>,
    /// `ETag` of the object that was examined, if there is one.
    pub(crate) etag: Option<String>,
}

impl ExaminedLease {
    /// Condition that ties a replacement to exactly the object that was examined.
    pub(crate) fn condition(&self) -> PutCondition {
        let etag = self.etag.clone();
        etag.map_or(PutCondition::IfNoneMatchStar, PutCondition::IfMatch)
    }
}

/// Read and judge the stored lease of `workspace`.
pub(crate) async fn examine_lease(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    workspace: &WorkspaceName,
) -> Result<ExaminedLease> {
    let key = s3_keys::workspace_lease(authority.keys, workspace);
    // Read first, so that an object written after this never matches the ETag taken from it.
    let object = store.get(&key).await?;
    let examined = match store.get_record(&key).await {
        Ok(Some(stored)) => ExaminedLease {
            found: authority
                .lease(&key, &stored)
                .map_err(|e| reason_of(&e).into()),
            etag: Some(stored.etag),
        },
        Ok(None) => ExaminedLease {
            found: Err(LeaseFailureReason::Missing),
            etag: None,
        },
        // The object is no record at all, but its ETag still protects a concurrent write.
        Err(e @ (SpaceError::RecordTimeRejected { .. } | SpaceError::Serialization { .. })) => {
            ExaminedLease {
                found: Err(reason_of(&e).into()),
                etag: object.map(|object| object.etag),
            }
        }
        Err(e) => return Err(e),
    };
    assert!(examined.found.is_err() || examined.etag.is_some());
    Ok(examined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_most_1000_failures_are_listed_and_all_are_counted() {
        let mut findings = Findings::default();
        for n in 0..=RECOVER_FAILURES_MAX {
            let at = 500 + n as u64;
            let failure = Failure {
                reason: RecordFailureReason::Time,
                copied_at: Some(at),
            };
            findings.add(&format!("peers/{n}.sealed"), failure);
        }
        assert_eq!(findings.listed.len(), RECOVER_FAILURES_MAX);
        assert_eq!(findings.failures_total, 1_001);
        let window = findings.window.unwrap();
        assert_eq!((window.copied_after, window.copied_before), (500, 1_500));

        let mut findings = Findings::default();
        let failure = Failure::of(RecordFailureReason::Invalid);
        findings.add(&"k".repeat(RECOVER_FAILURE_KEYS_BYTES_MAX), failure);
        findings.add("k", failure);
        assert_eq!((findings.listed.len(), findings.failures_total), (1, 2));
        assert_eq!(findings.window, None);
    }
}

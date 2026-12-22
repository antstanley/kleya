//! Worker side of `kleya space recover`.
//!
//! Checks every stored record against the rules for stored records, accepts copied buckets, and
//! publishes a lease for a workspace whose stored lease is refused or missing.

use crate::{
    lease_marks::LeaseMarksFile,
    records::{put_sealed, StoredManifest, MANIFEST_AAD},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
    worker::{list_records, lock_signer},
};
use space_core::{
    authority::{open_record, Accepted, NamedSnapshot, RecordAuthority, COMMIT_SIG_AAD, LEASE_AAD},
    crypto::{s3_keys, verify_space_manifest},
    leases::{GitRefLockManager, RecoveredLease, WorkspaceLeaseManager},
    limits::{RECOVER_FAILURES_MAX, RECOVER_FAILURE_KEYS_BYTES_MAX},
    model::{
        worker::{
            RecordFailure, RecordFailureReason, RecoveredSource, WorkerLockAuthority,
            WorkerResponse,
        },
        Blake3Digest, CommitAttestation, CommitSigningCert, LeaseMark, LeaseMode, SpaceManifest,
        StoreCopyWindow, VcsMode, WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectStore, PutCondition, StoredRecord},
    RecordTimeReason, Result, SpaceError,
};
use std::collections::{BTreeMap, BTreeSet};

/// What every `recover` request works with.
pub struct RecoverContext<'a> {
    /// Object store of the Space.
    pub store: &'a dyn ObjectStore,
    /// Rules, keys and the copy windows of the stored manifest.
    pub authority: RecordAuthority<'a>,
    /// Lease marks of this host.
    pub marks: LeaseMarksFile,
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
const fn reason_of(err: &SpaceError) -> RecordFailureReason {
    match err {
        SpaceError::RecordTimeRejected { reason, .. } => match reason {
            RecordTimeReason::Multipart => RecordFailureReason::Multipart,
            RecordTimeReason::OutsideValidity { .. } => RecordFailureReason::Grant,
            RecordTimeReason::Skew { .. } | RecordTimeReason::StoredTooLate { .. } => {
                RecordFailureReason::Time
            }
        },
        SpaceError::Unauthorized { .. } | SpaceError::GrantExpired { .. } => {
            RecordFailureReason::Grant
        }
        SpaceError::LeaseRolledBack { .. } => RecordFailureReason::RolledBack,
        _ => RecordFailureReason::Invalid,
    }
}

/// Certificates that attestations refer to; many attestations share one.
type Certs = BTreeMap<Blake3Digest, std::result::Result<Accepted<CommitSigningCert>, Failure>>;

struct Checker<'a> {
    store: &'a dyn ObjectStore,
    authority: RecordAuthority<'a>,
    marks: &'a LeaseMarksFile,
}

impl Checker<'_> {
    async fn check_all(&self) -> Result<Findings> {
        let mut findings = Findings::default();
        let mut certs = Certs::new();
        let mut missing_leases: BTreeSet<String> = self.marks.lease_keys().into_iter().collect();
        for (kind, prefix) in KINDS {
            for key in list_records(self.store, prefix).await? {
                let found = self.check_one(kind, &key, &mut certs, &mut findings);
                if found.await? {
                    missing_leases.remove(&key);
                }
            }
        }
        self.check_git_refs(&mut findings).await?;
        for key in missing_leases {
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
            (Kind::Attestation, Ok(stored)) => self.check_attestation(key, &stored, certs).await?,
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
        if let Err(failure) = outcome {
            findings.add(key, failure);
        }
        Ok(true)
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
    fn judge<T>(
        &self,
        stored: &StoredRecord,
        accept: impl Fn(&RecordAuthority<'_>) -> Result<T>,
    ) -> std::result::Result<T, Failure> {
        if let Ok(accepted) = accept(&self.authority) {
            return Ok(accepted);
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
    ) -> Result<()> {
        match kind {
            Kind::Lease => {
                let found = authority.lease(key, stored)?;
                let workspace = found.record().workspace.clone();
                let mark = self.marks.mark(&workspace)?;
                authority
                    .check_mark(&workspace, Some(found), mark)
                    .map(drop)
            }
            Kind::Quarantine => authority.quarantine(key, stored).map(drop),
            Kind::OpHead => authority.op_head(key, stored).map(drop),
            Kind::SliceRoot => authority.slice_root(key, stored).map(drop),
            Kind::CommitCert => authority.commit_cert(key, stored).map(drop),
            Kind::PeerPresence => authority.peer_presence(key, stored).map(drop),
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

    async fn check_git_refs(&self, findings: &mut Findings) -> Result<()> {
        let key = s3_keys::git_refs_snap();
        let Some(read) = self.read(key).await? else {
            return Ok(());
        };
        findings.records_checked += 1;
        let outcome = read.and_then(|stored| {
            self.judge(&stored, |authority| authority.git_refs(&stored))
                .map(drop)
        });
        if let Err(failure) = outcome {
            findings.add(key, failure);
        }
        Ok(())
    }
}

/// Check every record under the stored manifest. Changes nothing.
pub async fn recover_check(context: &RecoverContext<'_>) -> Result<WorkerResponse> {
    let stored = context.require_manifest()?;
    let checker = Checker {
        store: context.store,
        authority: context.authority,
        marks: &context.marks,
    };
    Ok(checker.check_all().await?.into_report(stored))
}

/// Replace the manifest with `manifest`, which has a copy window added, if every record passes
/// under it. Otherwise report what fails and change nothing.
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

/// Publish a lease for the workspace of `lock` if the stored one is missing, cannot be verified,
/// or does not pass the marks.
///
/// # Panics
///
/// If the published lease does not pass the marks it was made from, which is a bug.
pub async fn recover_lease(
    context: &RecoverContext<'_>,
    lock: &WorkerLockAuthority,
    given: Option<LeaseMark>,
) -> Result<WorkerResponse> {
    let signer = lock_signer(lock)?;
    let locks = GitRefLockManager::new(context.authority, context.store);
    let grant = Some(lock.grant.clone());
    locks
        .acquire(&signer, grant.clone(), lock.member, &lock.workspace)
        .await?;
    let outcome = async {
        let host = context.marks.mark(&lock.workspace)?;
        let mark = newer_mark(host, given);
        let Some(repair) = plan_repair(context, &lock.workspace, mark).await? else {
            return Ok(WorkerResponse::Ok);
        };
        let leases = WorkspaceLeaseManager::new(context.authority, context.store, &context.marks);
        let recovered = RecoveredLease {
            workspace: &lock.workspace,
            epoch: repair.epoch,
            mode: repair
                .replaced
                .as_ref()
                .map_or(LeaseMode::Strict, |l| l.mode),
            vcs: repair.vcs,
            root_snapshot: repair.root_snapshot,
            replaced: repair.replaced.as_ref(),
            condition: repair.condition,
        };
        let written = leases.publish_recovered(&signer, grant, recovered).await?;
        assert!(mark.is_some_and(|mark| written.mark().passes(&mark)));
        Ok(WorkerResponse::LeaseRecovered {
            workspace: lock.workspace.clone(),
            epoch: written.lease().epoch,
            root_snapshot: written.lease().root_snapshot,
            source: repair.source,
        })
    }
    .await;
    let _ = locks.release().await;
    outcome
}

/// The newer mark, or the given one if neither is newer.
const fn newer_mark(host: Option<LeaseMark>, given: Option<LeaseMark>) -> Option<LeaseMark> {
    match (host, given) {
        (Some(host), Some(given)) if host.is_newer_than(&given) => Some(host),
        (_, Some(given)) => Some(given),
        (host, None) => host,
    }
}

struct Repair {
    epoch: u64,
    root_snapshot: Blake3Digest,
    source: RecoveredSource,
    vcs: VcsMode,
    replaced: Option<WorkspaceLease>,
    condition: PutCondition,
}

/// Decide what to publish, or `None` if the stored lease already passes.
async fn plan_repair(
    context: &RecoverContext<'_>,
    workspace: &WorkspaceName,
    mark: Option<LeaseMark>,
) -> Result<Option<Repair>> {
    let authority = &context.authority;
    let (found, condition) = examine_lease(context, workspace).await?;
    if found.is_some() {
        let checked = authority.check_mark(workspace, found.clone(), mark);
        if checked.is_ok() {
            return Ok(None);
        }
    }
    let mark = mark.ok_or_else(|| SpaceError::Validation {
        reason: format!(
            "this host has no lease mark for workspace '{workspace}'; pass the mark from the \
             message of the host that refused the lease with --mark"
        ),
    })?;
    let from_mark = NamedSnapshot::from_mark(workspace, &mark);
    let from_store = found.as_ref().map(NamedSnapshot::from);
    let (snapshot, source) = if snapshot_verifies(context, &from_mark).await? {
        (mark.root_snapshot, RecoveredSource::Mark)
    } else {
        match from_store {
            Some(named) if snapshot_verifies(context, &named).await? => {
                (*named.digest(), RecoveredSource::Store)
            }
            _ => {
                return Err(SpaceError::Validation {
                    reason: format!(
                        "no usable snapshot for workspace '{workspace}': neither the one of the \
                         mark nor one of an acceptable stored lease can be read and verified"
                    ),
                });
            }
        }
    };
    let epoch = mark
        .epoch
        .checked_add(1)
        .ok_or_else(|| SpaceError::Validation {
            reason: "workspace lease epoch overflow".into(),
        })?;
    let replaced = found.map(Accepted::into_record);
    let manifest_vcs = context.manifest.map(|stored| stored.manifest.vcs);
    let stored_vcs = replaced.as_ref().map(|lease| lease.vcs);
    Ok(Some(Repair {
        epoch,
        root_snapshot: snapshot,
        source,
        vcs: stored_vcs.or(manifest_vcs).unwrap_or(VcsMode::Git),
        replaced,
        condition,
    }))
}

/// Read the stored lease. Returns it if it passes the rules for stored records, marks aside, and
/// the condition that ties a replacement to exactly the object that was examined.
async fn examine_lease(
    context: &RecoverContext<'_>,
    workspace: &WorkspaceName,
) -> Result<(Option<Accepted<WorkspaceLease>>, PutCondition)> {
    let key = s3_keys::workspace_lease(context.authority.keys, workspace);
    // Read first, so that an object written after this never matches the ETag taken from it.
    let object = context.store.get(&key).await?;
    match context.store.get_record(&key).await {
        Ok(Some(stored)) => {
            let found = context.authority.lease(&key, &stored).ok();
            Ok((found, PutCondition::IfMatch(stored.etag)))
        }
        Ok(None) => Ok((None, PutCondition::IfNoneMatchStar)),
        // The object is no record at all, but its ETag still protects a concurrent write.
        Err(SpaceError::RecordTimeRejected { .. } | SpaceError::Serialization { .. }) => {
            let condition = object.map_or(PutCondition::IfNoneMatchStar, |object| {
                PutCondition::IfMatch(object.etag)
            });
            Ok((None, condition))
        }
        Err(e) => Err(e),
    }
}

/// Whether the named snapshot can be loaded. The empty workspace has no object to check.
async fn snapshot_verifies(context: &RecoverContext<'_>, named: &NamedSnapshot) -> Result<bool> {
    if *named.digest() == empty_workspace_digest() {
        return Ok(true);
    }
    let key = s3_keys::snapshot(named.digest());
    let Some(object) = context.store.get(&key).await? else {
        return Ok(false);
    };
    Ok(open_named_snapshot(&context.authority, named, &object.bytes).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(epoch: u64, updated_at: u64, snapshot: u8) -> LeaseMark {
        LeaseMark {
            epoch,
            updated_at,
            root_snapshot: Blake3Digest::from_bytes([snapshot; 32]),
        }
    }

    #[test]
    fn the_newer_mark_wins_and_the_given_one_if_neither_is_newer() {
        let host = mark(4, 100, 1);
        for (given, wins) in [
            (mark(5, 1, 2), true),
            (mark(4, 101, 2), true),
            (mark(4, 100, 2), true),
            (mark(4, 99, 2), false),
            (mark(3, 900, 2), false),
        ] {
            let expected = if wins { given } else { host };
            assert_eq!(newer_mark(Some(host), Some(given)), Some(expected));
        }
        assert_eq!(newer_mark(Some(host), None), Some(host));
        assert_eq!(newer_mark(None, Some(host)), Some(host));
        assert_eq!(newer_mark(None, None), None);
    }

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

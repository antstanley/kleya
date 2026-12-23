//! `kleya space recover --ws`: plan a new lease for a workspace whose stored lease fails, and
//! write it once the operator has confirmed the plan.
//!
//! The question may stay open for any time, and until the lease is written nothing may name the
//! chosen snapshot. The plan is therefore made again under `refs/git_lock.sealed`, and only the
//! plan that was confirmed is carried out.

use crate::{
    complete::{missing_chunks, read_snapshot_object},
    git_lock::LockedStore,
    lease_marks::newer_mark,
    packlets::parse_digest_key,
    recover::{examine_lease, ExaminedLease, RecoverContext},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
    worker::{escape_control, lock_signer},
};
use space_core::{
    authority::{AcceptedLease, NamedSnapshot},
    crypto::{
        canonical_cbor, s3_keys, sign_snapshot_header, HybridSigningKeyPair, SpaceDomainKeys,
    },
    leases::{RecoveredLease, WorkspaceLeaseManager},
    limits::{
        FLUSH_COMMIT_SECONDS_MAX, RECORD_TIME_SKEW_SECONDS, RECOVER_LOST_BYTES_MAX,
        RECOVER_LOST_FILES_MAX,
    },
    merkle::{encode_snapshot, SnapshotBundle},
    model::{
        worker::{
            ConfirmedPlan, LeaseFailureReason, NewerSnapshot, PlanSource, RecoverPlan,
            RecoveredSource, WorkerLockAuthority, WorkerResponse,
        },
        Blake3Digest, IrohEndpointId, LeaseMark, LeaseMode, SliceKind, SnapshotHeader, VcsMode,
        WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectMeta, ObjectStore, PutCondition},
    record_time::{RecordTime, StoreTime},
    Result, SpaceError,
};
use std::collections::{BTreeMap, BTreeSet};

/// What the operator asked for.
pub struct RepairRequest<'a> {
    /// Workspace to repair.
    pub workspace: &'a WorkspaceName,
    /// Value of `--mark`.
    pub given: Option<LeaseMark>,
    /// Value of `--accept-loss`.
    pub accept_loss: bool,
}

/// Say what a repair would do, and change nothing.
pub async fn plan_lease_repair(
    context: &RecoverContext<'_>,
    request: &RepairRequest<'_>,
) -> Result<WorkerResponse> {
    let planner = Planner {
        store: context.store,
        context,
        request,
    };
    Ok(match planner.make_plan().await? {
        Some(plan) => WorkerResponse::RecoverPlan(Box::new(plan.reply)),
        None => WorkerResponse::Ok,
    })
}

/// Carry out the plan that the operator confirmed, if it still is the plan.
pub async fn repair_lease(
    context: &RecoverContext<'_>,
    request: &RepairRequest<'_>,
    lock: &WorkerLockAuthority,
    confirmed: &ConfirmedPlan,
) -> Result<WorkerResponse> {
    assert_eq!(lock.workspace, *request.workspace);
    let signer = lock_signer(lock)?;
    let locked = LockedStore::acquire(context.store, context.authority, &signer, lock).await?;
    let planner = Planner {
        store: &locked,
        context,
        request,
    };
    let outcome = planner.carry_out(&signer, lock, confirmed).await;
    locked.release().await;
    // Whatever goes wrong from here on, the command can be repeated.
    outcome.map_err(|err| match err {
        SpaceError::Storage { .. } | SpaceError::Io(_) => err,
        other => unsettled(&other.to_string()),
    })
}

fn unsettled(reason: &str) -> SpaceError {
    SpaceError::Io(std::io::Error::other(escape_control(reason)))
}

/// Header fields that order snapshots and tell the operator what they are.
#[derive(Debug, Clone, Copy)]
struct Origin {
    epoch: u64,
    created_at: u64,
    author: IrohEndpointId,
}

impl From<&SnapshotHeader> for Origin {
    fn from(header: &SnapshotHeader) -> Self {
        Self {
            epoch: header.epoch,
            created_at: header.created_at,
            author: header.author_endpoint,
        }
    }
}

/// Snapshot that the new lease could name. Its `.snap` object can be read and verified.
struct Candidate {
    digest: Blake3Digest,
    source: RecoveredSource,
    /// `None` for the empty workspace, which has no header.
    origin: Option<Origin>,
    /// Numbers of its chunks in the [`ChunkTable`].
    chunks: Vec<u32>,
    complete: bool,
}

/// Every chunk of the candidates once, under a number.
///
/// The snapshots of a workspace share most of their chunks, and there may be thousands of
/// snapshots with a hundred thousand chunks each.
#[derive(Default)]
struct ChunkTable(BTreeMap<Blake3Digest, u32>);

impl ChunkTable {
    fn numbers(&mut self, chunks: &BTreeSet<Blake3Digest>) -> Result<Vec<u32>> {
        let mut numbers = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let count = self.0.len();
            let next = u32::try_from(count).map_err(|_| SpaceError::PayloadTooLarge {
                kind: "chunks of a workspace",
                bytes: count,
                max: u32::MAX as usize,
            })?;
            numbers.push(*self.0.entry(*chunk).or_insert(next));
        }
        assert_eq!(numbers.len(), chunks.len());
        Ok(numbers)
    }

    /// Return the chunks that no packlet holds, and mark the candidates that need none of them
    /// as complete.
    async fn find_missing(
        self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
        candidates: &mut [Candidate],
    ) -> Result<BTreeSet<Blake3Digest>> {
        let wanted = self.0.keys().copied().collect();
        let missing = missing_chunks(store, keys, wanted).await?;
        let numbers = missing.iter().filter_map(|chunk| self.0.get(chunk));
        let numbers: BTreeSet<u32> = numbers.copied().collect();
        assert_eq!(numbers.len(), missing.len());
        for candidate in candidates {
            candidate.complete = !candidate.chunks.iter().any(|n| numbers.contains(n));
        }
        Ok(missing)
    }
}

impl Candidate {
    /// Order of the stored snapshots of a workspace. The empty workspace comes before them all.
    fn age_order(&self) -> Option<(u64, u64, Blake3Digest)> {
        let origin = self.origin.as_ref()?;
        Some((origin.epoch, origin.created_at, self.digest))
    }
}

/// What the store and the marks say about the workspace.
struct Evidence {
    lease: ExaminedLease,
    /// Marks of this host, of the access record, and the given one.
    marks: [Option<LeaseMark>; 3],
    /// Mark whose snapshot is tried first: the operator's choice counts, also if there is a
    /// newer one.
    first: Option<LeaseMark>,
    /// The newest of the marks.
    mark: Option<LeaseMark>,
    /// Whether the lease passes every rule except completeness.
    passes_marks: bool,
}

impl Evidence {
    fn failure(&self) -> LeaseFailureReason {
        match &self.lease.found {
            Err(reason) => *reason,
            Ok(_) if self.passes_marks => LeaseFailureReason::Incomplete,
            Ok(_) => LeaseFailureReason::RolledBack,
        }
    }

    fn accepted(&self) -> Option<&WorkspaceLease> {
        let found = self.lease.found.as_ref().ok();
        found.map(space_core::authority::Accepted::record)
    }

    /// Marks whose snapshots are tried before the one of the stored lease.
    ///
    /// The snapshot of the first can be gone, or come from a member that stored it after its
    /// grant was revoked. The next one that is not older than an acceptable lease then counts.
    fn marks_to_try(&self) -> Vec<LeaseMark> {
        let lease = self.accepted().map(LeaseMark::of);
        let is_newer = |mark: &LeaseMark| lease.is_none_or(|lease| mark.is_newer_than(&lease));
        let mut rest: Vec<LeaseMark> = self.marks.into_iter().flatten().collect();
        rest.retain(|mark| Some(*mark) != self.first && is_newer(mark));
        rest.sort_by_key(|mark| std::cmp::Reverse((mark.epoch, mark.updated_at)));
        let marks: Vec<LeaseMark> = self.first.into_iter().chain(rest).collect();
        assert!(marks.len() <= self.marks.len());
        marks
    }

    /// One above every epoch the workspace is known to have reached.
    fn next_epoch(&self, snapshots: [Option<u64>; 2]) -> Result<u64> {
        let mark = self.mark.map(|mark| mark.epoch);
        let lease = self.accepted().map(|lease| lease.epoch);
        let known = [mark, lease].into_iter().chain(snapshots).flatten();
        let highest = known.max().unwrap_or_default();
        assert!(highest > 0, "there is a mark or an acceptable lease");
        highest
            .checked_add(1)
            .ok_or_else(|| SpaceError::Validation {
                reason: "workspace lease epoch overflow".into(),
            })
    }

    /// One second after every mark and acceptable lease.
    fn after_all_updates(&self) -> u64 {
        let marks = self.marks.into_iter().flatten();
        let lease = self.accepted().map(LeaseMark::of);
        let latest = marks.chain(lease).map(|mark| mark.updated_at).max();
        latest.unwrap_or_default().saturating_add(1)
    }
}

/// A plan, with what is needed to carry it out.
struct Plan {
    reply: RecoverPlan,
    epoch: u64,
    evidence: Evidence,
    /// Snapshot to restore, and whether all its chunks are stored.
    base: Option<(Blake3Digest, RecoveredSource, bool)>,
    missing: BTreeSet<Blake3Digest>,
}

struct Planner<'a> {
    /// The store of `context`, locked while the plan is carried out.
    store: &'a dyn ObjectStore,
    context: &'a RecoverContext<'a>,
    request: &'a RepairRequest<'a>,
}

impl Planner<'_> {
    /// Decide what to do, or return `None` if the stored lease passes.
    ///
    /// The question and the repair both use this function, so that comparing their results
    /// cannot leave out a case.
    async fn make_plan(&self) -> Result<Option<Plan>> {
        let evidence = self.gather_evidence().await?;
        let mut chunks = ChunkTable::default();
        let mut candidates = self.find_candidates(&evidence, &mut chunks).await?;
        let keys = self.context.authority.keys;
        let missing = chunks.find_missing(self.store, keys, &mut candidates);
        let missing = missing.await?;
        let stored = candidates
            .iter()
            .find(|c| c.source == RecoveredSource::Store);
        if evidence.passes_marks && stored.is_some_and(|lease| lease.complete) {
            return Ok(None);
        }

        let accept_loss = self.request.accept_loss;
        let base = candidates.iter().find(|c| c.complete || accept_loss);
        let base_order = base.and_then(Candidate::age_order);
        let after_base = |c: &&Candidate| base.is_none() || c.age_order() > base_order;
        let newer = candidates.iter().filter(|c| c.complete).filter(after_base);
        let newer = newer.max_by_key(|c| c.age_order());
        let damaged = base.filter(|c| !c.complete).or_else(|| {
            let mut later = candidates.iter().filter(after_base);
            later.find(|c| !c.complete)
        });
        let lost_paths = match damaged {
            Some(candidate) => self.lost_paths(&candidate.digest, &missing).await?,
            None => Vec::new(),
        };
        let epochs = [base, newer].map(|c| c.and_then(|c| c.origin).map(|o| o.epoch));
        let epoch = evidence.next_epoch(epochs)?;
        let mut reply = self.describe(&evidence, base, newer, epoch);
        list_lost_files(&mut reply, damaged, &lost_paths)?;
        let base = base.map(|c| (c.digest, c.source, c.complete));
        Ok(Some(Plan {
            reply,
            epoch,
            evidence,
            base,
            missing,
        }))
    }

    async fn gather_evidence(&self) -> Result<Evidence> {
        let workspace = self.request.workspace;
        let authority = &self.context.authority;
        let lease = examine_lease(self.store, authority, workspace).await?;
        let [host, kept] = self.context.marks.both(workspace)?;
        let known = self.context.marks.mark(workspace)?;
        let given = self.request.given;
        let mark = newer_mark(known, given);
        if mark.is_none() && lease.found.is_err() {
            return Err(SpaceError::Validation {
                reason: format!(
                    "this host has no lease mark for workspace '{workspace}'; pass the mark from \
                     the message of the host that refused the lease with --mark"
                ),
            });
        }
        let passes_marks = lease.found.as_ref().is_ok_and(|found| {
            let checked = authority.check_mark(workspace, Some(found.clone()), mark);
            checked.is_ok()
        });
        Ok(Evidence {
            lease,
            marks: [host, kept, given],
            first: given.or(known),
            mark,
            passes_marks,
        })
    }

    /// Readable snapshots in the order in which they are considered.
    async fn find_candidates(
        &self,
        evidence: &Evidence,
        chunks: &mut ChunkTable,
    ) -> Result<Vec<Candidate>> {
        let mut candidates = Vec::new();
        // If the lease passes all of them, an old mark must not lead back past newer work.
        if !evidence.passes_marks {
            for mark in evidence.marks_to_try() {
                let named = NamedSnapshot::from_mark(self.request.workspace, &mark);
                let marked = self.open_named(&named, RecoveredSource::Mark, chunks);
                candidates.extend(marked.await?);
            }
        }
        if let Ok(found) = &evidence.lease.found {
            let named = NamedSnapshot::from(found);
            let stored = self.open_named(&named, RecoveredSource::Store, chunks);
            candidates.extend(stored.await?);
        }
        let mut others = Vec::new();
        for meta in self.store.list("snapshots/").await? {
            others.extend(self.open_other(&meta, chunks).await?);
        }
        others.sort_by_key(|c| std::cmp::Reverse(c.age_order()));
        candidates.append(&mut others);
        Ok(candidates)
    }

    async fn open_named(
        &self,
        named: &NamedSnapshot,
        source: RecoveredSource,
        chunks: &mut ChunkTable,
    ) -> Result<Option<Candidate>> {
        let digest = *named.digest();
        if digest == empty_workspace_digest() {
            return Ok(Some(Candidate {
                digest,
                source,
                origin: None,
                chunks: Vec::new(),
                complete: true,
            }));
        }
        let Some(bytes) = read_snapshot_object(self.store, &digest).await? else {
            return Ok(None);
        };
        let time = self.snapshot_time(named).await?;
        let opened = open_named_snapshot(&self.context.authority, named, time.as_ref(), &bytes);
        let bundle = opened.ok();
        let found = bundle.map(|bundle| candidate(digest, source, &bundle, chunks));
        found.transpose()
    }

    /// The store's time for a snapshot that only a mark names. An accepted record vouches for
    /// the others.
    async fn snapshot_time(&self, named: &NamedSnapshot) -> Result<Option<RecordTime>> {
        if named.has_record() {
            return Ok(None);
        }
        let key = s3_keys::snapshot(named.digest());
        let listed = self.store.list(&key).await?;
        let object = listed.into_iter().find(|meta| meta.key == key);
        let windows = self.context.authority.store_copies;
        Ok(object.map(|object| RecordTime::listed(&object, windows)))
    }

    /// Open a listed snapshot that no accepted lease or mark vouches for. It counts if its
    /// header verifies for this workspace and it was stored when a flush would have stored it.
    async fn open_other(
        &self,
        meta: &ObjectMeta,
        chunks: &mut ChunkTable,
    ) -> Result<Option<Candidate>> {
        let Some(digest) = parse_digest_key(&meta.key, "snapshots/", ".snap") else {
            return Ok(None);
        };
        let Some(bytes) = read_snapshot_object(self.store, &digest).await? else {
            // Listed a moment ago: something is deleting objects at this moment.
            return Err(unsettled(&format!(
                "'{}' was deleted while the workspace was examined; run the command again",
                meta.key
            )));
        };
        let any_epoch = LeaseMark {
            epoch: u64::MAX,
            updated_at: 0,
            root_snapshot: digest,
        };
        let named = NamedSnapshot::from_mark(self.request.workspace, &any_epoch);
        let windows = self.context.authority.store_copies;
        let time = RecordTime::listed(meta, windows);
        let opened = open_named_snapshot(&self.context.authority, &named, Some(&time), &bytes);
        let in_time = |bundle: &SnapshotBundle| {
            let copied = windows.iter().any(|w| w.covers(meta.stored_at_unix));
            stored_by_a_flush(bundle.header.created_at, meta.stored_at_unix, copied)
        };
        let bundle = opened.ok().filter(in_time);
        let source = RecoveredSource::Other;
        let found = bundle.map(|bundle| candidate(digest, source, &bundle, chunks));
        found.transpose()
    }

    async fn read_bundle(&self, digest: &Blake3Digest) -> Result<SnapshotBundle> {
        let key = s3_keys::snapshot(digest);
        let bytes = read_snapshot_object(self.store, digest).await?;
        let bytes = bytes.ok_or_else(|| unsettled(&format!("'{key}' was deleted just now")))?;
        if Blake3Digest::hash(&bytes) != *digest {
            return Err(unsettled(&format!("'{key}' changed while it was read")));
        }
        space_core::merkle::decode_snapshot(self.context.authority.keys, &bytes)
    }

    async fn lost_paths(
        &self,
        digest: &Blake3Digest,
        missing: &BTreeSet<Blake3Digest>,
    ) -> Result<Vec<String>> {
        self.read_bundle(digest).await?.files_needing(missing)
    }

    fn describe(
        &self,
        evidence: &Evidence,
        base: Option<&Candidate>,
        newer: Option<&Candidate>,
        epoch: u64,
    ) -> RecoverPlan {
        let origin = base.and_then(|c| c.origin);
        let source = match base.map(|c| c.source) {
            Some(RecoveredSource::Mark) => PlanSource::Mark,
            Some(RecoveredSource::Store) => PlanSource::Store,
            Some(RecoveredSource::Other) => PlanSource::Other,
            None if !self.request.accept_loss => PlanSource::None,
            Some(RecoveredSource::Empty) | None => PlanSource::Empty,
        };
        let newer = newer.and_then(|c| Some((c.digest, c.origin?)));
        RecoverPlan {
            workspace: self.request.workspace.clone(),
            reason: evidence.failure(),
            source,
            base_snapshot: base.map(|c| c.digest),
            base_epoch: origin.map(|o| o.epoch),
            base_created_at: origin.map(|o| o.created_at),
            base_author: origin.map(|o| o.author),
            newer: newer.map(|(snapshot, origin)| NewerSnapshot {
                snapshot,
                epoch: origin.epoch,
                created_at: origin.created_at,
                author: origin.author,
                // Newer than every other mark and lease, so that none of them wins over it.
                mark: LeaseMark {
                    epoch: epoch - 1,
                    updated_at: origin.created_at.max(evidence.after_all_updates()),
                    root_snapshot: snapshot,
                },
            }),
            lost_from: None,
            lost_epoch: None,
            lost_created_at: None,
            lost_files: Vec::new(),
            lost_files_total: 0,
            lost_digest: None,
            lease_etag: evidence.lease.etag.clone(),
        }
    }

    async fn carry_out(
        &self,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
        confirmed: &ConfirmedPlan,
    ) -> Result<WorkerResponse> {
        let Some(plan) = self.make_plan().await? else {
            return Ok(WorkerResponse::Ok);
        };
        let now = plan.reply.confirmed();
        if now != *confirmed {
            return Err(plan_changed(confirmed, &now));
        }
        let (root_snapshot, source, files_left_out) = match plan.base {
            Some((digest, source, true)) => (digest, source, 0),
            Some((digest, source, false)) => {
                let rest = self.upload_rest(signer, lock, &plan, &digest).await?;
                (rest, source, plan.reply.lost_files_total)
            }
            None if self.request.accept_loss => {
                (empty_workspace_digest(), RecoveredSource::Empty, 0)
            }
            None => {
                return Err(unsettled(&format!(
                    "no snapshot of workspace '{}' is complete",
                    self.request.workspace
                )));
            }
        };
        let written = self.write_lease(signer, lock, &plan, root_snapshot).await?;
        if let Err(err) = self.check_written(&written).await {
            return Err(unsettled(&format!(
                "the lease of workspace '{}' was replaced, but its snapshot could not be found \
                 complete afterwards: {err}. Repeat the repair",
                self.request.workspace
            )));
        }
        Ok(WorkerResponse::LeaseRecovered {
            workspace: self.request.workspace.clone(),
            epoch: written.lease().epoch,
            root_snapshot,
            source,
            files_left_out,
        })
    }

    /// Store the tree of `base` without its lost files as a new snapshot. Its chunks are
    /// already in packlets.
    async fn upload_rest(
        &self,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
        plan: &Plan,
        base: &Blake3Digest,
    ) -> Result<Blake3Digest> {
        let authority = &self.context.authority;
        let tree = self.read_bundle(base).await?.tree_without(&plan.missing)?;
        let time = StoreTime::sample(self.store, authority.access).await?;
        let created_at = time.date_record("snapshots/", Some(&lock.grant), None)?;
        let header = sign_snapshot_header(
            signer,
            authority.space_id,
            SliceKind::LeasedWorkspace,
            Some(self.request.workspace.clone()),
            plan.epoch,
            1,
            Some(*base),
            tree.root_tree,
            created_at,
            lock.member,
            Some(lock.grant.clone()),
        )?;
        let bundle = SnapshotBundle {
            header,
            directories: tree.directories,
            manifests: tree.manifests,
        };
        assert!(bundle.chunk_digests().is_disjoint(&plan.missing));
        let bytes = encode_snapshot(authority.keys, &bundle)?;
        let digest = Blake3Digest::hash(&bytes);
        let key = s3_keys::snapshot(&digest);
        let any = PutCondition::Unconditional;
        self.store.put(&key, bytes, any).await?;
        Ok(digest)
    }

    async fn write_lease(
        &self,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
        plan: &Plan,
        root_snapshot: Blake3Digest,
    ) -> Result<AcceptedLease> {
        let replaced = plan.evidence.accepted();
        let manifest_vcs = self.context.manifest.map(|stored| stored.manifest.vcs);
        let recovered = RecoveredLease {
            workspace: self.request.workspace,
            epoch: plan.epoch,
            mode: replaced.map_or(LeaseMode::Strict, |lease| lease.mode),
            vcs: replaced
                .map(|lease| lease.vcs)
                .or(manifest_vcs)
                .unwrap_or(VcsMode::Git),
            root_snapshot,
            replaced,
            condition: plan.evidence.lease.condition(),
        };
        let context = self.context;
        let leases = WorkspaceLeaseManager::new(context.authority, self.store, &context.marks);
        let grant = Some(lock.grant.clone());
        let written = leases.publish_recovered(signer, grant, recovered).await;
        let written = written.map_err(|err| match err {
            // Another host may have replaced what a first attempt of this write had stored.
            SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. } => unsettled(
                "the stored lease has changed since the question was asked. Run the command again",
            ),
            other => other,
        })?;
        let mark = plan.evidence.mark;
        assert!(mark.is_none_or(|mark| written.mark().passes(&mark)));
        Ok(written)
    }

    /// Read the lease back and check its snapshot once more. A collection that was suspended
    /// past the end of its lock may have had a delete request under way.
    async fn check_written(&self, written: &AcceptedLease) -> Result<()> {
        let workspace = self.request.workspace;
        let authority = &self.context.authority;
        let lease = examine_lease(self.store, authority, workspace).await?;
        let found = lease.found.map_err(|reason| {
            unsettled(&format!("the stored lease fails now: {}", reason.as_str()))
        })?;
        let accepted = authority.check_mark(workspace, Some(found), Some(written.mark()))?;
        let named = accepted
            .as_ref()
            .map_or_else(|| written.snapshot(), AcceptedLease::snapshot);
        let mut chunks = ChunkTable::default();
        let candidate = self.open_named(&named, RecoveredSource::Store, &mut chunks);
        let mut candidate = candidate.await?.ok_or_else(|| {
            let key = s3_keys::snapshot(named.digest());
            unsettled(&format!("'{key}' is missing or cannot be read"))
        })?;
        let candidate = std::slice::from_mut(&mut candidate);
        let missing = chunks.find_missing(self.store, authority.keys, candidate);
        let missing = missing.await?;
        if !missing.is_empty() {
            let count = missing.len();
            return Err(unsettled(&format!("{count} chunks are in no packlet")));
        }
        Ok(())
    }
}

fn candidate(
    digest: Blake3Digest,
    source: RecoveredSource,
    bundle: &SnapshotBundle,
    chunks: &mut ChunkTable,
) -> Result<Candidate> {
    Ok(Candidate {
        digest,
        source,
        origin: Some(Origin::from(&bundle.header)),
        chunks: chunks.numbers(&bundle.chunk_digests())?,
        complete: false,
    })
}

/// Whether a flush that dated its snapshot `created_at` can have stored it at `stored_at`. A
/// copied bucket gives its objects new storage times.
const fn stored_by_a_flush(created_at: u64, stored_at: u64, copied: bool) -> bool {
    let latest = created_at.saturating_add(FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS);
    let early = stored_at.saturating_add(RECORD_TIME_SKEW_SECONDS) < created_at;
    !early && (copied || stored_at <= latest)
}

/// Add the files that `damaged` has lost to the plan: all in the count and the digest, and as
/// many as fit in the list.
fn list_lost_files(
    reply: &mut RecoverPlan,
    damaged: Option<&Candidate>,
    paths: &[String],
) -> Result<()> {
    let Some(damaged) = damaged.filter(|_| !paths.is_empty()) else {
        return Ok(());
    };
    let mut listed_bytes = 0;
    for path in paths.iter().take(RECOVER_LOST_FILES_MAX) {
        // Counted as the reply holds them, where a control character takes six bytes.
        let encoded = serde_json::to_string(path).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to encode a path: {e}"),
        })?;
        listed_bytes += encoded.len();
        if listed_bytes > RECOVER_LOST_BYTES_MAX {
            break;
        }
        reply.lost_files.push(path.clone());
    }
    reply.lost_from = Some(damaged.digest);
    reply.lost_epoch = damaged.origin.map(|o| o.epoch);
    reply.lost_created_at = damaged.origin.map(|o| o.created_at);
    reply.lost_files_total = u64::try_from(paths.len()).unwrap_or(u64::MAX);
    reply.lost_digest = Some(Blake3Digest::hash(&canonical_cbor(&paths)?));
    assert!(reply.lost_files.len() <= paths.len());
    Ok(())
}

fn plan_changed(confirmed: &ConfirmedPlan, now: &ConfirmedPlan) -> SpaceError {
    let compared = [
        (confirmed.lease_etag != now.lease_etag, "the stored lease"),
        (
            confirmed.base_snapshot != now.base_snapshot,
            "the snapshot that can be restored",
        ),
        (
            confirmed.newer_snapshot != now.newer_snapshot,
            "the newer complete snapshot",
        ),
        (
            confirmed.lost_digest != now.lost_digest,
            "the list of lost files",
        ),
    ];
    let parts: Vec<&str> = compared
        .iter()
        .filter_map(|(differs, part)| differs.then_some(*part))
        .collect();
    changed(&parts)
}

fn changed(parts: &[&str]) -> SpaceError {
    assert_ne!(parts, [""; 0]);
    unsettled(&format!(
        "nothing was changed, because the bucket has changed since the question was asked: {}. \
         Run the command again",
        parts.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_has_the_same_number_in_every_snapshot() {
        let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
        let mut table = ChunkTable::default();
        let first = table.numbers(&[digest(5), digest(7)].into()).unwrap();
        let second = table.numbers(&[digest(1), digest(7)].into()).unwrap();
        assert_eq!((first, second), (vec![0, 1], vec![2, 1]));
        assert_eq!(table.0.len(), 3);
    }

    #[test]
    fn a_snapshot_counts_if_a_flush_can_have_stored_it() {
        const AT: u64 = 1_000_000;
        for (stored_at, copied, counts) in [
            (AT - 301, false, false),
            (AT - 300, false, true),
            (AT + 21_900, false, true),
            (AT + 21_901, false, false),
            (AT + 21_901, true, true),
            (AT - 301, true, false),
        ] {
            let found = stored_by_a_flush(AT, stored_at, copied);
            assert_eq!(found, counts, "{stored_at} {copied}");
        }
    }
}

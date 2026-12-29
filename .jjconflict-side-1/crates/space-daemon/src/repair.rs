//! `kleya space recover --ws`: plan a new lease for a workspace whose stored lease fails, and
//! write it once the operator has confirmed the plan.
//!
//! The question may stay open for any time, and until the lease is written nothing may name the
//! chosen snapshot. The plan is therefore made again under `refs/git_lock.sealed`, and only the
//! plan that was confirmed is carried out.

use crate::{
    complete::{read_snapshot_object, ChunkTable},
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
    merkle::SnapshotBundle,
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
    snapshot_parts::{files_roots, seal_snapshot, StoredSnapshot},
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

pub(crate) fn unsettled(reason: &str) -> SpaceError {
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

/// Snapshot that the new lease could name. It can be read and verified, and so can the list of the
/// files of its workspace.
struct Candidate {
    digest: Blake3Digest,
    source: RecoveredSource,
    /// `None` for the empty workspace, which has no header.
    origin: Option<Origin>,
    /// How it was found. Its parts count as much as itself.
    named: NamedSnapshot,
    /// Numbers of its chunks and those of its parts in the [`ChunkTable`].
    chunks: Vec<u32>,
    /// Parts of its contribution that are gone or do not count.
    lost_parts: u64,
    /// Whether every part and chunk is stored.
    complete: bool,
}

/// What the bucket has.
#[derive(Default)]
struct Stored {
    /// Objects below `snapshots/`, by their keys.
    listed: BTreeMap<String, ObjectMeta>,
    chunks: ChunkTable,
    /// Parts of snapshots that no record or mark names, and `None` for one that is gone or does
    /// not count. Many snapshots share a part.
    parts: BTreeMap<Blake3Digest, Option<KnownPart>>,
}

/// What counts of a part of a snapshot.
#[derive(Clone)]
struct KnownPart {
    /// Numbers of its chunks in the [`ChunkTable`].
    chunks: Vec<u32>,
    /// Its [`files_roots`].
    roots: (Blake3Digest, Option<Blake3Digest>),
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
    /// Snapshot to restore, and whether all of it is stored.
    base: Option<(NamedSnapshot, RecoveredSource, bool)>,
    missing: BTreeSet<Blake3Digest>,
    /// Objects below `snapshots/`, by their keys.
    listed: BTreeMap<String, ObjectMeta>,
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
        let mut stored = self.list_snapshots().await?;
        let mut candidates = self.find_candidates(&evidence, &mut stored).await?;
        let keys = self.context.authority.keys;
        let missing = find_missing(stored.chunks, self.store, keys, &mut candidates).await?;
        let listed = &stored.listed;
        let is_whole_lease = |c: &Candidate| c.source == RecoveredSource::Store && c.complete;
        let lease = self.choose(&mut candidates, listed, |all| {
            all.iter().position(is_whole_lease)
        });
        if lease.await?.is_some() && evidence.passes_marks {
            return Ok(None);
        }

        let accept_loss = self.request.accept_loss;
        let base = self.choose(&mut candidates, listed, |all| {
            all.iter().position(|c| c.complete || accept_loss)
        });
        let base = base.await?;
        let is_after = |all: &[Candidate], c: &Candidate| {
            base.is_none_or(|base| c.age_order() > all[base].age_order())
        };
        let newer = self.choose(&mut candidates, listed, |all| {
            let later = all.iter().enumerate();
            let later = later.filter(|(_, c)| c.complete && is_after(all, c));
            later.max_by_key(|(_, c)| c.age_order()).map(|(at, _)| at)
        });
        let newer = newer.await?.map(|at| &candidates[at]);
        let base = base.map(|at| &candidates[at]);
        let damaged = base.filter(|c| !c.complete).or_else(|| {
            let mut later = candidates.iter().filter(|c| is_after(&candidates, c));
            later.find(|c| !c.complete)
        });
        let lost = match damaged {
            Some(candidate) => self.find_lost(candidate, listed, &missing).await?,
            None => (Vec::new(), 0),
        };
        let epochs = [base, newer].map(|c| c.and_then(|c| c.origin).map(|o| o.epoch));
        let epoch = evidence.next_epoch(epochs)?;
        let mut reply = self.describe(&evidence, base, newer, epoch);
        list_lost_files(&mut reply, damaged, &lost)?;
        let base = base.map(|c| (c.named.clone(), c.source, c.complete));
        Ok(Some(Plan {
            reply,
            epoch,
            evidence,
            base,
            missing,
            listed: stored.listed,
        }))
    }

    /// The candidate that `pick` chooses. A complete one has to be what its header says as well.
    /// If it is not, something of its contribution is lost, and `pick` chooses again.
    async fn choose(
        &self,
        candidates: &mut [Candidate],
        listed: &BTreeMap<String, ObjectMeta>,
        pick: impl Fn(&[Candidate]) -> Option<usize>,
    ) -> Result<Option<usize>> {
        while let Some(at) = pick(candidates) {
            let chosen = &mut candidates[at];
            if !chosen.complete || chosen.origin.is_none() {
                return Ok(Some(at));
            }
            if self
                .read_stored(&chosen.named, listed)
                .await?
                .whole()
                .is_ok()
            {
                return Ok(Some(at));
            }
            chosen.complete = false;
            chosen.lost_parts = 1;
        }
        Ok(None)
    }

    async fn list_snapshots(&self) -> Result<Stored> {
        let listed = self.store.list("snapshots/").await?;
        let listed = listed.into_iter().map(|meta| (meta.key.clone(), meta));
        Ok(Stored {
            listed: listed.collect(),
            ..Stored::default()
        })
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
        stored: &mut Stored,
    ) -> Result<Vec<Candidate>> {
        let mut candidates = Vec::new();
        // If the lease passes all of them, an old mark must not lead back past newer work.
        if !evidence.passes_marks {
            for mark in evidence.marks_to_try() {
                let named = NamedSnapshot::from_mark(self.request.workspace, &mark);
                let marked = self.open_named(&named, RecoveredSource::Mark, stored);
                candidates.extend(marked.await?);
            }
        }
        if let Ok(found) = &evidence.lease.found {
            let named = NamedSnapshot::from(found);
            let leased = self.open_named(&named, RecoveredSource::Store, stored);
            candidates.extend(leased.await?);
        }
        let mut others = Vec::new();
        let listed: Vec<ObjectMeta> = stored.listed.values().cloned().collect();
        for meta in listed {
            others.extend(self.open_other(&meta, stored).await?);
        }
        others.sort_by_key(|c| std::cmp::Reverse(c.age_order()));
        candidates.append(&mut others);
        Ok(candidates)
    }

    async fn open_named(
        &self,
        named: &NamedSnapshot,
        source: RecoveredSource,
        stored: &mut Stored,
    ) -> Result<Option<Candidate>> {
        let digest = *named.digest();
        if digest == empty_workspace_digest() {
            return Ok(Some(Candidate {
                digest,
                source,
                origin: None,
                named: named.clone(),
                chunks: Vec::new(),
                lost_parts: 0,
                complete: true,
            }));
        }
        match self.read_object(named, &stored.listed).await? {
            Some(top) => self.candidate(named, source, top, stored).await,
            None => Ok(None),
        }
    }

    /// Read a snapshot, or a part of one, or return `None` if it is gone or does not count.
    ///
    /// An accepted record vouches for the time at which it was stored. Of others that is the one
    /// that the store says, of a part as well: its writer may have been removed since then.
    async fn read_object(
        &self,
        named: &NamedSnapshot,
        listed: &BTreeMap<String, ObjectMeta>,
    ) -> Result<Option<SnapshotBundle>> {
        let authority = &self.context.authority;
        let meta = listed.get(&s3_keys::snapshot(named.digest()));
        let time = meta.map(|meta| RecordTime::listed(meta, authority.store_copies));
        let time = time.filter(|_| !named.has_record());
        if time.is_none() && !named.has_record() {
            return Ok(None);
        }
        let bytes = read_snapshot_object(self.store, named.digest()).await?;
        let open = |bytes: Vec<u8>| {
            let opened = open_named_snapshot(authority, named, time.as_ref(), &bytes);
            opened.ok()
        };
        Ok(bytes.and_then(open))
    }

    /// What `top` and its parts have, or `None` if nothing says which files its workspace has, or
    /// what it lists of its contribution itself cannot be read.
    async fn candidate(
        &self,
        named: &NamedSnapshot,
        source: RecoveredSource,
        top: SnapshotBundle,
        stored: &mut Stored,
    ) -> Result<Option<Candidate>> {
        let mut chunks = stored.chunks.numbers(&top.chunk_digests())?;
        let Ok(top) = StoredSnapshot::new(top) else {
            return Ok(None);
        };
        let top = top.header();
        let mut lost_parts = 0;
        for part in named.parts(top) {
            let digest = *part.digest();
            let known = stored.parts.get(&digest);
            let known = known.filter(|_| source == RecoveredSource::Other).cloned();
            let known = if let Some(known) = known {
                known
            } else {
                let part = self.read_object(&part, &stored.listed).await?;
                let known = part.map(|part| {
                    let roots = files_roots(&part.header);
                    let chunks = stored.chunks.numbers(&part.chunk_digests())?;
                    Ok::<_, SpaceError>(KnownPart { chunks, roots })
                });
                let known = known.transpose()?;
                if source == RecoveredSource::Other {
                    stored.parts.insert(digest, known.clone());
                }
                known
            };
            let is_files_part = top.files_part == Some(digest);
            match known {
                Some(known) if !is_files_part || known.roots == files_roots(top) => {
                    chunks.extend(known.chunks);
                }
                _ if is_files_part => return Ok(None),
                _ => lost_parts += 1,
            }
        }
        chunks.sort_unstable();
        chunks.dedup();
        Ok(Some(Candidate {
            digest: *named.digest(),
            source,
            origin: Some(Origin::from(top)),
            named: named.clone(),
            chunks,
            lost_parts,
            complete: false,
        }))
    }

    /// Open a listed snapshot that no accepted lease or mark vouches for. It counts if its
    /// header verifies for this workspace and it was stored when a flush would have stored it.
    async fn open_other(
        &self,
        meta: &ObjectMeta,
        stored: &mut Stored,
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
        match opened.ok().filter(in_time) {
            Some(top) => {
                let source = RecoveredSource::Other;
                self.candidate(&named, source, top, stored).await
            }
            None => Ok(None),
        }
    }

    /// Read a candidate again, with those of its parts that count.
    async fn read_stored(
        &self,
        named: &NamedSnapshot,
        listed: &BTreeMap<String, ObjectMeta>,
    ) -> Result<StoredSnapshot> {
        let top = self.read_object(named, listed).await?;
        let top = top.ok_or_else(|| {
            let key = s3_keys::snapshot(named.digest());
            unsettled(&format!("'{key}' was deleted or changed just now"))
        })?;
        let parts = named.parts(&top.header);
        let mut stored = StoredSnapshot::new(top)?;
        for part in parts {
            if let Some(read) = self.read_object(&part, listed).await? {
                // One that is not what the snapshot says is as good as gone.
                let _ = stored.add(*part.digest(), read);
            }
        }
        Ok(stored)
    }

    /// Paths of the files that `candidate` has lost, and how many parts of its contribution.
    async fn find_lost(
        &self,
        candidate: &Candidate,
        listed: &BTreeMap<String, ObjectMeta>,
        missing: &BTreeSet<Blake3Digest>,
    ) -> Result<(Vec<String>, u64)> {
        let stored = self.read_stored(&candidate.named, listed).await?;
        let (rest, lost_parts) = stored.rest()?;
        Ok((rest.files_needing(missing)?, lost_parts))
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
            lost_parts: 0,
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
        let (root_snapshot, source, files_left_out) = match &plan.base {
            Some((base, source, true)) => (*base.digest(), *source, 0),
            Some((base, source, false)) => {
                let rest = self.upload_rest(signer, lock, &plan, base).await?;
                (rest, *source, plan.reply.lost_files_total)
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

    /// Store the trees of `base` without what is lost as a new snapshot, whose parts come first.
    /// The chunks are already in packlets.
    async fn upload_rest(
        &self,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
        plan: &Plan,
        base: &NamedSnapshot,
    ) -> Result<Blake3Digest> {
        let authority = &self.context.authority;
        let stored = self.read_stored(base, &plan.listed).await?;
        let (rest, lost_parts) = stored.rest()?;
        if lost_parts != plan.reply.lost_parts {
            return Err(changed(&["the parts of the snapshot"]));
        }
        let tree = rest.tree_without(&plan.missing)?;
        let time = StoreTime::sample(self.store, authority.access).await?;
        let created_at = time.date_record("snapshots/", Some(&lock.grant), None)?;
        let sealed = seal_snapshot(authority.keys, &tree, |content| {
            let is_part = content.is_part;
            sign_snapshot_header(
                signer,
                authority.space_id,
                SliceKind::LeasedWorkspace,
                Some(self.request.workspace.clone()),
                plan.epoch,
                1,
                (!is_part).then_some(*base.digest()),
                content,
                created_at,
                lock.member,
                Some(lock.grant.clone()),
            )
        })?;
        let top = (sealed.digest, sealed.top);
        for (digest, bytes) in sealed.parts.into_iter().chain([top]) {
            let any = PutCondition::Unconditional;
            let key = s3_keys::snapshot(&digest);
            self.store.put(&key, bytes, any).await?;
        }
        Ok(sealed.digest)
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
        let mut stored = Stored::default();
        let candidate = self.open_named(&named, RecoveredSource::Store, &mut stored);
        let mut candidate = candidate.await?.ok_or_else(|| {
            let key = s3_keys::snapshot(named.digest());
            unsettled(&format!(
                "'{key}' or a part of it is missing or cannot be read"
            ))
        })?;
        let candidates = std::slice::from_mut(&mut candidate);
        let missing = find_missing(stored.chunks, self.store, authority.keys, candidates).await?;
        if !missing.is_empty() {
            let count = missing.len();
            return Err(unsettled(&format!("{count} chunks are in no packlet")));
        }
        let is_whole = candidate.origin.is_none()
            || self
                .read_stored(&named, &stored.listed)
                .await?
                .whole()
                .is_ok();
        if !candidate.complete || !is_whole {
            return Err(unsettled("parts of it are missing or cannot be read"));
        }
        Ok(())
    }
}

/// Return the chunks that no packlet holds, and mark the candidates that need none of them and have
/// all their parts as complete.
async fn find_missing(
    chunks: ChunkTable,
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    candidates: &mut [Candidate],
) -> Result<BTreeSet<Blake3Digest>> {
    let missing = chunks.find_missing(store, keys).await?;
    for candidate in candidates {
        candidate.complete = candidate.lost_parts == 0 && !missing.is_needed_by(&candidate.chunks);
    }
    Ok(missing.chunks)
}

/// Whether a flush that dated its snapshot `created_at` can have stored it at `stored_at`. A
/// copied bucket gives its objects new storage times.
pub(crate) const fn stored_by_a_flush(created_at: u64, stored_at: u64, copied: bool) -> bool {
    let latest = created_at.saturating_add(FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS);
    let early = stored_at.saturating_add(RECORD_TIME_SKEW_SECONDS) < created_at;
    !early && (copied || stored_at <= latest)
}

/// Add the files and parts that `damaged` has lost to the plan: all in the counts and the digest,
/// and as many files as fit in the list.
fn list_lost_files(
    reply: &mut RecoverPlan,
    damaged: Option<&Candidate>,
    lost: &(Vec<String>, u64),
) -> Result<()> {
    let (paths, lost_parts) = lost;
    let Some(damaged) = damaged.filter(|_| !paths.is_empty() || *lost_parts > 0) else {
        return Ok(());
    };
    reply.lost_files = list_paths(paths)?;
    reply.lost_from = Some(damaged.digest);
    reply.lost_epoch = damaged.origin.map(|o| o.epoch);
    reply.lost_created_at = damaged.origin.map(|o| o.created_at);
    reply.lost_files_total = u64::try_from(paths.len()).unwrap_or(u64::MAX);
    reply.lost_parts = *lost_parts;
    reply.lost_digest = Some(Blake3Digest::hash(&canonical_cbor(lost)?));
    assert!(reply.lost_files.len() <= paths.len());
    Ok(())
}

/// As many of `paths` as fit into a reply.
pub(crate) fn list_paths(paths: &[String]) -> Result<Vec<String>> {
    let (mut listed, mut listed_bytes) = (Vec::new(), 0);
    for path in paths.iter().take(RECOVER_LOST_FILES_MAX) {
        // Counted as the reply holds them, where a control character takes six bytes.
        let encoded = serde_json::to_string(path).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to encode a path: {e}"),
        })?;
        listed_bytes += encoded.len();
        if listed_bytes > RECOVER_LOST_BYTES_MAX {
            break;
        }
        listed.push(path.clone());
    }
    assert!(listed.len() <= RECOVER_LOST_FILES_MAX);
    Ok(listed)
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
        (confirmed.lost_digest != now.lost_digest, "what is lost"),
    ];
    let parts: Vec<&str> = compared
        .iter()
        .filter_map(|(differs, part)| differs.then_some(*part))
        .collect();
    changed(&parts)
}

pub(crate) fn changed(parts: &[&str]) -> SpaceError {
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

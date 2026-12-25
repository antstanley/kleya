//! `kleya space recover --shared`: plan new roots for the shared slices whose stored one fails,
//! and write them once the operator has confirmed the plan.
//!
//! As with a lease, see [`crate::repair`], the plan is made again under `refs/git_lock.sealed`,
//! and only the plan that was confirmed is carried out.

mod snapshots;

use crate::{
    git_lock::LockedStore,
    recover::RecoverContext,
    repair::{changed, list_paths, unsettled},
    worker::lock_signer,
};
use snapshots::{Candidate, Evidence, Snapshot, SnapshotReader, Snapshots};
use space_core::{
    authority::AcceptedRoot,
    crypto::{
        canonical_cbor, s3_keys, sign_snapshot_header, HybridSigningKeyPair, SnapshotContent,
    },
    merkle::{encode_snapshot, SnapshotBundle},
    model::{
        root_plans_digest,
        worker::{PlanSource, WorkerLockAuthority, WorkerResponse},
        Blake3Digest, NewerRoot, RootFailureReason, RootMark, RootMarks, RootPlan, SharedSlice,
    },
    ports::{ObjectStore, PutCondition},
    record_time::StoreTime,
    shared::{take_lost, Listing, RootPosition},
    slice_roots::{PublicationStart, RootDraft, SliceRootManager},
    Result, SpaceError,
};
use std::collections::BTreeSet;

/// What the operator asked for.
pub struct RootRepairRequest {
    /// Values of `--mark`.
    pub given: RootMarks,
    /// Value of `--accept-loss`.
    pub accept_loss: bool,
}

/// Say what a repair would do, and change nothing.
pub async fn plan_root_repair(
    context: &RecoverContext<'_>,
    request: &RootRepairRequest,
) -> Result<WorkerResponse> {
    let planner = Planner::new(context.store, context, request);
    let plans = planner.make_plans().await?;
    if plans.list.is_empty() {
        return Ok(WorkerResponse::Ok);
    }
    Ok(WorkerResponse::RecoverRootsPlan {
        roots: plans.replies(),
    })
}

/// Carry out the plans with the digest that the operator confirmed, if they still are the plans.
pub async fn repair_roots(
    context: &RecoverContext<'_>,
    request: &RootRepairRequest,
    lock: &WorkerLockAuthority,
    confirmed: &Blake3Digest,
) -> Result<WorkerResponse> {
    assert_eq!(lock.grant.workspaces, []);
    let signer = lock_signer(lock)?;
    let locked = LockedStore::acquire(context.store, context.authority, &signer, lock).await?;
    let planner = Planner::new(&locked, context, request);
    let writer = Writer {
        planner: &planner,
        signer: &signer,
        lock,
    };
    let outcome = writer.carry_out(confirmed).await;
    locked.release().await;
    // Whatever goes wrong from here on, the command can be repeated.
    outcome.map_err(|err| match err {
        SpaceError::Storage { .. } | SpaceError::Io(_) => err,
        other => unsettled(&other.to_string()),
    })
}

/// What is done with one root, and what is needed for it.
struct Plan {
    reply: RootPlan,
    evidence: Evidence,
    base: Option<Snapshot>,
    /// Highest `seq` that is known, which the new root has to exceed.
    highest_seq: u64,
}

struct Plans {
    /// `union-cas` first. There is none for a root that passes.
    list: Vec<Plan>,
    /// Chunks that no packlet holds.
    missing: BTreeSet<Blake3Digest>,
}

impl Plans {
    fn replies(&self) -> Vec<RootPlan> {
        self.list.iter().map(|plan| plan.reply.clone()).collect()
    }
}

struct Planner<'a> {
    reader: SnapshotReader<'a>,
    request: &'a RootRepairRequest,
}

impl<'a> Planner<'a> {
    const fn new(
        store: &'a dyn ObjectStore,
        context: &'a RecoverContext<'a>,
        request: &'a RootRepairRequest,
    ) -> Self {
        let reader = SnapshotReader { store, context };
        Self { reader, request }
    }

    const fn roots(&self) -> SliceRootManager<'_> {
        let context = self.reader.context;
        SliceRootManager::new(context.authority, self.reader.store, &context.marks)
    }

    /// Decide what to do with each root that fails.
    ///
    /// The question and the repair both use this function, so that comparing their results
    /// cannot leave out a case.
    async fn make_plans(&self) -> Result<Plans> {
        // Whatever `coord` names was stored before it.
        let coord = self.gather_evidence(SharedSlice::Coord).await?;
        let union_cas = self.gather_evidence(SharedSlice::UnionCas).await?;
        let known = self.reader.read_all([&union_cas, &coord]).await?;
        let mut plans = Vec::new();
        if union_cas.is_unknown() && coord.is_unknown() && known.is_empty() {
            return Ok(Plans {
                list: plans,
                missing: known.missing,
            });
        }
        let candidates = known.candidates(&union_cas);
        let base = self.choose(&candidates);
        let passes = passes(&union_cas, &candidates);
        let goes_back = !passes && (base.is_some() || self.request.accept_loss);
        let gap = goes_back.then(|| find_gap(&union_cas, base, &candidates, &known));
        let gap = gap.flatten();
        if !passes {
            let plan = self.plan(union_cas, None, base, &candidates, &known);
            plans.push(plan.await?);
        }
        plans.extend(self.plan_coord(coord, gap, &known).await?);
        Ok(Plans {
            list: plans,
            missing: known.missing,
        })
    }

    async fn gather_evidence(&self, slice: SharedSlice) -> Result<Evidence> {
        let stored = self.roots().judge(slice, None).await?;
        let host = self.reader.context.marks.roots().get(slice);
        Ok(Evidence::new(
            slice,
            stored,
            host,
            self.request.given.get(slice),
        ))
    }

    /// The first candidate that the request accepts.
    fn choose<'c>(&self, candidates: &'c [Candidate]) -> Option<&'c Candidate> {
        let accept_loss = self.request.accept_loss;
        let mut candidates = candidates.iter();
        candidates.find(|c| c.snapshot.is_complete || accept_loss)
    }

    /// `gap` is the time from which on refs can need objects that `union-cas` no longer lists.
    async fn plan_coord(
        &self,
        evidence: Evidence,
        gap: Option<u64>,
        known: &Snapshots,
    ) -> Result<Option<Plan>> {
        let all = known.candidates(&evidence);
        let lacks_objects =
            |candidate: &Candidate| gap.is_some_and(|gap| candidate.snapshot.created_at >= gap);
        let stored = all.iter().find(|c| c.source == PlanSource::Store);
        let passes = passes(&evidence, &all);
        if passes && !stored.is_some_and(lacks_objects) {
            return Ok(None);
        }
        let mut candidates = all.clone();
        candidates.retain(|candidate| !lacks_objects(candidate));
        if self.request.accept_loss && self.choose(&candidates).is_none() {
            // Refs without objects are better than nothing: `shared/` is in the same snapshot.
            candidates = all;
        }
        let base = self.choose(&candidates);
        let reason = passes.then_some(RootFailureReason::OlderObjects);
        let plan = self.plan(evidence, reason, base, &candidates, known);
        plan.await.map(Some)
    }

    async fn plan(
        &self,
        evidence: Evidence,
        reason: Option<RootFailureReason>,
        base: Option<&Candidate>,
        candidates: &[Candidate],
        known: &Snapshots,
    ) -> Result<Plan> {
        let after_base = |c: &&Candidate| base.is_none_or(|base| base.is_before(&c.snapshot));
        let newer = candidates.iter().filter(after_base);
        let newer = newer.filter(|c| c.snapshot.is_complete);
        let newer = newer.max_by_key(|c| c.snapshot.order());
        let damaged = base.filter(|c| !c.snapshot.is_complete).or_else(|| {
            let mut later = candidates.iter().filter(after_base);
            later.find(|c| !c.snapshot.is_complete)
        });
        let seqs = candidates.iter().map(|c| c.rank);
        let highest_seq = seqs
            .chain(evidence.known_roots().map(|mark| mark.seq))
            .max();
        let highest_seq = highest_seq.unwrap_or_default();
        let source = match base {
            Some(base) => base.source,
            None if self.request.accept_loss => PlanSource::Empty,
            None => PlanSource::None,
        };
        let base = base.map(|c| c.snapshot.clone());
        let mut reply = RootPlan {
            slice: evidence.slice,
            reason: reason.unwrap_or_else(|| evidence.reason()),
            source,
            mark: evidence.newest,
            base_snapshot: base.as_ref().map(|base| base.digest),
            base_seq: base.as_ref().map(|base| base.seq),
            base_created_at: base.as_ref().map(|base| base.created_at),
            base_author: base.as_ref().map(|base| base.author),
            newer: newer.map(|c| newer_root(&c.snapshot, &evidence, highest_seq)),
            lost_from: None,
            lost_files: Vec::new(),
            lost_files_total: 0,
            lost_parts: 0,
            lost_digest: None,
            root_etag: evidence.etag(),
        };
        if let Some(damaged) = damaged {
            self.list_lost(&mut reply, &damaged.snapshot, known).await?;
        }
        assert!(reply.is_plausible());
        Ok(Plan {
            reply,
            evidence,
            base,
            highest_seq,
        })
    }

    /// Add what `damaged` has lost to the plan: all in the count and the digest, and as many
    /// paths as fit in the list.
    async fn list_lost(
        &self,
        reply: &mut RootPlan,
        damaged: &Snapshot,
        known: &Snapshots,
    ) -> Result<()> {
        let (mut listings, lost_parts) = self.reader.listings(damaged).await?;
        let paths = take_lost(reply.slice, &mut listings, &known.missing)?;
        reply.lost_from = Some(damaged.digest);
        reply.lost_files = list_paths(&paths)?;
        reply.lost_files_total = u64::try_from(paths.len()).unwrap_or(u64::MAX);
        reply.lost_parts = lost_parts;
        reply.lost_digest = Some(Blake3Digest::hash(&canonical_cbor(&paths)?));
        Ok(())
    }
}

/// Whether the stored root can stay as it is.
fn passes(evidence: &Evidence, candidates: &[Candidate]) -> bool {
    let stored = candidates.iter().find(|c| c.source == PlanSource::Store);
    evidence.passes_marks() && stored.is_some_and(|c| c.snapshot.is_complete)
}

/// The mark that selects `snapshot`, newer than all others.
fn newer_root(snapshot: &Snapshot, evidence: &Evidence, highest_seq: u64) -> NewerRoot {
    let latest = evidence.known_roots().map(|mark| mark.updated_at).max();
    let after_all = latest.map_or(0, |latest| latest.saturating_add(1));
    NewerRoot {
        created_at: snapshot.created_at,
        author: snapshot.author,
        mark: RootMark {
            seq: highest_seq,
            updated_at: snapshot.created_at.max(after_all),
            root_snapshot: snapshot.digest,
        },
    }
}

/// Creation of the oldest snapshot of `union-cas` that is newer than `base`, if one is known.
fn find_gap(
    evidence: &Evidence,
    base: Option<&Candidate>,
    candidates: &[Candidate],
    known: &Snapshots,
) -> Option<u64> {
    let readable = candidates.iter().map(|c| &c.snapshot);
    let readable = readable.filter(|snapshot| base.is_none_or(|base| base.is_before(snapshot)));
    let readable = readable.map(|snapshot| snapshot.created_at);
    // Of a snapshot that cannot be read only the time of its root is known, before which nothing
    // can have named its objects.
    let gone = evidence.known_roots();
    let gone = gone.filter(|mark| known.get(&mark.root_snapshot).is_none());
    let gone = gone.filter(|mark| {
        base.is_none_or(|base| {
            mark.seq > base.rank || (mark.seq == base.rank && base.source == PlanSource::Other)
        })
    });
    readable.chain(gone.map(|mark| mark.updated_at)).min()
}

/// Writes what a [`Planner`] has decided.
struct Writer<'a> {
    planner: &'a Planner<'a>,
    signer: &'a HybridSigningKeyPair,
    lock: &'a WorkerLockAuthority,
}

impl Writer<'_> {
    async fn carry_out(&self, confirmed: &Blake3Digest) -> Result<WorkerResponse> {
        let plans = self.planner.make_plans().await?;
        if root_plans_digest(&plans.replies())? != *confirmed {
            if plans.list.is_empty() {
                return Ok(WorkerResponse::Ok);
            }
            return Err(changed(&["the shared roots or their snapshots"]));
        }
        if let Some(plan) = plans
            .list
            .iter()
            .find(|p| p.reply.source == PlanSource::None)
        {
            let slice = plan.reply.slice;
            return Err(unsettled(&format!("no snapshot of '{slice}' is complete")));
        }
        // `coord` first, unlike in a publication: if this ends halfway, old refs with new objects
        // are whole, and the root of `union-cas` still says why it has to be replaced.
        let mut written = Vec::new();
        for plan in plans.list.iter().rev() {
            let root = self.replace(plan, &plans.missing).await?;
            written.push((plan.reply.slice, root));
        }
        let mut roots = RootMarks::default();
        for (slice, root) in written {
            self.check_written(slice, &root).await.map_err(|err| {
                unsettled(&format!(
                    "the root of '{slice}' was replaced, but its snapshot could not be found \
                     complete afterwards: {err}. Repeat the repair"
                ))
            })?;
            roots.set(slice, Some(root.mark()));
        }
        Ok(WorkerResponse::RootsRecovered { roots })
    }

    /// Store what the new root needs, and then the root.
    async fn replace(&self, plan: &Plan, missing: &BTreeSet<Blake3Digest>) -> Result<AcceptedRoot> {
        let (slice, replaced) = (plan.reply.slice, plan.evidence.stored.accepted());
        let seq = plan.highest_seq.checked_add(1);
        let seq = seq.ok_or_else(|| SpaceError::Validation {
            reason: "SliceRoot.seq overflow".into(),
        })?;
        let access = self.planner.reader.context.authority.access;
        let start = PublicationStart::sample(self.planner.reader.store, access).await?;
        let digest = match &plan.base {
            Some(base) if base.is_complete => base.digest,
            base => self.store_rest(plan, base.as_ref(), seq, missing).await?,
        };
        let roots = self.planner.roots();
        let draft = RootDraft {
            signer: self.signer,
            grant: Some(self.lock.grant.clone()),
            author: self.lock.member,
            slice,
            position: RootPosition {
                repaired_seq: Some(seq),
                ..RootPosition::new(seq, digest)
            },
            replaced: replaced.map(AcceptedRoot::root),
            condition: plan.evidence.stored.condition(),
        };
        let written = roots.write(start, draft).await.map_err(|err| match err {
            SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. } => {
                unsettled(&format!(
                    "the stored root of '{slice}' has changed since the question was asked. Run \
                     the command again"
                ))
            }
            other => other,
        })?;
        let snapshot = [s3_keys::snapshot(&digest)];
        roots.confirm(start, slice, &written, &snapshot).await?;
        let mark = plan.evidence.newest;
        assert!(mark.is_none_or(|mark| written.mark().passes(&mark)));
        Ok(written)
    }

    /// Store the listing of `base` without its lost files, or an empty one, as snapshot `seq`.
    /// The chunks of all other files are in packlets.
    async fn store_rest(
        &self,
        plan: &Plan,
        base: Option<&Snapshot>,
        seq: u64,
        missing: &BTreeSet<Blake3Digest>,
    ) -> Result<Blake3Digest> {
        let slice = plan.reply.slice;
        let mut listings = match base {
            Some(base) => self.planner.reader.listings(base).await?.0,
            None => vec![Listing::default()],
        };
        let lost = take_lost(slice, &mut listings, missing)?;
        assert_eq!(
            lost.len() as u64,
            if base.is_some() {
                plan.reply.lost_files_total
            } else {
                0
            }
        );
        let mut parts = BTreeSet::new();
        for part in listings.drain(1..) {
            let content = (Vec::new(), true);
            parts.insert(self.store_listing(plan, &part, content, seq).await?);
        }
        let content = (parts.into_iter().collect(), false);
        self.store_listing(plan, &listings[0], content, seq).await
    }

    async fn store_listing(
        &self,
        plan: &Plan,
        listing: &Listing,
        (parts, is_part): (Vec<Blake3Digest>, bool),
        seq: u64,
    ) -> Result<Blake3Digest> {
        let (slice, store) = (plan.reply.slice, self.planner.reader.store);
        let authority = &self.planner.reader.context.authority;
        let tree = listing.tree(slice)?;
        let time = StoreTime::sample(store, authority.access).await?;
        let created_at = time.date_record("snapshots/", Some(&self.lock.grant), None)?;
        let content = SnapshotContent {
            roots: tree.root.into(),
            parts,
            is_part,
        };
        let parent = plan.base.as_ref().map(|base| base.digest);
        let header = sign_snapshot_header(
            self.signer,
            authority.space_id,
            slice.kind(),
            None,
            0,
            seq,
            parent.filter(|_| !is_part),
            content,
            created_at,
            self.lock.member,
            Some(self.lock.grant.clone()),
        )?;
        let bundle = SnapshotBundle {
            header,
            directories: tree.directories,
            manifests: tree.manifests,
        };
        let bytes = encode_snapshot(authority.keys, &bundle)?;
        let digest = Blake3Digest::hash(&bytes);
        let key = s3_keys::snapshot(&digest);
        store.put(&key, bytes, PutCondition::Unconditional).await?;
        Ok(digest)
    }

    /// Read the root back and check its snapshot once more. A collection that was suspended past
    /// the end of its lock may have had a delete request under way.
    async fn check_written(&self, slice: SharedSlice, written: &AcceptedRoot) -> Result<()> {
        let stored = self
            .planner
            .roots()
            .judge(slice, Some(written.mark()))
            .await?;
        let Some(root) = stored.accepted() else {
            return Err(unsettled("the stored root does not count"));
        };
        let missing = self.planner.reader.missing_of(root).await?;
        match missing.map(|missing| missing.chunks.len()) {
            Some(0) => Ok(()),
            Some(count) => Err(unsettled(&format!("{count} chunks are in no packlet"))),
            None => Err(unsettled("the snapshot or a part of it cannot be read")),
        }
    }
}

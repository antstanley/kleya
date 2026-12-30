//! One look at the shared slices: reads what the bucket has, publishes what this host has changed,
//! and applies what others have.

use super::{
    bases::{
        is_creating, read_slice, set_creating, update, CoordBases, NewParts, StoredBases,
        UnionBases, OPERATION_HEADS,
    },
    coord::{CoordLocal, CoordOutcome, LocalRepo},
    heads::{HeadsMemory, HeadsOutcome, WaitingHeads},
    local::LocalShared,
    slice::{forget_adopted, CoordTurn, Place, Progress, SliceCache, SliceJob},
    union::{check_not_shared, Source, UnionOutcome},
};
use crate::{
    contributions::{
        apply::missing_commits,
        reader::Tips,
        repository::{find, Repository},
        tools::config_entries,
    },
    keep::Keeper,
    snapshot_build::{limited_by_area, Subject},
};
use serde::de::DeserializeOwned;
use space_core::{
    model::{SharedSlice, SpaceGrant, WorkspaceName},
    ports::RootMarkStore as _,
    shared::{repository_blocker, resolve, Ancestry, Bases, Head, RefClass, SliceBases},
    slice_roots::{RootStanding, StoredRoot, StoredRoots},
    Result, SpaceError,
};
use space_nfs::{crash_point, Capture};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, warn};

/// What a daemon remembers between two passes. All of it can be read again.
#[derive(Default)]
pub struct Memory {
    /// The grant that all of it was made with.
    grant: Option<SpaceGrant>,
    union: SliceCache,
    coord: SliceCache,
    ancestry: Ancestry,
    heads: HeadsMemory,
    union_progress: Progress,
    coord_progress: Progress,
    /// Heads among the operations of `jj` that wait for a flush of the workspaces.
    waiting: Option<WaitingHeads>,
    /// `ETag` of the root of `union-cas` whose files were looked for again, because some that this
    /// host had were deleted here.
    refilled: Option<String>,
    /// What the last pass found and said, if nothing was left for the next one.
    settled: Option<(Seen, PassReport)>,
}

/// What shows whether there is anything new.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    union: Option<String>,
    coord: Option<String>,
    heads: BTreeSet<String>,
    /// Workspaces of this host, and changes of its repository. Both decide which branches are in
    /// use here, and those are not applied.
    held: BTreeSet<WorkspaceName>,
    repository_changes: u64,
}

/// How a pass ended.
#[derive(Debug, Clone, Default)]
pub struct PassReport {
    /// Whether everything that was captured is stored.
    pub is_published: bool,
    /// Whether the stored state was applied, apart from what the rest of this names, and with the
    /// commits of every ref. Without a mount, nobody can tell whether these are here.
    pub is_applied: bool,
    /// `ETag` of the root of `union-cas` whose files are here.
    pub objects: Option<String>,
    /// Whether there was anything to publish or to apply.
    pub had_work: bool,
    /// What happened to refs and to paths in `shared/`.
    pub coord: CoordOutcome,
    /// What of this host the bucket will not have, by name.
    pub left_out: BTreeSet<String>,
    /// Why something is not applied.
    pub problem: Option<String>,
    /// Number of snapshots beside the first one that list the files of `union-cas`.
    pub parts: usize,
    /// How long the uploads of listings took.
    pub listing_upload: Duration,
}

/// The turn to replace the root of `coord`, for one attempt of a pass.
struct Turn {
    /// `None` while requests of programs can have it, as long as files are read and uploaded.
    held: Option<OwnedMutexGuard<CoordTurn>>,
    /// [`CoordTurn::changes`] when the attempt began.
    changes: u64,
}

/// Which roots there are, and what this host may do with them.
struct Places {
    union: Option<Place>,
    coord: Option<Place>,
}

fn etag(root: &StoredRoot) -> Option<String> {
    root.accepted().map(|root| root.etag().to_owned())
}

impl Memory {
    /// Why this host cannot show the repository that others share.
    fn repo_problem(&self, git_error: Option<String>) -> Option<String> {
        let stored = [&self.union, &self.coord].map(|cache| cache.stored.as_ref());
        let mut stored = stored.into_iter().flatten();
        let has_repo = stored.any(|slice| !slice.listing.repo.is_empty());
        let reason = git_error.filter(|_| has_repo)?;
        Some(format!("the shared repository is not applied: {reason}"))
    }

    /// Have the next pass look for every file that all hosts have, because some that this host had
    /// were deleted here. Returns `false` if that was done before for the same root.
    pub fn look_again(&mut self) -> bool {
        let root = self.union.stored.as_ref();
        let root = root.and_then(|stored| stored.root.as_ref());
        let etag = root.map(|root| root.etag().to_owned());
        if etag == self.refilled {
            return false;
        }
        self.union.forget_files();
        self.settled = None;
        self.refilled = etag;
        true
    }

    /// Forget what depends on the grant.
    pub fn change_grant(&mut self) {
        self.settled = None;
        self.union_progress.forget();
        self.coord_progress.forget();
    }
}

impl SliceJob {
    /// Do everything that can be done now.
    ///
    /// `coord` and the heads among the operations of `jj` follow only when `union-cas` is done,
    /// because they name what is in it.
    pub async fn run(&self, memory: &mut Memory, now_unix: u64) -> Result<PassReport> {
        if memory.grant.as_ref() != Some(&self.grant) {
            memory.change_grant();
            memory.grant = Some(self.grant.clone());
        }
        if let Some(report) = self.attempt(memory, now_unix, false).await? {
            return Ok(report);
        }
        // What is uploaded already need not be uploaded again, so nobody waits for long.
        let report = self.attempt(memory, now_unix, true).await?;
        report.ok_or_else(|| SpaceError::PublicationIncomplete {
            slice: SharedSlice::Coord,
            reason: "`shared/` has changed although nobody could change it".into(),
        })
    }

    /// Do everything that can be done now. Returns `None` if a request of a program changes
    /// `shared/` meanwhile, or if this host has another repository and has to begin again. Such
    /// requests wait for the whole attempt if it `is_alone`.
    async fn attempt(
        &self,
        memory: &mut Memory,
        now_unix: u64,
        is_alone: bool,
    ) -> Result<Option<PassReport>> {
        let edits = self.vfs().store().edits()?;
        let mut heads = self.stored_heads(&mut memory.heads).await?;
        if self.may_publish() && self.is_flushed_as_waiting(memory).await? {
            // This attempt reads newer ones, for which the workspaces have to be flushed again.
            self.merge_operations(memory).await?;
            heads = self.stored_heads(&mut memory.heads).await?;
        }
        // An older root must not come after one that a request has written.
        let turn = Arc::clone(&self.coord).lock_owned().await;
        let roots = self.roots().read_both().await?;
        let seen = Seen {
            union: etag(&roots.union_cas),
            coord: etag(&roots.coord),
            heads: heads.clone(),
            held: self.held.clone(),
            repository_changes: self.vfs().repository_changes(),
        };
        let has_edits = self.may_publish() && edits.has_unpublished_changes();
        let has_work = has_edits || self.creates_roots || memory.waiting.is_some();
        let settled = memory.settled.take();
        let settled = settled.filter(|(before, _)| *before == seen);
        if let Some((_, said)) = settled.filter(|_| !has_work) {
            memory.settled = Some((seen, said.clone()));
            return Ok(Some(said));
        }
        let mut report = if self.may_publish() {
            let published = self.publish(memory, roots, now_unix, (turn, is_alone));
            match published.await? {
                Some(report) => report,
                None => return Ok(None),
            }
        } else {
            match self.follow(memory, roots, turn).await? {
                Some(report) => report,
                None => return Ok(None),
            }
        };
        if let Some(waiting) = &mut memory.waiting {
            waiting.stored = heads;
            waiting.lacks_refs = report.coord.lacks_refs();
        }
        let merged = self.merge_operations(memory).await?;
        report.problem = report.problem.or(merged.problem);
        let took = self.listing_upload.load(Ordering::Relaxed);
        report.listing_upload = Duration::from_nanos(took);
        // The next pass tries again what has not worked.
        let is_done = !merged.is_waiting && !report.coord.is_waiting() && report.problem.is_none();
        // What this host has just written, or deleted, is new to itself as well.
        if is_done && !report.had_work && memory.waiting.is_none() {
            let said = PassReport {
                listing_upload: Duration::ZERO,
                ..report.clone()
            };
            memory.settled = Some((seen, said));
        }
        Ok(Some(report))
    }

    /// Decide what this host, which may publish, does with both roots.
    async fn places(&self, roots: StoredRoots) -> Result<(Place, Place)> {
        let marks = self.marks.roots();
        if roots.lacks_objects() {
            return Err(SpaceError::Validation {
                reason: "the stored root of 'union-cas' is missing, but 'coord' is there; run \
                         `kleya space recover --shared`"
                    .into(),
            });
        }
        let is_first = roots.is_new(&marks) || is_creating(self.vfs())?;
        let StoredRoots { union_cas, coord } = roots;
        let mark = |slice| self.marks.root_mark(slice);
        let union = union_cas.standing(
            SharedSlice::UnionCas,
            mark(SharedSlice::UnionCas)?,
            is_first,
        );
        let coord = coord.standing(SharedSlice::Coord, mark(SharedSlice::Coord)?, is_first);
        // Nothing is written if one of them is blocked, because they are about each other.
        let (coord, _) = self.take_place::<CoordBases>(coord).await?;
        let (union, _) = self.take_place::<UnionBases>(union).await?;
        Ok((union, coord))
    }

    /// Everything that this host has of the shared data now.
    async fn capture(&self) -> Result<(Capture, LocalShared)> {
        let held = self.held.clone();
        self.blocking(move |vfs| {
            let capture = vfs.begin_shared_capture()?;
            let local = LocalShared::read(vfs, &capture.view, &held)?;
            Ok((capture, local))
        })
        .await
    }

    async fn publish(
        &self,
        memory: &mut Memory,
        roots: StoredRoots,
        now_unix: u64,
        (mut turn, is_alone): (OwnedMutexGuard<CoordTurn>, bool),
    ) -> Result<Option<PassReport>> {
        let (union, coord) = self.places(roots).await?;
        self.load(SharedSlice::Coord, coord.root.as_ref(), &mut turn.cache)
            .await?;
        memory.coord.clone_from(&turn.cache);
        let turn = Turn {
            changes: turn.changes,
            held: is_alone.then_some(turn),
        };
        self.load(
            SharedSlice::UnionCas,
            union.root.as_ref(),
            &mut memory.union,
        )
        .await?;
        let (capture, mut local) = self.capture().await?;
        let is_first = union.root.is_none() && !union.is_repair();
        if is_first && local.is_empty() && !self.creates_roots {
            // The first host with anything to share writes the first roots.
            self.confirm(capture.until_ns, BTreeSet::new()).await?;
            return Ok(Some(PassReport {
                is_published: true,
                is_applied: true,
                ..PassReport::default()
            }));
        }
        if is_first {
            self.blocking(|vfs| set_creating(vfs, true)).await?;
        }
        if self.restarts_repository(&local, memory).await? {
            return Ok(None);
        }
        let source = Source {
            view: capture.view,
            pin: Arc::new(capture.pin),
        };
        let mut left_out = BTreeSet::new();
        let repo = self.repository(&mut local, &mut left_out).await?;
        // A repository that is not shared has not replaced the operations of others.
        let heads = repo
            .is_some()
            .then(|| std::mem::take(&mut local.repository.heads));
        self.begin(&mut memory.union_progress, now_unix).await?;
        let objects = self
            .publish_objects(union, &source, &mut local, memory, &mut left_out)
            .await?;
        self.begin(&mut memory.coord_progress, now_unix).await?;
        let own = (&source, repo, &mut local);
        let names = self.publish_names(coord, turn, own, memory, &mut left_out);
        let Some(names) = names.await? else {
            return Ok(None);
        };
        self.confirm(capture.until_ns, limited_by_area(&left_out))
            .await?;
        memory.waiting = heads.map(|local| WaitingHeads {
            until_ns: capture.until_ns,
            local,
            ..WaitingHeads::default()
        });
        self.keep_content(memory).await?;
        let had_work = objects.is_published || names.is_published;
        let mut report = report_of(&objects, names, left_out, had_work, memory);
        report.problem = report
            .problem
            .or_else(|| memory.repo_problem(local.git_error));
        Ok(Some(report))
    }

    async fn publish_objects(
        &self,
        place: Place,
        source: &Source,
        local: &mut LocalShared,
        memory: &mut Memory,
        left_out: &mut BTreeSet<String>,
    ) -> Result<UnionOutcome> {
        let (cache, progress) = (&mut memory.union, &mut memory.union_progress);
        let stored = cache.stored.clone().unwrap_or_default();
        let (repository, area) = (&mut local.repository, &mut local.artifacts);
        let stored = self.store_union(source, repository, area, &stored, progress);
        let (files, gone) = Box::pin(stored).await?;
        self.check_gone::<UnionBases>(&gone, cache)?;
        left_out.extend(gone);
        left_out.append(&mut local.artifacts.left_out);
        let published = self.publish_union(place, files, cache, progress).await?;
        if published.is_published {
            progress.forget();
        }
        Ok(published)
    }

    /// Fail if a file that all hosts have cannot be read here.
    fn check_gone<T: StoredBases>(&self, gone: &BTreeSet<String>, cache: &SliceCache) -> Result<()>
    where
        SliceBases<T>: DeserializeOwned,
    {
        let mut known: SliceBases<T> = read_slice(self.vfs().store())?;
        let stored = cache.stored.clone().unwrap_or_default();
        check_not_shared(&mut known.bases, gone, &stored)
    }

    /// Publish what `coord` holds, unless `shared/` has changed since the attempt began.
    async fn publish_names(
        &self,
        place: Place,
        turn: Turn,
        (source, repo, local): (&Source, Option<LocalRepo>, &mut LocalShared),
        memory: &mut Memory,
        left_out: &mut BTreeSet<String>,
    ) -> Result<Option<CoordOutcome>> {
        let progress = &mut memory.coord_progress;
        let carry = memory.coord.chunks().cloned().unwrap_or_default();
        let stored = self.store_coord(source, repo, &mut local.shared, &carry, progress);
        let (files, gone) = Box::pin(stored).await?;
        self.check_gone::<CoordBases>(&gone, &memory.coord)?;
        left_out.extend(gone);
        left_out.append(&mut local.shared.left_out);
        let Turn { held, changes } = turn;
        let mut turn = match held {
            Some(turn) => turn,
            None => Arc::clone(&self.coord).lock_owned().await,
        };
        if turn.changes != changes {
            return Ok(None);
        }
        let ancestry = &mut memory.ancestry;
        let names = self.publish_coord(place, files, source, &mut turn, ancestry, progress);
        let names = Box::pin(names).await?;
        memory.coord.clone_from(&turn.cache);
        if names.is_published {
            progress.forget();
        }
        self.blocking(|vfs| {
            if is_creating(vfs)? {
                set_creating(vfs, false)?;
            }
            Ok(())
        })
        .await?;
        Ok(Some(names))
    }

    /// Apply what others have published, on a host that publishes nothing itself. What is missing
    /// or refused stays as it was applied last.
    async fn follow(
        &self,
        memory: &mut Memory,
        roots: StoredRoots,
        mut turn: OwnedMutexGuard<CoordTurn>,
    ) -> Result<Option<PassReport>> {
        let mut places = Places {
            union: None,
            coord: None,
        };
        let mut problem = None;
        for root in [roots.coord, roots.union_cas] {
            let StoredRoot::Accepted(root) = root else {
                if let StoredRoot::Refused(refused) = root {
                    problem.get_or_insert(refused.error.to_string());
                }
                continue;
            };
            let standing = RootStanding::Merge(root);
            let is_coord = matches!(&standing, RootStanding::Merge(root)
                if root.root().slice == SharedSlice::Coord.kind());
            if is_coord {
                places.coord = Some(self.take_place::<CoordBases>(standing).await?.0);
            } else {
                places.union = Some(self.take_place::<UnionBases>(standing).await?.0);
            }
        }
        let (Some(union), Some(coord)) = (places.union, places.coord) else {
            return Ok(Some(PassReport {
                is_applied: problem.is_none(),
                problem,
                ..PassReport::default()
            }));
        };
        self.load(
            SharedSlice::UnionCas,
            union.root.as_ref(),
            &mut memory.union,
        )
        .await?;
        self.load(SharedSlice::Coord, coord.root.as_ref(), &mut turn.cache)
            .await?;
        memory.coord.clone_from(&turn.cache);
        let held = self.held.clone();
        let captured = self.blocking(move |vfs| {
            let view = vfs.store().view()?;
            let local = LocalShared::read(vfs, &view, &held)?;
            Ok(local)
        });
        let mut local = captured.await?;
        if self.restarts_repository(&local, memory).await? {
            return Ok(None);
        }
        let repo = self.repository(&mut local, &mut BTreeSet::new()).await?;
        let stored = memory.union.stored.clone().unwrap_or_default();
        let objects = self.follow_union(&local.artifacts, &stored).await?;
        let has_repo = repo.is_some();
        let files = CoordLocal::known(repo, &local.shared);
        let names = self.follow_coord(files, &mut turn, &mut memory.ancestry);
        let names = names.await?;
        drop(turn);
        memory.waiting = has_repo.then(|| WaitingHeads {
            local: local.repository.heads,
            ..WaitingHeads::default()
        });
        self.keep_content(memory).await?;
        let unpublished = limited_by_area(&names.unpublished);
        let mut report = report_of(&objects, names, unpublished, false, memory);
        report.problem = report
            .problem
            .or_else(|| memory.repo_problem(local.git_error));
        Ok(Some(report))
    }

    /// Begin again with the repository, or the part of it that is of `jj`, if it is not the one of
    /// the last pass. Everything that it lacks comes from the store then.
    async fn restarts_repository(&self, local: &LocalShared, memory: &mut Memory) -> Result<bool> {
        let repository = &local.repository;
        if !repository.has_head() {
            return Ok(false);
        }
        let facts = repository.facts();
        let known: SliceBases<CoordBases> = read_slice(self.vfs().store())?;
        let mut changed = known.clone();
        let NewParts { git, jj } = changed.bases.compare_repository(&facts);
        if changed == known {
            return Ok(false);
        }
        let is_new = git || jj;
        self.blocking(move |vfs| {
            if is_new {
                warn!(
                    git,
                    jj, "the repository is another one, and gets what all hosts have"
                );
                // This comes first, because only the bases tell that it is necessary.
                forget_adopted(vfs)?;
                crash_point();
            }
            vfs.change_shared(|change| {
                if jj {
                    update(
                        change,
                        OPERATION_HEADS,
                        |heads: &mut Bases<String, Head>| {
                            *heads = Bases::default();
                            Ok(())
                        },
                    )?;
                }
                // Requests in `shared/` change the bases as well.
                let compare = |known: &mut SliceBases<CoordBases>| {
                    known.bases.compare_repository(&facts);
                    Ok(())
                };
                update(change, CoordBases::NAME, compare).map(Some)
            })
            .map(drop)
        })
        .await?;
        if is_new {
            memory.union.forget_files();
        }
        Ok(is_new)
    }

    /// Whether the repository of this host had refs that are shared.
    fn had_refs(&self) -> Result<bool> {
        let known: SliceBases<CoordBases> = read_slice(self.vfs().store())?;
        Ok(known.bases.refs.has_refs())
    }

    /// What of the repository is shared, or `None` if nothing can be. Names what stays here in
    /// `left_out`.
    async fn repository(
        &self,
        local: &mut LocalShared,
        left_out: &mut BTreeSet<String>,
    ) -> Result<Option<LocalRepo>> {
        let repository = &mut local.repository;
        if !repository.has_head() && self.had_refs()? {
            // It was deleted, or is about to be. The branches of the others stay.
            left_out.insert("repository: it has no `HEAD`".into());
            *repository = Repository::default();
            return Ok(None);
        }
        let config = match config_entries(&repository.config).await {
            Ok(config) => config,
            // A host that has no commits may have no Git either, and shares files all the same.
            Err(error) if repository.is_unused() => {
                local.git_error = Some(error.to_string());
                *repository = Repository::default();
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let pairs = config
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()));
        let names = repository.names.iter().map(String::as_str);
        if let Some(reason) = repository_blocker(names, pairs) {
            left_out.insert(format!("repository: {reason}"));
            *repository = Repository::default();
            return Ok(None);
        }
        left_out.extend(repository.refs.unreadable.iter().cloned());
        left_out.extend(repository.left_in_worktrees());
        let skipped = repository.refs.skipped.iter();
        let skipped = skipped.filter(|name| name.class() == RefClass::HostLocal);
        left_out.extend(skipped.map(ToString::to_string));
        let refs = &repository.refs.refs;
        let tips = Tips {
            refs: refs.values().filter_map(|it| resolve(refs, it)).collect(),
            // Snapshots of the workspaces have what their files name.
            staged: BTreeSet::new(),
            named: BTreeSet::new(),
        };
        if self.may_publish() {
            let tools = self.tools();
            let (vfs, reader) = (self.vfs(), &self.reader);
            repository
                .take_needed(vfs, reader, tools, Some(tips))
                .await?;
        }
        let held = local.held.clone();
        Ok(Some(LocalRepo::new(repository, held, &config)))
    }

    /// Merge the heads among the operations of `jj`, once the workspaces are stored as they were
    /// when these heads were read. Another host that takes one over would otherwise find
    /// operations that are newer than its files.
    async fn merge_operations(&self, memory: &mut Memory) -> Result<HeadsOutcome> {
        let Some(waiting) = memory.waiting.clone() else {
            return Ok(HeadsOutcome::default());
        };
        let WaitingHeads { local, stored, .. } = &waiting;
        if local.is_empty() && stored.is_empty() {
            memory.waiting = None;
            return Ok(HeadsOutcome::default());
        }
        let view = self.blocking(|vfs| vfs.store().view()).await?;
        let is_ready = self.is_flushed_until(waiting.until_ns).await?;
        let is_new = local.iter().any(|head| !stored.contains(head));
        let waits = self.may_publish() && is_new && !is_ready;
        self.blocking(move |vfs| vfs.set_operations_wait(waits))
            .await?;
        if waits {
            return Ok(HeadsOutcome::default());
        }
        let heads = self.merge_heads(&view, &waiting, &mut memory.heads);
        let merged = heads.await?;
        memory.waiting = None;
        if let Some(id) = merged.missing.first() {
            debug!(id, "an operation of jj is not here");
            // It may have been here before. If not, looking again for each root is enough.
            if memory.look_again() {
                self.blocking(forget_adopted).await?;
            }
        }
        Ok(merged)
    }

    /// Whether nothing but a pass is missing for the heads that wait.
    async fn is_flushed_as_waiting(&self, memory: &Memory) -> Result<bool> {
        match &memory.waiting {
            Some(waiting) => self.is_flushed_until(waiting.until_ns).await,
            None => Ok(false),
        }
    }

    /// Whether the workspaces of `jj` are stored as they were at `until_ns`, or later.
    async fn is_flushed_until(&self, until_ns: u64) -> Result<bool> {
        let held = self.held.clone();
        self.blocking(move |vfs| {
            let (view, edits) = (vfs.store().view()?, vfs.store().edits()?);
            for workspace in &held {
                let is_stored =
                    edits.stored_until_ns(workspace) >= until_ns || !edits.is_unflushed(workspace);
                if !is_stored && find(&view, &format!("ws/{workspace}/.jj"))?.is_some() {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await
    }

    /// Note that everything captured until `until_ns` is stored, except for what `left_out` names.
    async fn confirm(&self, until_ns: u64, left_out: BTreeSet<String>) -> Result<()> {
        self.blocking(move |vfs| vfs.confirm_shared(until_ns, left_out))
            .await
    }

    /// Store the content of files whose chunks no root names any more, and rely on those that the
    /// roots name now.
    async fn keep_content(&self, memory: &Memory) -> Result<()> {
        let caches = [
            (SharedSlice::UnionCas, &memory.union),
            (SharedSlice::Coord, &memory.coord),
        ];
        for (slice, cache) in caches {
            let Some(chunks) = cache.chunks() else {
                continue;
            };
            let before = self.vfs().carried_by(slice);
            let Some(before) = before.filter(|before| !Arc::ptr_eq(before, chunks)) else {
                self.vfs().carry_chunks(slice, Arc::clone(chunks));
                continue;
            };
            let leaving = self
                .vfs()
                .stop_carrying(slice, &before, Some(Arc::clone(chunks)));
            let keeper = Keeper {
                vfs: Arc::clone(self.vfs()),
                subject: Subject::Slice(slice),
                held: self.held.clone(),
            };
            keeper.keep(leaving).await?;
        }
        Ok(())
    }
}

fn report_of(
    objects: &UnionOutcome,
    names: CoordOutcome,
    left_out: BTreeSet<String>,
    had_work: bool,
    memory: &Memory,
) -> PassReport {
    let stopped = objects.stopped_at.as_ref();
    let problem = stopped.map(|path| format!("'artifacts/{path}' has changed meanwhile"));
    let stopped_at = names.stopped_at.as_ref();
    let problem =
        problem.or_else(|| stopped_at.map(|path| format!("'shared/{path}' has changed meanwhile")));
    let missing = names.incomplete.first().filter(|_| names.lacks_commits);
    let missing = missing.map(missing_commits);
    let locked = names.locked.as_ref().map(|name| {
        format!(
            "the shared '{name}' is not applied, because a Git command has locked it, and new \
             operations of jj wait for it. If no such command is running, delete \
             'repo/.git/{name}.lock' and 'repo/.git/packed-refs.lock'"
        )
    });
    let objects = memory.union.stored.as_ref();
    let objects = objects.and_then(|stored| stored.root.as_ref());
    PassReport {
        is_published: true,
        is_applied: !names.lacks_commits,
        objects: objects.map(|root| root.etag().to_owned()),
        had_work: had_work || stopped.is_some(),
        left_out,
        problem: problem.or(missing).or(locked),
        parts: memory.union.stored.as_ref().map_or(0, |it| it.parts.len()),
        coord: names,
        listing_upload: Duration::ZERO,
    }
}

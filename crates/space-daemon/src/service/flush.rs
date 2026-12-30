//! Flushes: a workspace's tree is stored and committed, as "Flush" in
//! `03-sparse-storage-and-s3.md` specifies.
//!
//! The state of the daemon is locked only to begin a snapshot, to update the lease, and to record
//! the result. In between, other requests and programs go on. So a flush begins with a copy of
//! what it needs, and each time the state is locked again, it goes on only if the workspace is
//! still held with the same lease, grant and keys.

use super::{
    durable::{error_text, put_carry},
    jj_setting::JJ_CONFIG,
    state::{AttachedSpace, DaemonState},
    turns::HasKeys,
    ActiveLease, OwnRecord, SpaceDaemon,
};
use crate::{
    attestations::upload_journal,
    contributions::{
        bases_name,
        carried::{carried_name, is_carried},
        tools::RepoTools,
        Unrestored,
    },
    lease_marks::LeaseMarksFile,
    limits::{CONTRIBUTION_TOOL_TIMEOUT, LEASE_UPDATE_TIMEOUT},
    snapshot_build::{
        store_snapshot, Contribution, LinkedJob, LinkedSource, SnapshotJob, StoredTree, Subject,
        UploadProgress, Uploader,
    },
    snapshot_sync::empty_workspace_digest,
};
use kleya_ipc::ProgramPlace;
use space_core::{
    access::KnownAccess,
    authority::{AcceptedLease, RecordAuthority},
    crypto::{s3_keys, AttachSubkeys, SnapshotRoots, SpaceDomainKeys},
    leases::{CurrentLease, FlushOutcome, FlushStart, HeldLease, WorkspaceLeaseManager},
    limits::FLUSH_COMMIT_ATTEMPTS_MAX,
    model::{
        Blake3Digest, CommitAttestation, ControlFrame, IrohEndpointId, LeaseMode, SliceKind,
        SpaceConfig, SpaceGrant, StoreCopyWindow, WorkspaceName,
    },
    ports::ObjectStore,
    shared::encode_branches,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{crash_point, storage::EditState, Capture, FlushedFile, SpaceVfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{MappedMutexGuard, MutexGuard},
    time::Instant,
};
use tracing::{debug, info, warn};

/// Attestations that this daemon signed, by the payload that they are for.
pub(super) type OwnAttestations = Arc<Mutex<BTreeMap<Blake3Digest, OwnRecord<CommitAttestation>>>>;

/// Result of a flush.
pub(super) struct Flushed {
    /// The snapshot that contains every edit made before.
    pub(super) snapshot: Blake3Digest,
    /// Whether the snapshot has an older contribution than it should have, or none.
    is_behind: bool,
}

/// Result of one attempt to flush a workspace.
pub(super) enum FlushAttempt {
    /// The snapshot is committed, and nothing it needs can be collected.
    Confirmed(Flushed),
    /// The commit is not certain to last, or did not take place, for the given reason.
    Repeat(String),
}

/// What a flush uses of an attachment while the state of the daemon is not locked.
pub(super) struct FlushJob {
    pub(super) workspace: WorkspaceName,
    config: SpaceConfig,
    pub(super) grant: SpaceGrant,
    subkeys: AttachSubkeys,
    domain_keys: Arc<SpaceDomainKeys>,
    known: KnownAccess,
    store_copies: Vec<StoreCopyWindow>,
    marks: Arc<LeaseMarksFile>,
    pub(super) store: Arc<dyn ObjectStore>,
    pub(super) vfs: Arc<SpaceVfs>,
    host_endpoint: IrohEndpointId,
    ignore: SpaceIgnore,
    /// Where Git and `jj` can read the repository.
    files_at: Option<PathBuf>,
    /// Whether the workspace carries the shared areas, and whether it is the one that has to.
    carries_areas: bool,
    is_contributor: bool,
    /// Whether the snapshots repeat what the last holder contributed.
    is_carried: bool,
    attestations: OwnAttestations,
    /// Lease that the flush replaces.
    pub(super) held: HeldLease,
    mode: LeaseMode,
    pub(super) carry: Arc<BTreeSet<Blake3Digest>>,
    confirmed: Blake3Digest,
    confirmed_roots: Option<SnapshotRoots>,
    /// Kept by whatever uses the keys after the flush was stopped.
    guard: HasKeys,
}

/// Who holds the workspace that is about to be flushed.
enum Holder {
    /// This host. A flush of the tree that was confirmed last changes nothing, unless other hosts
    /// refuse the lease.
    ThisHost { is_refused: bool },
    /// Another host, by this lease.
    Another(Box<AcceptedLease>),
}

/// A capture, and what is needed to store it.
pub(super) struct Begun {
    pub(super) start: FlushStart,
    pub(super) capture: Capture,
    pub(super) snapshot: SnapshotJob<HasKeys>,
}

/// A stored snapshot that the lease is about to name.
struct Commit {
    start: FlushStart,
    /// Every edit until this change time is in the snapshot.
    until_ns: u64,
    digest: Blake3Digest,
    roots: SnapshotRoots,
    /// What it contributes, or why its contribution is an older one.
    contributed: std::result::Result<Contribution, String>,
    /// Chunks that it names.
    named: Arc<BTreeSet<Blake3Digest>>,
    /// Objects that have to exist once the lease names the snapshot.
    objects: Vec<String>,
    files: Vec<FlushedFile>,
}

impl FlushJob {
    pub(super) fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.domain_keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    pub(super) fn lease_manager(&self) -> WorkspaceLeaseManager<'_> {
        let marks = self.marks.as_ref();
        WorkspaceLeaseManager::new(self.authority(), self.store.as_ref(), marks)
    }

    /// Roots of the trees that are confirmed and that the lease names, if they are known.
    fn known_roots(&self) -> Option<SnapshotRoots> {
        let is_named = self.held.lease().root_snapshot == self.confirmed;
        self.confirmed_roots.filter(|_| is_named)
    }

    fn records_mode(&self) -> bool {
        self.held.lease().mode == self.mode
    }

    /// Store the commit attestations that wait in the journal, dropping the ones that are too
    /// late to verify. Commits must be verifiable by the time others see them.
    async fn upload_attestations(&self) -> Result<()> {
        let discard = |payload: &Blake3Digest| {
            let own = self.attestations.lock();
            own.unwrap_or_else(PoisonError::into_inner).remove(payload);
        };
        let (store, local) = (self.store.as_ref(), self.vfs.store());
        upload_journal(store, &self.domain_keys, &self.known, local, discard).await
    }
}

impl AttachedSpace {
    fn flush_job(&self, workspace: &WorkspaceName, keys: &HasKeys) -> Result<FlushJob> {
        let active = self.active_lease(workspace)?;
        let is_contributor = self.contributor() == Some(workspace);
        let edits = self.local.store().edits()?;
        Ok(FlushJob {
            files_at: self.files_at(),
            // The last one goes on until the new one has taken over.
            carries_areas: is_contributor || edits.holds_areas(workspace),
            is_contributor,
            is_carried: is_carried(self.local.store(), workspace)?,
            workspace: workspace.clone(),
            config: self.config.clone(),
            grant: self.grant.clone(),
            subkeys: self.subkeys.clone(),
            domain_keys: Arc::new(self.subkeys.domain_keys.clone()),
            known: self.known.clone(),
            store_copies: self.store_copies.clone(),
            marks: Arc::clone(&self.marks),
            store: Arc::clone(&self.store),
            vfs: Arc::clone(&self.vfs),
            host_endpoint: self.host_endpoint,
            ignore: self.ignore.clone(),
            attestations: Arc::clone(&self.attestations_by_payload),
            held: active.held.clone(),
            mode: active.mode,
            carry: Arc::clone(&active.carry),
            confirmed: active.confirmed,
            confirmed_roots: active.confirmed_roots,
            guard: Arc::clone(keys),
        })
    }

    /// The workspace whose snapshots carry the shared areas of this host: the first one that it
    /// can flush. A host that publishes in the shared slices needs none.
    ///
    /// One that is outdated may not publish there, and does as if its grant were limited.
    pub(super) fn contributor(&self) -> Option<&WorkspaceName> {
        if self.writes_shared() && !self.holds_back() {
            return None;
        }
        let mut leases = self
            .leases
            .iter()
            .filter(|(_, active)| !active.is_superseded);
        let found = leases.find(|(workspace, _)| self.grant.allows_workspace_write(workspace));
        found.map(|(workspace, _)| workspace)
    }

    /// Whether the workspace is still held with the lease, grant and keys of `job`.
    fn goes_on(&self, job: &FlushJob) -> bool {
        let same_lease = |active: &ActiveLease| active.held.accepted() == job.held.accepted();
        self.leases.get(&job.workspace).is_some_and(same_lease)
            && self.grant == job.grant
            && self.subkeys.domain_keys.key_id == job.domain_keys.key_id
    }
}

fn changed_meanwhile() -> FlushAttempt {
    FlushAttempt::Repeat("the lease, the grant or the keys have changed".into())
}

/// Whether the bucket has a snapshot with this digest.
fn is_stored(snapshot: &Blake3Digest) -> bool {
    *snapshot != empty_workspace_digest()
}

impl SpaceDaemon {
    /// Store and commit every edit made in `workspace` until now. A flush that is under way is
    /// waited for first.
    ///
    /// If another host has taken the workspace, its edits are stored in quarantine, and this
    /// fails with `LeaseFenced`.
    pub async fn flush_workspace(&self, workspace: &WorkspaceName) -> Result<Blake3Digest> {
        self.drop_ended_grant().await;
        let mut turn = self.flushes.turn(workspace).await;
        Box::pin(self.flush_by_turn(&mut turn.progress, workspace)).await
    }

    /// Flush a workspace whose turn the caller has, and keep the reason if that fails.
    pub(super) async fn flush_by_turn(
        &self,
        progress: &mut UploadProgress,
        workspace: &WorkspaceName,
    ) -> Result<Blake3Digest> {
        self.lock_attached().await?.active_lease(workspace)?;
        let _flushing = self.flushes.begin(workspace);
        self.keep_unreachable_commits(false).await;
        self.publish_before_flush().await;
        let (keys, stop) = self.flushes.keys().await;
        let began = Instant::now();
        let flushed = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            flushed = self.flush_steps(progress, workspace, &keys) => Some(flushed),
        };
        // Whoever stops the flushes has locked the state, and waits for this.
        drop(keys);
        let attached = self.lock_attached().await;
        let Some(flushed) = flushed else {
            let stopped = super::stopped("the flush");
            return Err(attached.map_or_else(|refused| refused, |_| stopped));
        };
        let has_failed = flushed.as_ref().map_or(true, |done| done.is_behind);
        self.flushes
            .change_pace(workspace, |pace| pace.note(began, has_failed));
        if let Ok(mut attached) = attached {
            if let Some(active) = attached.leases.get_mut(workspace) {
                active.note_result(workspace, flushed.as_ref().err());
            }
        }
        flushed.map(|done| done.snapshot)
    }

    async fn flush_steps(
        &self,
        progress: &mut UploadProgress,
        workspace: &WorkspaceName,
        keys: &HasKeys,
    ) -> Result<Flushed> {
        let mut last_reason = String::new();
        for attempt in 1..=FLUSH_COMMIT_ATTEMPTS_MAX {
            // Each attempt uses the keys and revocations that are current when it starts.
            let reason = match Box::pin(self.try_flush(progress, workspace, keys)).await {
                Ok(FlushAttempt::Confirmed(flushed)) => return Ok(flushed),
                Ok(FlushAttempt::Repeat(reason)) => reason,
                // The keys of an object may have come with a record that is not read yet.
                Err(err @ (SpaceError::AccessChanged | SpaceError::UnknownKeyId { .. })) => {
                    err.to_string()
                }
                Err(err) => return Err(err),
            };
            debug!(%workspace, attempt, %reason, "flush has to be repeated");
            last_reason = reason;
        }
        Err(SpaceError::FlushIncomplete {
            workspace: workspace.clone(),
            reason: format!("not confirmed in {FLUSH_COMMIT_ATTEMPTS_MAX} attempts: {last_reason}"),
        })
    }

    /// Commit the current tree of `workspace` with a snapshot, and confirm that it will last.
    async fn try_flush(
        &self,
        progress: &mut UploadProgress,
        workspace: &WorkspaceName,
        keys: &HasKeys,
    ) -> Result<FlushAttempt> {
        let mut job = self.begin_job(workspace, keys).await?;
        let is_refused = match self.find_holder(&mut job).await? {
            Some(Holder::ThisHost { is_refused }) => is_refused,
            Some(Holder::Another(winning)) => {
                return Box::pin(self.quarantine_and_leave(&job, &winning, progress)).await;
            }
            None => return Ok(changed_meanwhile()),
        };
        job.upload_attestations().await?;
        let known_roots = job.known_roots().filter(|_| !is_refused);
        let edits = job.vfs.store().edits()?;
        let is_clean = edits.state(workspace) == EditState::Clean
            && !edits.wants_contribution(workspace, job.is_contributor);
        if known_roots.is_some() && job.records_mode() && is_clean {
            return Ok(FlushAttempt::Confirmed(Flushed {
                snapshot: job.confirmed,
                is_behind: false,
            }));
        }
        let Some(mut begun) = self.begin_snapshot(&job, progress).await? else {
            return Ok(changed_meanwhile());
        };
        begun.snapshot.known_roots = known_roots;
        // Any other snapshot may lack one: it was refused, or could not be confirmed.
        let is_confirmed = job.held.lease().root_snapshot == job.confirmed;
        begun.snapshot.reuses_parts = is_confirmed && !is_refused;
        let until_ns = begun.capture.until_ns;
        let stored = store_snapshot(&begun.snapshot, begun.capture, progress).await?;
        if let Some(snapshot) = &stored.snapshot {
            self.flushes
                .change_pace(workspace, |pace| pace.note_listing(snapshot.snap_upload));
        }
        crash_point();
        let commit = Commit::new(&job, begun.start, until_ns, stored);
        self.commit(&job, commit, progress).await
    }

    /// Read the access record, and copy what the flush needs of the attachment.
    async fn begin_job(&self, workspace: &WorkspaceName, keys: &HasKeys) -> Result<FlushJob> {
        let source = {
            let attached = self.lock_attached().await?;
            attached.active_lease(workspace)?;
            Arc::clone(&attached.source)
        };
        let followed = self.access.refresh(&source).await?;
        let mut attached = self.lock_attached().await?;
        self.adopt(&mut attached, followed).await?;
        attached.check_writable()?;
        if !attached.grant.allows_workspace_write(workspace) {
            return Err(SpaceError::Unauthorized {
                reason: format!(
                    "SpaceGrant does not permit flushing workspace '{workspace}', whose edits \
                     are kept until a grant does"
                ),
            });
        }
        attached.verify_grant(self.options.clock.now_unix())?;
        let held = &attached.active_lease(workspace)?.held;
        if !held.is_signed_by(self.member_signer.public_key()) {
            // If another host has the workspace, what follows finds that out as well.
            let limit = self.lease_update_limit(&attached);
            within(limit, self.take_up_lease(&mut attached, workspace)).await?;
        }
        attached.flush_job(workspace, keys)
    }

    /// Find out who holds the workspace, before anything is uploaded over a bucket that has gone
    /// back to an older lease. Goes on from an update of this host whose answer was lost.
    ///
    /// Returns `None` if the attachment has changed.
    async fn find_holder(&self, job: &mut FlushJob) -> Result<Option<Holder>> {
        let asked = self.options.clock.moment();
        let current = job.lease_manager().current(&job.held).await?;
        let is_refused = matches!(current, CurrentLease::OwnRefused(_));
        let own = match current {
            CurrentLease::Taken(winning) => return Ok(Some(Holder::Another(Box::new(winning)))),
            CurrentLease::Own(own) | CurrentLease::OwnRefused(own) => own,
        };
        self.note_held(&job.workspace, asked);
        let is_known = own == *job.held.accepted();
        if !is_known || !(is_refused || job.vfs.is_carrying(&job.workspace)) {
            let mut attached = self.lock_attached().await?;
            if !attached.goes_on(job) {
                return Ok(None);
            }
            if !is_known {
                let limit = self.lease_update_limit(&attached);
                let updated = self.go_on_from_stored(&mut attached, &job.workspace, own);
                within(limit, updated).await?;
                *job = attached.flush_job(&job.workspace, &job.guard)?;
            }
            if !is_refused {
                job.vfs.carry_chunks(&job.workspace, Arc::clone(&job.carry));
            }
        }
        Ok(Some(Holder::ThisHost { is_refused }))
    }

    /// Hold `own`, a lease that this host has stored without learning that it had succeeded.
    async fn go_on_from_stored(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        own: AcceptedLease,
    ) -> Result<()> {
        if own.lease().holder.is_none() {
            return self.reattach(attached, workspace, &own).await;
        }
        self.go_on_from(attached, workspace, own).await
    }

    /// Begin a snapshot that has every edit made until now. Returns `None` if the attachment has
    /// changed.
    pub(super) async fn begin_snapshot(
        &self,
        job: &FlushJob,
        progress: &mut UploadProgress,
    ) -> Result<Option<Begun>> {
        let (store, key_id) = (job.store.as_ref(), job.domain_keys.key_id);
        let now = self.options.clock.now_unix();
        let earlier = progress.resume(key_id, now).cloned();
        let start = if let Some(start) = earlier {
            start
        } else {
            let began = Instant::now();
            let start = FlushStart::sample(store, &job.known, &job.workspace).await?;
            progress.begin(start.clone(), began, now, key_id);
            start
        };
        let copy = self.lock_attached().await?.live_copy().cloned();
        // No pass changes the store before the capture has begun.
        let _turn = match &copy {
            Some(copy) => Some(copy.begin_reading().await?),
            None => None,
        };
        let mut attached = self.lock_attached().await?;
        if !attached.goes_on(job) {
            return Ok(None);
        }
        // Read before the capture, which then has everything that was taken over.
        let unrestored = Unrestored::read(job.vfs.store(), &job.workspace)?;
        let active = attached.active_lease_mut(&job.workspace)?;
        active.seq = active.seq.saturating_add(1);
        let seq = active.seq;
        let capture = job.vfs.begin_capture(&job.workspace, job.is_contributor)?;
        drop(attached);
        let files = Uploader {
            vfs: Arc::clone(&job.vfs),
            store: Arc::clone(&job.store),
            packlet_index: Arc::clone(&self.packlet_index),
            keys: Arc::clone(&job.domain_keys),
            ignore: job.ignore.clone(),
            carry: Arc::clone(&job.carry),
            uploads_all: false,
            subject: Subject::Workspace(job.workspace.clone()),
            guard: Arc::clone(&job.guard),
        };
        let snapshot = SnapshotJob {
            files,
            content: Arc::clone(&self.content),
            signer: Arc::clone(&self.member_signer),
            grant: job.grant.clone(),
            access: job.known.clone(),
            space_id: job.config.space_id,
            held: job.held.lease().clone(),
            seq,
            parent_snapshot: Some(job.confirmed).filter(is_stored),
            known_roots: None,
            reuses_parts: false,
            linked: self.linked_job(job, unrestored),
            host_endpoint: job.host_endpoint,
        };
        Ok(Some(Begun {
            start,
            capture,
            snapshot,
        }))
    }

    fn linked_job(&self, job: &FlushJob, unrestored: Option<Unrestored>) -> LinkedJob {
        let in_use = Arc::clone(&self.contributions.in_use);
        let until = Instant::now() + CONTRIBUTION_TOOL_TIMEOUT;
        let tools = |at| {
            RepoTools::new(at, CONTRIBUTION_TOOL_TIMEOUT, in_use)
                .with_jj_config(self.scratch_dir(JJ_CONFIG))
                .with_home(self.options.home_dir.clone())
                .until(until)
        };
        let place = ProgramPlace {
            home: self.options.home_dir.clone(),
            mountpoint: job.files_at.clone(),
        };
        LinkedJob {
            place,
            tools: job.files_at.clone().map(tools),
            reader: Arc::clone(&self.repo_reader),
            with_areas: job.carries_areas,
            carries: job.is_carried,
            source: match unrestored {
                Some(Unrestored::All | Unrestored::Areas) => LinkedSource::Previous,
                _ => LinkedSource::Host,
            },
            // The lease can name a snapshot whose confirmation was cut off, and the one before that
            // is deleted some time later.
            previous: Some(job.held.lease().root_snapshot).filter(is_stored),
        }
    }

    /// Have the lease name the stored snapshot, and record that once it is certain to last.
    async fn commit(
        &self,
        job: &FlushJob,
        mut commit: Commit,
        progress: &mut UploadProgress,
    ) -> Result<FlushAttempt> {
        let is_new = commit.digest != job.held.lease().root_snapshot || !job.records_mode();
        let lease = if is_new {
            let kept = job.carry.intersection(&commit.named).copied().collect();
            let kept: Arc<BTreeSet<Blake3Digest>> = Arc::new(kept);
            let keeper = self.lock_attached().await?.keeper(&job.workspace);
            let leaving = Some(Arc::clone(&kept));
            let leaving = job.vfs.stop_carrying(&job.workspace, &job.carry, leaving);
            keeper.keep(leaving).await?;
            crash_point();
            let updated = self.update_lease(job, &commit, kept).await;
            if matches!(updated, Err(SpaceError::FlushIncomplete { .. })) {
                // It took too long, so what was uploaded may be collected.
                progress.forget();
            }
            let lease = match updated? {
                Ok(lease) => lease,
                Err(reason) => return Ok(FlushAttempt::Repeat(reason)),
            };
            let (time, objects) = (lease.lease().updated_at, &commit.objects);
            let manager = job.lease_manager();
            let confirmed = manager.confirm(&commit.start, time, objects).await;
            if let Err(err) = confirmed {
                progress.forget();
                return Ok(FlushAttempt::Repeat(err.to_string()));
            }
            crash_point();
            lease
        } else {
            job.held.accepted().clone()
        };
        if let Some(reason) = self.record_commit(job, &commit, &lease).await? {
            return Ok(FlushAttempt::Repeat(reason));
        }
        progress.forget();
        let files = std::mem::take(&mut commit.files);
        self.after_flush(job, files, is_new.then_some(&lease)).await;
        Ok(FlushAttempt::Confirmed(Flushed {
            snapshot: commit.digest,
            is_behind: commit.contributed.is_err(),
        }))
    }

    /// Replace the lease by one that names the snapshot. The inner error says why the flush has to
    /// be repeated.
    async fn update_lease(
        &self,
        job: &FlushJob,
        commit: &Commit,
        kept: Arc<BTreeSet<Blake3Digest>>,
    ) -> Result<std::result::Result<AcceptedLease, String>> {
        let workspace = &job.workspace;
        let mut attached = self.lock_attached().await?;
        if !attached.goes_on(job) || self.check_same_access(&attached).is_err() {
            return Ok(Err("the lease, the grant or the keys have changed".into()));
        }
        // Whether or not the update takes effect, the snapshot that is then current holds these.
        let active = attached.active_lease_mut(workspace)?;
        active.carry = kept;
        let epoch = active.held.lease().epoch;
        active.held.note(epoch, self.member_signer.public_key());
        attached.save(|tx| put_carry(tx, workspace, &attached.active_lease(workspace)?.carry))?;
        crash_point();

        let limit = self.lease_update_limit(&attached);
        let manager = job.lease_manager().recording_mode(job.mode);
        let (signer, grant) = (&self.member_signer, Some(job.grant.clone()));
        let held = &attached.active_lease(workspace)?.held;
        let asked = self.options.clock.moment();
        let outcome = manager.flush(signer, grant, held, commit.digest, &commit.start);
        let outcome = within(limit, outcome).await?;
        crash_point();
        match outcome {
            FlushOutcome::Flushed { lease } => {
                let active = attached.active_lease_mut(workspace)?;
                active.held.go_on_from((*lease).clone());
                attached.note_checked(workspace, asked);
                Ok(Ok(*lease))
            }
            FlushOutcome::OwnUpdate { lease } | FlushOutcome::OwnRelease { lease } => {
                let limit = self.lease_update_limit(&attached);
                let updated = self.go_on_from_stored(&mut attached, workspace, *lease);
                within(limit, updated).await?;
                Ok(Err(
                    "an earlier update of the lease had taken effect".to_owned()
                ))
            }
            // The next attempt reads its lease, and gives way.
            FlushOutcome::Taken { .. } => {
                Ok(Err("another host has taken the workspace".to_owned()))
            }
        }
    }

    /// Record a confirmed commit: the lease, what it keeps, and which edits it contains. Returns
    /// why the flush has to be repeated, if it has.
    async fn record_commit(
        &self,
        job: &FlushJob,
        commit: &Commit,
        lease: &AcceptedLease,
    ) -> Result<Option<String>> {
        let (workspace, now) = (&job.workspace, self.options.clock.now_unix());
        let mut attached = self.lock_attached().await?;
        if let Err(err) = self.check_same_access(&attached) {
            return Ok(Some(err.to_string()));
        }
        let active = attached.active_lease_mut(workspace)?;
        if active.held.accepted() != lease {
            return Ok(Some("the lease has changed".into()));
        }
        job.lease_manager().save_mark(lease);
        active.carry = Arc::clone(&commit.named);
        active.confirmed = commit.digest;
        active.confirmed_roots = Some(commit.roots);
        active.note_contribution(workspace, commit.contributed.as_ref().err());
        if commit.contributed.is_ok() {
            active.last_contributed_at = Some(now);
        }
        active.last_flush_at = Some(now);
        attached.save(|tx| {
            put_carry(tx, workspace, &commit.named)?;
            if let Ok(contributed) = &commit.contributed {
                // What the next holder changes is told from this.
                let branches = encode_branches(&contributed.branches)?;
                tx.put_meta(&bases_name(workspace), branches.as_bytes())?;
                if job.is_carried && !contributed.carries {
                    tx.put_meta(&carried_name(workspace), b"")?;
                }
            }
            tx.update_edits(|edits| {
                edits.confirm(workspace, commit.until_ns);
                edits.set_behind(workspace, commit.contributed.is_err());
                match &commit.contributed {
                    Ok(contributed) if job.is_contributor => {
                        let left_out = contributed.left_out.clone();
                        edits.confirm_areas(workspace, commit.until_ns, left_out);
                    }
                    Ok(_) => {}
                    Err(_) => {
                        edits.give_areas_back(workspace);
                    }
                }
                true
            })
        })?;
        job.vfs.carry_chunks(workspace, Arc::clone(&commit.named));
        drop(attached);
        crash_point();
        Ok(None)
    }

    /// Everything that follows a confirmed flush, and that it does not depend on. `committed` is
    /// the new lease, or `None` if the tree was the one that was confirmed before.
    ///
    /// The turn of the workspace is held, and the state of the daemon is not locked. A failure
    /// here is not one of the flush.
    async fn after_flush(
        &self,
        job: &FlushJob,
        files: Vec<FlushedFile>,
        committed: Option<&AcceptedLease>,
    ) {
        let (vfs, guard) = (Arc::clone(&job.vfs), Arc::clone(&job.guard));
        let recorded = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            vfs.record_flushed(&files)
        });
        let recorded = recorded.await.map_err(|err| io::Error::other(err).into());
        if let Err(error) = recorded.and_then(|recorded| recorded) {
            let workspace = &job.workspace;
            warn!(%workspace, %error, "flushed files keep their extents until the next flush");
        }
        crash_point();
        let Some(lease) = committed.map(AcceptedLease::lease) else {
            return;
        };
        let seq = match self.lock_attached().await {
            Ok(attached) => attached
                .active_lease(&job.workspace)
                .map(|active| active.seq),
            Err(refused) => Err(refused),
        };
        let Ok(seq) = seq else { return };
        let announcement = ControlFrame::AnnounceSnapshot {
            slice: SliceKind::LeasedWorkspace,
            workspace: Some(lease.workspace.clone()),
            epoch: lease.epoch,
            seq,
            snapshot_b3: lease.root_snapshot,
            inline_small_tree: None,
        };
        self.mesh.announce_soon(announcement);
    }

    /// The attached Space, or why requests that need one are refused.
    pub(super) async fn lock_attached(&self) -> Result<MappedMutexGuard<'_, AttachedSpace>> {
        self.map_attached(self.state.lock().await)
    }

    /// The attached Space in a locked state.
    pub(super) fn map_attached<'a>(
        &self,
        state: MutexGuard<'a, DaemonState>,
    ) -> Result<MappedMutexGuard<'a, AttachedSpace>> {
        let (space, now) = (&self.options.space, self.options.clock.now_unix());
        let attached = MutexGuard::try_map(state, |state| state.attached_mut(space, now).ok());
        attached.map_err(|state| match state.attached(space, now) {
            Err(refused) => refused,
            Ok(_) => super::not_attached(space),
        })
    }

    /// How long the state may stay locked for requests to the store. The keys have to be gone
    /// when the grant ends.
    pub(super) fn lease_update_limit(&self, attached: &AttachedSpace) -> Duration {
        let now = self.options.clock.now_unix();
        let left = Duration::from_secs(attached.grant.expires_at.saturating_sub(now));
        left.min(LEASE_UPDATE_TIMEOUT)
    }
}

impl Commit {
    fn new(job: &FlushJob, start: FlushStart, until_ns: u64, stored: StoredTree) -> Self {
        let (roots, files, contributed) = (stored.roots, stored.files, stored.contributed);
        if let Some(snapshot) = stored.snapshot {
            return Self {
                start,
                until_ns,
                digest: snapshot.digest,
                roots,
                contributed,
                named: Arc::new(snapshot.chunks),
                objects: snapshot.objects,
                files,
            };
        }
        // The confirmed snapshot has the same trees, so it stays the current one.
        assert_eq!(Some(roots), job.confirmed_roots);
        Self {
            start,
            until_ns,
            digest: job.confirmed,
            roots,
            contributed,
            named: Arc::clone(&job.carry),
            objects: vec![s3_keys::snapshot(&job.confirmed)],
            files,
        }
    }
}

impl ActiveLease {
    /// Keep the reason why the last snapshot has an older contribution, if it has.
    fn note_contribution(&mut self, workspace: &WorkspaceName, failed: Option<&String>) {
        if failed.is_none() && self.contribution_error.is_some() {
            info!(%workspace, "the contribution of the workspace is stored again");
        }
        self.contribution_error = failed.cloned();
    }

    /// Keep the reason if the last flush has failed. A reason that is repeated is logged once.
    fn note_result(&mut self, workspace: &WorkspaceName, failed: Option<&SpaceError>) {
        let error = failed.map(error_text);
        if error != self.last_error {
            if let Some(error) = &error {
                warn!(%workspace, %error, "workspace not flushed; its edits are kept");
            } else {
                info!(%workspace, "the workspace is flushed again");
            }
        }
        self.last_error = error;
    }
}

/// Wait for requests to the store for at most `limit`. Ending them early is like a crash: what
/// has become of them is found out by the next flush.
pub(super) async fn within<T>(
    limit: Duration,
    requests: impl Future<Output = Result<T>>,
) -> Result<T> {
    let answered = tokio::time::timeout(limit, requests).await;
    answered.unwrap_or_else(|_| {
        Err(SpaceError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "the object store has not answered in time",
        )))
    })
}

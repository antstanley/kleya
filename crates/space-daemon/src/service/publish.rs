//! Publishes what hosts with an unlimited grant share, and applies it on every host.
//!
//! One pass runs at a time. Like the one over contributions, it locks the state of the daemon only
//! to copy what it needs.

use super::{
    contribute::{ApplyReport, Contributions},
    state::AttachedSpace,
    turns::HasKeys,
    SpaceDaemon,
};
use crate::{
    access::AccessSource,
    contributions::{apply::Applier, carried::is_carried, Unrestored},
    flush_pace::FlushPace,
    lease_marks::LeaseMarksFile,
    limits::{SHARED_FIRST_TIMEOUT, SHARED_PASS_GAP},
    publication::{forget_adopted, put_scope, scope, CoordTurn, Memory, PassReport, SliceJob},
};
use space_core::{
    access::KnownAccess,
    crypto::AttachSubkeys,
    format::Outdated,
    limits::{FLUSH_COMMIT_ATTEMPTS_MAX, SHARED_POLL_SECONDS},
    model::{
        IrohEndpointId, SharedPublicationState, SharedSlice, SpaceConfig, SpaceGrant,
        StoreCopyWindow,
    },
    shared::{RefName, SHOWN_REMOTE},
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{beside_tasks, SpaceVfs};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    time::{sleep_until, timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const POLL: Duration = Duration::from_secs(SHARED_POLL_SECONDS);
/// Directory beside the local store for copies that Git and `jj` work on.
const SCRATCH: &str = "scratch";

/// What this daemon knows about the shared slices.
#[derive(Default)]
pub(super) struct Publications {
    /// Notified when a pass may have to begin earlier than was known.
    wanted: Arc<Notify>,
    /// Whether there may be something new in the bucket.
    is_asked: AtomicBool,
    /// Held for a whole pass.
    memory: AsyncMutex<Memory>,
    /// Held while the root of `coord` is replaced.
    coord: Arc<AsyncMutex<CoordTurn>>,
    /// Whether the next pass gives the slices roots even if this host has nothing to publish.
    creates_roots: AtomicBool,
    state: Mutex<PublicationState>,
}

#[derive(Default)]
struct PublicationState {
    report: PublicationReport,
    pace: FlushPace,
}

/// How the last passes ended.
#[derive(Debug, Clone, Default)]
pub(super) struct PublicationReport {
    /// Whether a pass is under way.
    pub(super) is_running: bool,
    pub(super) last_published_at: Option<u64>,
    pub(super) last_applied_at: Option<u64>,
    /// Why the last pass failed, if it did.
    pub(super) last_error: Option<String>,
    /// Why something is not applied.
    pub(super) problem: Option<String>,
    /// Whether refs are not applied because their commits are missing.
    pub(super) lacks_commits: bool,
    /// `ETag` of the root of `union-cas` whose files are here.
    objects: Option<String>,
    /// What the last pass has left on this host.
    pub(super) left_out: BTreeSet<String>,
}

impl PublicationReport {
    /// Why something is not stored or not applied.
    pub(super) fn reason(&self) -> Option<&str> {
        let reason = self.last_error.as_ref().or(self.problem.as_ref());
        reason.map(String::as_str)
    }
}

/// What a job uses of the attached Space.
#[derive(Clone)]
pub(super) struct JobSource {
    pub(super) access: Arc<AccessSource>,
    pub(super) config: SpaceConfig,
    pub(super) subkeys: AttachSubkeys,
    pub(super) store_copies: Vec<StoreCopyWindow>,
    pub(super) marks: Arc<LeaseMarksFile>,
    pub(super) grant: SpaceGrant,
    pub(super) endpoint: IrohEndpointId,
    pub(super) ignore: SpaceIgnore,
    pub(super) vfs: Arc<SpaceVfs>,
}

/// Says that a pass is under way, for as long as it exists.
struct Running<'a>(&'a Publications);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.state().report.is_running = false;
    }
}

impl Publications {
    fn state(&self) -> MutexGuard<'_, PublicationState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn report(&self) -> PublicationReport {
        self.state().report.clone()
    }

    /// Notified by the first change of a shared area after each capture.
    pub(super) const fn wanted(&self) -> &Arc<Notify> {
        &self.wanted
    }

    /// Look at the bucket now instead of at the next poll.
    pub(super) fn ask(&self) {
        self.is_asked.store(true, Ordering::Release);
        self.wanted.notify_one();
    }

    /// Repeat what has failed without waiting for longer.
    pub(super) fn try_again(&self) {
        self.state().pace.try_again();
        self.ask();
    }

    fn begin(&self) -> Running<'_> {
        self.state().report.is_running = true;
        Running(self)
    }

    /// Keep how a pass ended that began at `began`. A failure that is repeated is logged once.
    /// Returns whether `union-cas` has another root than after the last pass.
    fn note(&self, began: Instant, now: u64, passed: &Result<PassReport>) -> bool {
        let mut state = self.state();
        if let Ok(PassReport { listing_upload, .. }) = passed {
            state.pace.note_listing(*listing_upload);
        }
        state.pace.note(began, passed.is_err());
        let report = &mut state.report;
        let mut has_new_objects = false;
        let (error, problem) = match passed {
            Ok(passed) => {
                if passed.is_published {
                    report.last_published_at = Some(now);
                }
                report.left_out.clone_from(&passed.left_out);
                report.lacks_commits = passed.coord.lacks_commits;
                has_new_objects = passed.objects != report.objects;
                report.objects.clone_from(&passed.objects);
                if passed.is_applied {
                    report.last_applied_at = Some(now);
                }
                (None, passed.problem.clone())
            }
            Err(error) => (Some(error.to_string()), report.problem.clone()),
        };
        for (before, after) in [(&report.last_error, &error), (&report.problem, &problem)] {
            match (before, after) {
                (Some(_), None) => info!("the shared data is complete here again"),
                (before, Some(reason)) if before.as_ref() != Some(reason) => {
                    warn!(%reason, "the shared data is not complete");
                }
                _ => {}
            }
        }
        (report.last_error, report.problem) = (error, problem);
        has_new_objects
    }
}

/// How the last passes over the data of other hosts ended.
#[derive(Debug, Clone, Default)]
pub(super) struct SharedReports {
    pub(super) applied: ApplyReport,
    pub(super) published: PublicationReport,
    /// Why this host does neither, if it is outdated.
    pub(super) outdated: Option<Outdated>,
}

impl SharedReports {
    /// The state of a host that has nothing to store. After a pass that failed, what is missing
    /// may be there by now.
    pub(super) fn stored_state(&self) -> SharedPublicationState {
        let Self {
            applied, published, ..
        } = self;
        // Contributions rely on shared commits, which come only with the first pass.
        let has_shared = published.last_applied_at.is_some() || published.lacks_commits;
        let lacks_commits = published.lacks_commits || has_shared && applied.lacks_commits();
        if lacks_commits && self.published.last_error.is_none() {
            SharedPublicationState::Incomplete
        } else {
            SharedPublicationState::Clean
        }
    }
}

impl AttachedSpace {
    /// Whether this host publishes what all hosts share.
    pub(super) fn writes_shared(&self) -> bool {
        self.grant.allows_shared_write()
    }

    /// Whether what the shared slices are to get waits until Kleya is updated here. If that cannot
    /// be read, nothing else can be stored either.
    pub(super) fn holds_back(&self) -> bool {
        let edits = self.local.store().edits();
        edits.is_ok_and(|edits| edits.holds_back())
    }

    /// Have edits marked and refused as the grant and the format of the Space say.
    pub(super) fn use_scope(&self) -> Result<()> {
        let writes_shared = self.writes_shared();
        let holds_back = writes_shared && self.source.format.outdated().is_some();
        let before = scope(self.local.store())?;
        let held_back = self.local.store().edits()?.holds_back();
        if before != Some(writes_shared) || held_back != holds_back {
            let is_other_keeper = before.is_some_and(|before| before != writes_shared);
            self.save(|tx| {
                tx.update_edits(|edits| {
                    if is_other_keeper || held_back && !holds_back {
                        edits.change_keeper(writes_shared);
                    }
                    if holds_back {
                        edits.hold_back();
                    }
                    true
                })?;
                for workspace in self.leases.keys() {
                    // Whoever may only contribute goes on with it as its own.
                    if !writes_shared && is_carried(self.local.store(), workspace)? {
                        let left = Unrestored::Areas;
                        tx.put_meta(&Unrestored::name(workspace), left.mark())?;
                    }
                }
                put_scope(tx, writes_shared)
            })?;
        }
        self.vfs.set_writes_shared(writes_shared);
        Ok(())
    }

    /// When the shared slices are to be published. `None` if there is nothing to publish.
    fn publication_due(&self, pace: &FlushPace) -> Result<Option<Instant>> {
        let edits = self.local.store().edits()?;
        if !self.writes_shared() || edits.holds_back() || !edits.has_unpublished_changes() {
            return Ok(None);
        }
        let times = self.vfs.area_edit_times();
        Ok(Some(pace.due(times, Instant::now())))
    }
}

impl SpaceDaemon {
    /// Publish shared data when it is due, and look for that of others when there may be some and
    /// every `SHARED_POLL_SECONDS`, until `shutdown`.
    pub async fn follow_shared(self: Arc<Self>, shutdown: CancellationToken) {
        let mut poll = Instant::now();
        loop {
            let due = self.next_publication().await;
            let is_asked = self.publications.is_asked.load(Ordering::Acquire);
            let next = due.map_or(poll, |due| due.min(poll));
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.publications.wanted.notified(), if !is_asked => continue,
                () = sleep_until(next), if !is_asked => {}
                () = std::future::ready(()), if is_asked => {}
            }
            let gap = Instant::now() + SHARED_PASS_GAP;
            tokio::select! {
                () = shutdown.cancelled() => return,
                passed = self.publish_shared() => {
                    if let Err(error) = passed {
                        // It is in the status, and was logged there.
                        debug!(%error, "a pass over the shared data has failed");
                    }
                }
            }
            poll = Instant::now() + POLL;
            // Many hosts can announce something at the same time.
            sleep_until(gap).await;
        }
    }

    async fn next_publication(&self) -> Option<Instant> {
        let state = self.state.lock().await;
        let now = self.options.clock.now_unix();
        let attached = state.attached(&self.options.space, now).ok()?;
        if state.closing || attached.repository_at().is_none() {
            return None;
        }
        let pace = self.publications.state().pace;
        attached.publication_due(&pace).unwrap_or_else(|error| {
            warn!(%error, "whether shared changes wait is not known");
            None
        })
    }

    /// Publish what this host may publish of the shared data, and apply what others have. A pass
    /// that is under way is waited for first.
    pub async fn publish_shared(&self) -> Result<()> {
        let mut memory = self.publications.memory.lock().await;
        self.publications.is_asked.store(false, Ordering::Release);
        drop(self.lock_attached().await?);
        self.keep_unreachable_commits(false).await;
        let _running = self.publications.begin();
        let (keys, stop) = self.flushes.keys().await;
        let began = Instant::now();
        let passed = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(super::stopped("the publication")),
            passed = self.publish_steps(&mut memory, &keys) => passed,
        };
        if matches!(passed, Err(SpaceError::Outdated(_))) {
            // From now on the workspaces take the changes of this host with them.
            self.lock_attached().await?.use_scope()?;
            self.flushes.wanted.notify_one();
        }
        let shown = match &passed {
            Ok(_) => self.show_in_copy(&keys, &stop).await,
            Err(_) => Ok(BTreeSet::new()),
        };
        let passed = match shown {
            Ok(lost) => {
                let is_shared = |name: &RefName| name.as_str().starts_with(SHOWN_REMOTE);
                if lost.iter().any(is_shared) && memory.look_again() {
                    let source = self.lock_attached().await?.job_source();
                    beside_tasks(|| forget_adopted(&source.vfs))?;
                }
                passed
            }
            Err(error) => Err(error),
        };
        drop(keys);
        let now = self.options.clock.now_unix();
        if self.publications.note(began, now, &passed) {
            self.contributions.note_root();
        }
        if passed.is_ok() {
            // Workspaces wait for it, and so may the heads of their operations.
            self.flushes.wanted.notify_one();
        }
        passed.map(drop)
    }

    async fn publish_steps(&self, memory: &mut Memory, keys: &HasKeys) -> Result<PassReport> {
        let mut attempt = 1;
        loop {
            let passed = async {
                let job = self.slice_job(keys).await?;
                if job.format.outdated().is_some() {
                    // The store must not lose the record, and nothing else is to be done.
                    job.check_format().await?;
                }
                let now = self.options.clock.now_unix();
                Box::pin(job.run(memory, now)).await
            };
            match passed.await {
                // The keys of an object may have come with a record that is not read yet.
                Err(error @ (SpaceError::AccessChanged | SpaceError::UnknownKeyId { .. }))
                    if attempt < FLUSH_COMMIT_ATTEMPTS_MAX =>
                {
                    debug!(attempt, %error, "a pass over the shared data is repeated");
                    memory.change_grant();
                    attempt += 1;
                }
                passed => return passed,
            }
        }
    }

    /// Read the access record, and copy what a pass needs of the attachment.
    async fn slice_job(&self, keys: &HasKeys) -> Result<SliceJob> {
        let source = Arc::clone(&self.lock_attached().await?.source);
        let followed = self.access.refresh(&source).await?;
        let mut attached = self.lock_attached().await?;
        self.adopt(&mut attached, followed).await?;
        attached.verify_grant(self.options.clock.now_unix())?;
        if attached.writes_shared() {
            attached.check_writable()?;
        }
        let source = attached.job_source();
        let mut job = self.job(&source, attached.known.clone(), keys);
        job.held = attached.leases.keys().cloned().collect();
        job.is_mounted = attached.mounted_at().is_some();
        job.is_copied = !job.is_mounted && attached.repository_at().is_some();
        job.applier = attached.applier(&self.contributions, keys, self.scratch_dir("publication"));
        job.creates_roots = self.publications.creates_roots.load(Ordering::Acquire);
        Ok(job)
    }

    /// A job that has nothing to do with workspaces or with the repository.
    fn job(&self, source: &JobSource, known: KnownAccess, keys: &HasKeys) -> SliceJob {
        let guard = Arc::clone(keys) as Arc<_>;
        let vfs = Arc::clone(&source.vfs);
        let scratch = self.scratch_dir("names");
        SliceJob {
            config: source.config.clone(),
            subkeys: source.subkeys.clone(),
            domain_keys: Arc::new(source.subkeys.domain_keys.clone()),
            known,
            store_copies: source.store_copies.clone(),
            marks: Arc::clone(&source.marks),
            store: Arc::clone(&source.access.store),
            format: Arc::clone(&source.access.format),
            mesh: Arc::clone(&self.mesh),
            content: Arc::clone(&self.content),
            grant: source.grant.clone(),
            signer: Arc::clone(&self.member_signer),
            endpoint: source.endpoint,
            ignore: source.ignore.clone(),
            packlet_index: Arc::clone(&self.packlet_index),
            is_mounted: false,
            is_copied: false,
            applier: self
                .contributions
                .applier(PathBuf::new(), vfs, guard, scratch),
            coord: Arc::clone(&self.publications.coord),
            creates_roots: false,
            held: BTreeSet::new(),
            reader: Arc::clone(&self.repo_reader),
            guard: Arc::clone(keys) as Arc<_>,
            listing_upload: Arc::default(),
        }
    }

    /// The job of a request of a program. Fails unless this host may publish what all hosts share
    /// now, and has the keys for it.
    pub(super) fn name_job(&self, source: &JobSource, keys: &HasKeys) -> Result<SliceJob> {
        let followed = self.access.followed().ok_or(SpaceError::AccessChanged)?;
        let known = followed.known();
        known.revocations().check_grant(&source.grant)?;
        followed.check_no_conflict()?;
        let key_id = followed.state().key_id();
        if source.subkeys.domain_keys.key_id != key_id {
            return Err(SpaceError::KeysNotDelivered { key_id });
        }
        if !source.grant.allows_shared_write() {
            return Err(SpaceError::Unauthorized {
                reason: "the grant of this host is limited to workspaces".into(),
            });
        }
        Ok(self.job(source, known, keys))
    }

    /// Have a pass write the roots of the slices, or repair them.
    pub(super) async fn create_roots(&self) -> Result<()> {
        self.publications
            .creates_roots
            .store(true, Ordering::Release);
        let published = Box::pin(self.publish_shared()).await;
        self.publications
            .creates_roots
            .store(false, Ordering::Release);
        published
    }

    pub(super) fn shared_reports(&self) -> SharedReports {
        SharedReports {
            applied: self.contributions.report().clone(),
            published: self.publications.report(),
            outdated: self.format.outdated(),
        }
    }

    /// Where copies are that Git and `jj` work on, one directory for each `user` that does not
    /// run twice.
    pub(super) fn scratch_dir(&self, user: &str) -> PathBuf {
        let options = &self.options;
        let state = options.state_dir.join(options.space.as_str());
        state.join(SCRATCH).join(user)
    }

    /// Delete the copies that a daemon left when it was killed.
    pub(crate) fn remove_scratch(&self) {
        let options = &self.options;
        let scratch = options.state_dir.join(options.space.as_str()).join(SCRATCH);
        match std::fs::remove_dir_all(&scratch) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                warn!(%error, dir = %scratch.display(), "cannot delete old copies");
            }
            _ => {}
        }
    }

    /// Publish shared data that waits, before a flush of a workspace that may refer to it. The
    /// flush does not depend on it: whatever the shared slices lack, the snapshot has.
    pub(super) async fn publish_before_flush(&self) {
        let is_wanted = {
            let Ok(attached) = self.lock_attached().await else {
                return;
            };
            let pace = self.publications.state().pace;
            let due = attached.publication_due(&pace).ok().flatten();
            // One that has just failed is not repeated by each flush.
            due.is_some_and(|due| !pace.is_failing() || due <= Instant::now())
        };
        if !is_wanted {
            return;
        }
        match timeout(SHARED_FIRST_TIMEOUT, self.publish_shared()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => debug!(%error, "a workspace is flushed before the shared data"),
            Err(_) => {
                info!("a workspace is flushed before the shared data, which takes longer");
                self.publications.wanted.notify_one();
            }
        }
    }

    /// Publish what waits before the Space is given up. Fails if something is left that no other
    /// host has.
    pub(super) async fn publish_all_shared(&self) -> Result<()> {
        if !self.wants_to_publish().await? {
            return Ok(());
        }
        let mut outdated = match self.publish_shared().await {
            Err(SpaceError::Outdated(outdated)) => outdated,
            published => return published,
        };
        if !self.wants_to_publish().await? {
            return Ok(());
        }
        outdated.changes_wait = true;
        Err(SpaceError::PublicationIncomplete {
            slice: SharedSlice::Coord,
            reason: outdated.to_string(),
        })
    }

    /// Whether this host has shared data that the bucket lacks.
    pub(super) async fn wants_to_publish(&self) -> Result<bool> {
        let attached = self.lock_attached().await?;
        let edits = attached.local.store().edits()?;
        let is_waiting = edits.has_unpublished_changes() || edits.operations_wait();
        Ok(attached.writes_shared() && (is_waiting || edits.has_held_back()))
    }
}

impl AttachedSpace {
    /// What jobs that do not lock the state of the daemon use of this attachment.
    pub(super) fn job_source(&self) -> JobSource {
        JobSource {
            access: Arc::clone(&self.source),
            config: self.config.clone(),
            subkeys: self.subkeys.clone(),
            store_copies: self.store_copies.clone(),
            marks: Arc::clone(&self.marks),
            grant: self.grant.clone(),
            endpoint: self.host_endpoint,
            ignore: self.ignore.clone(),
            vfs: Arc::clone(&self.vfs),
        }
    }

    /// Where Git can read the repository: in the mount, or in a local copy that has it.
    pub(super) fn repository_at(&self) -> Option<PathBuf> {
        let copy = self.live_copy().filter(|copy| copy.has_repository());
        let copied_to = copy.map(|copy| copy.path().to_path_buf());
        self.mounted_at().or(copied_to)
    }

    /// What changes the shared areas, and asks Git and `jj` while they can read the repository.
    pub(super) fn applier(
        &self,
        shared: &Contributions,
        keys: &HasKeys,
        scratch: PathBuf,
    ) -> Applier {
        let at = self.repository_at().unwrap_or_default();
        let guard = Arc::clone(keys) as Arc<_>;
        let applier = shared.applier(at, Arc::clone(&self.vfs), guard, scratch);
        applier.in_copy(self.live_copy().cloned())
    }
}

//! Shows what other hosts contribute, and takes contributions over with their workspaces.
//!
//! One pass runs at a time. It locks the state of the daemon only to copy what it needs, because
//! Git and `jj` read through the mount, and what they need may have to be fetched first.

use super::{jj_setting::JJ_CONFIG, state::AttachedSpace, turns::HasKeys, SpaceDaemon};
use crate::{
    contributions::{
        applied_name,
        apply::{needs_tools, Applier, HeldPacks, Large, Shown},
        jj_setting::JjSettings,
        restore::Takeover,
        tools::{MountUse, RepoTools},
        Unrestored,
    },
    format::FormatFollower,
    lease_marks::LeaseMarksFile,
    limits::{
        ATTACH_RESTORE_WAIT, CONTRIBUTION_PASS_GAP, CONTRIBUTION_RETRY_MAX, REPO_TOOL_TIMEOUT,
        TEARDOWN_PUBLISH_TIMEOUT,
    },
    snapshot_sync::{empty_workspace_digest, SnapshotSource, Trust, Wanted},
};
use space_core::{
    access::KnownAccess,
    authority::{AcceptedLease, RecordAuthority},
    crypto::{s3_keys, AttachSubkeys, SpaceDomainKeys},
    leases::WorkspaceLeaseManager,
    limits::SHARED_POLL_SECONDS,
    model::{Blake3Digest, SpaceConfig, SpaceGrant, StoreCopyWindow, WorkspaceName},
    ports::ObjectStore,
    shared::{LinkedFiles, RefName, CONTRIBUTED_REFS},
    Result, SpaceError,
};
use space_nfs::{beside_tasks, crash_point, SpaceVfs};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    time::{sleep_until, timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const DIGEST_BYTES: usize = 32;
const POLL: Duration = Duration::from_secs(SHARED_POLL_SECONDS);

/// What this daemon knows about the contributions of other hosts.
#[derive(Default)]
pub(super) struct Contributions {
    /// Notified when there may be something new.
    pub(super) wanted: Arc<Notify>,
    /// Home directory of the user, below which `jj` may be.
    pub(super) home: Option<PathBuf>,
    /// Commands that run in the mount.
    pub(super) in_use: Arc<MountUse>,
    /// Held for a whole pass.
    seen: AsyncMutex<BTreeMap<String, Seen>>,
    pub(super) held_packs: Arc<HeldPacks>,
    /// Held while the managed setting of `jj` is made.
    pub(super) settings: AsyncMutex<JjSettings>,
    large: Mutex<LargeQueue>,
    /// Notified when there are large objects to fetch.
    large_wanted: Notify,
    report: Mutex<ApplyReport>,
}

/// Contributions with large objects, by the keys of their leases.
#[derive(Default)]
struct LargeQueue {
    wanted: BTreeSet<String>,
    /// Those whose large objects are here since the last pass.
    fetched: BTreeSet<String>,
}

/// What has become of the lease that was found at a key.
struct Seen {
    etag: String,
    /// Set if it has to be tried again.
    failed: Option<Failed>,
}

#[derive(Clone, Copy)]
struct Failed {
    wait: Duration,
    again_at: Instant,
}

impl Failed {
    /// Wait for twice as long after each failure.
    fn after(before: Option<Self>, now: Instant) -> Self {
        let wait = before.map_or(POLL, |before| (2 * before.wait).min(CONTRIBUTION_RETRY_MAX));
        Self {
            wait,
            again_at: now + wait,
        }
    }
}

/// How the last passes ended.
#[derive(Debug, Clone, Default)]
pub(super) struct ApplyReport {
    pub(super) last_applied_at: Option<u64>,
    /// What was not applied, by the key of its lease or the name of its workspace.
    errors: BTreeMap<String, Unapplied>,
    /// Keys of leases to try again without a wait, because their commits may be here by now.
    again: BTreeSet<String>,
    /// Roots of `union-cas` whose files have come here since the daemon began.
    roots: u64,
    /// Why `jj` may hide commits here.
    pub(super) jj_problem: Option<String>,
}

/// Why something was not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unapplied {
    reason: String,
    lacks_commits: bool,
}

impl ApplyReport {
    /// One of the reasons why something is not applied.
    pub(super) fn error(&self) -> Option<&str> {
        self.errors.values().next().map(|it| it.reason.as_str())
    }

    /// Whether something is not applied because commits are missing.
    pub(super) fn lacks_commits(&self) -> bool {
        self.errors.values().any(|it| it.lacks_commits)
    }

    /// Have the leases that lack commits tried again, because the shared slices have other files
    /// than when they were looked at. Returns whether there are any. A workspace that this host has
    /// taken over is not taken over again, so that stays as it is.
    fn try_incomplete_again(&mut self) -> bool {
        // Before the first root came, there were no shared commits to find.
        let is_known = self.roots > 1;
        let Self { errors, again, .. } = self;
        let is_lease = |what: &str| WorkspaceName::new(what).is_err();
        let leases = errors.iter_mut().filter(|(what, _)| is_lease(what));
        for (what, unapplied) in leases.filter(|(_, it)| it.lacks_commits) {
            unapplied.lacks_commits = is_known;
            again.insert(what.clone());
        }
        !again.is_empty()
    }
}

impl Contributions {
    /// Without any contribution yet. The user has the home directory `home`.
    pub(super) fn new(home: Option<PathBuf>) -> Self {
        Self {
            home,
            ..Self::default()
        }
    }

    /// What changes the shared areas. Its commands work on `mountpoint`.
    pub(super) fn applier(
        &self,
        mountpoint: PathBuf,
        vfs: Arc<SpaceVfs>,
        guard: Arc<dyn Any + Send + Sync>,
        scratch: PathBuf,
    ) -> Applier {
        let tools = RepoTools::new(mountpoint, REPO_TOOL_TIMEOUT, Arc::clone(&self.in_use))
            .with_jj_config(scratch.with_file_name(JJ_CONFIG))
            .with_home(self.home.clone());
        Applier::new(tools, Arc::clone(&self.held_packs), vfs, guard, scratch)
    }

    pub(super) fn report(&self) -> MutexGuard<'_, ApplyReport> {
        self.report.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn large(&self) -> MutexGuard<'_, LargeQueue> {
        self.large.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep or drop the reason of a failure. One that is repeated is logged once.
    fn note(&self, what: &str, failed: Option<String>) {
        self.note_shown(
            what,
            Shown {
                problem: failed,
                ..Shown::default()
            },
        );
    }

    /// Keep or drop the reason why something is not `shown`.
    fn note_shown(&self, what: &str, shown: Shown) {
        let mut report = self.report();
        let before = report.errors.remove(what);
        let Shown {
            problem,
            lacks_commits,
            ..
        } = shown;
        if let Some(reason) = problem {
            if before.is_none_or(|before| before.reason != reason) {
                warn!(what, %reason, "a contribution is not complete here");
            }
            let unapplied = Unapplied {
                reason,
                lacks_commits,
            };
            report.errors.insert(what.to_owned(), unapplied);
        }
    }

    /// The files of another root of `union-cas` are here.
    pub(super) fn note_root(&self) {
        let mut report = self.report();
        report.roots += 1;
        if report.try_incomplete_again() {
            self.wanted.notify_one();
        }
    }

    /// A root that came while a lease was looked at did not have it tried again.
    fn note_roots_since(&self, before: u64) {
        let mut report = self.report();
        if report.roots != before && report.try_incomplete_again() {
            self.wanted.notify_one();
        }
    }

    /// Let commands use the new mount, and look for contributions.
    pub(super) fn begin_mount(&self) {
        self.in_use.open();
        self.wanted.notify_one();
    }
}

/// What a pass uses of an attachment while the state of the daemon is not locked.
struct ApplyJob {
    config: SpaceConfig,
    grant: SpaceGrant,
    subkeys: AttachSubkeys,
    domain_keys: Arc<SpaceDomainKeys>,
    known: KnownAccess,
    store_copies: Vec<StoreCopyWindow>,
    marks: Arc<LeaseMarksFile>,
    store: Arc<dyn ObjectStore>,
    format: Arc<FormatFollower>,
    applier: Applier,
    /// Whether contributions become those of this host.
    takes_over: bool,
    /// Workspaces of this host, with the snapshot that was confirmed last.
    held: BTreeMap<WorkspaceName, Blake3Digest>,
}

impl ApplyJob {
    fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.domain_keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    /// Fail if other hosts store newer data than this one knows.
    async fn check_format(&self) -> Result<()> {
        let (store, root) = (self.store.as_ref(), &self.subkeys.root_public_key);
        self.format.check(store, root).await
    }

    async fn lease_at(&self, key: &str) -> Result<Option<AcceptedLease>> {
        let marks = self.marks.as_ref();
        let manager = WorkspaceLeaseManager::new(self.authority(), self.store.as_ref(), marks);
        manager.fetch_at(key).await
    }

    /// Held workspaces whose contribution is still that of the last holder, and that the grant
    /// permits. This host could not store again what it takes over of another one.
    fn unrestored(&self) -> Result<Vec<(WorkspaceName, Blake3Digest, Unrestored)>> {
        let store = self.applier.vfs().store();
        let mut found = Vec::new();
        for (workspace, confirmed) in &self.held {
            if !self.grant.allows_workspace_write(workspace) {
                continue;
            }
            if let Some(left) = Unrestored::read(store, workspace)? {
                found.push((workspace.clone(), *confirmed, left));
            }
        }
        Ok(found)
    }
}

/// Whether the bucket has a snapshot with this digest.
fn is_stored(snapshot: &Blake3Digest) -> bool {
    *snapshot != empty_workspace_digest()
}

/// What is shown of a workspace: its snapshot, and the linked tree of that.
fn applied_record(snapshot: &Blake3Digest, linked: Option<&Blake3Digest>) -> Vec<u8> {
    let mut record = snapshot.as_bytes().to_vec();
    record.extend(linked.into_iter().flat_map(Blake3Digest::as_bytes));
    record
}

impl AttachedSpace {
    fn apply_job(
        &self,
        shared: &Contributions,
        keys: &HasKeys,
        scratch: PathBuf,
    ) -> Option<ApplyJob> {
        self.repository_at()?;
        let held = self.leases.iter();
        let held = held.map(|(workspace, active)| (workspace.clone(), active.confirmed));
        Some(ApplyJob {
            config: self.config.clone(),
            grant: self.grant.clone(),
            subkeys: self.subkeys.clone(),
            domain_keys: Arc::new(self.subkeys.domain_keys.clone()),
            known: self.known.clone(),
            store_copies: self.store_copies.clone(),
            marks: Arc::clone(&self.marks),
            store: Arc::clone(&self.store),
            format: Arc::clone(&self.source.format),
            applier: self.applier(shared, keys, scratch),
            takes_over: !self.writes_shared(),
            held: held.collect(),
        })
    }
}

impl SpaceDaemon {
    /// Apply contributions when a peer has announced something, after a mount or an attach, and
    /// every `SHARED_POLL_SECONDS`, until `shutdown`.
    ///
    /// Large objects are fetched beside that, so that the commits of others do not wait for them.
    pub async fn follow_contributions(self: Arc<Self>, shutdown: CancellationToken) {
        let passes = Box::pin(self.run_passes(&shutdown));
        let fetches = async {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = self.contributions.large_wanted.notified() => {}
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = self.fetch_large_objects() => {}
                }
            }
        };
        tokio::join!(passes, fetches);
    }

    async fn run_passes(&self, shutdown: &CancellationToken) {
        loop {
            let next = tokio::select! {
                () = shutdown.cancelled() => return,
                next = self.apply_contributions() => next,
            };
            let gap = Instant::now() + CONTRIBUTION_PASS_GAP;
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.contributions.wanted.notified() => {}
                () = sleep_until(next) => {}
            }
            // Several things can call for a pass at the same time.
            sleep_until(gap).await;
        }
    }

    /// Take over what has to be, and apply what other hosts have contributed since the last time.
    /// Returns when the next pass is due.
    pub async fn apply_contributions(&self) -> Instant {
        let mut seen = self.contributions.seen.lock().await;
        self.keep_unreachable_commits(false).await;
        let (keys, stop) = self.flushes.keys().await;
        let applied = async {
            let Some(job) = self.apply_job(&keys).await else {
                return Ok(());
            };
            job.applier.correct_config().await;
            let keeps_commits = self.contributions.settings.lock().await.keeps_commits();
            if keeps_commits && job.applier.drop_earlier_refs().await {
                seen.clear();
            }
            self.restore_all(&job).await?;
            self.apply_all(&job, &mut seen).await
        };
        let mut applied = tokio::select! {
            biased;
            () = stop.cancelled() => Ok(()),
            applied = applied => applied,
        };
        let shown = self.show_in_copy(&keys, &stop).await;
        let again = match shown {
            Ok(lost) => self.look_again(&lost).await,
            Err(error) => Err(error),
        };
        match again {
            Ok(false) => {}
            Ok(true) => seen.clear(),
            Err(error) => applied = applied.and(Err(error)),
        }
        drop(keys);
        let failed = applied.err().map(|err| err.to_string());
        self.contributions.note("leases/", failed);
        let retries = seen.values().filter_map(|seen| seen.failed);
        let retry = retries.map(|failed| failed.again_at).min();
        let poll = Instant::now() + POLL;
        retry.map_or(poll, |retry| retry.min(poll))
    }

    /// Bring to the disk of a local copy what the store shows of other hosts now. Returns the refs
    /// whose commits were deleted here.
    pub(super) async fn show_in_copy(
        &self,
        keys: &HasKeys,
        stop: &CancellationToken,
    ) -> Result<BTreeSet<RefName>> {
        let (copy, applier) = {
            let Ok(attached) = self.lock_attached().await else {
                return Ok(BTreeSet::new());
            };
            let Some(copy) = attached.live_copy().filter(|copy| copy.has_repository()) else {
                return Ok(BTreeSet::new());
            };
            let scratch = self.scratch_dir("contributions");
            let applier = attached.applier(&self.contributions, keys, scratch);
            (Arc::clone(copy), applier)
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Ok(BTreeSet::new()),
            shown = copy.bring_refs(&applier.tools) => shown,
        }
    }

    /// Have the contributions of the `lost` refs applied anew. Returns whether there are any: one
    /// that is not complete is tried again anyway.
    async fn look_again(&self, lost: &BTreeSet<RefName>) -> Result<bool> {
        if lost.is_empty() {
            return Ok(false);
        }
        let vfs = Arc::clone(&self.lock_attached().await?.vfs);
        let below = format!("{CONTRIBUTED_REFS}/");
        let places = lost.iter().filter_map(|name| {
            let place = name.as_str().strip_prefix(&below)?;
            WorkspaceName::new(place.split('/').next()?).ok()
        });
        let mut is_any = false;
        for workspace in places.collect::<BTreeSet<_>>() {
            let name = applied_name(&workspace);
            let is_applied = vfs.store().get_meta(&name)?;
            if is_applied.is_some_and(|applied| !applied.is_empty()) {
                vfs.change_shared(|change| change.put_meta(&name, b"").map(Some))?;
                is_any = true;
            }
        }
        if is_any {
            self.contributions.held_packs.forget_all();
        }
        Ok(is_any)
    }

    /// Fetch the large objects that the last passes have left, and ask for another pass.
    pub async fn fetch_large_objects(&self) {
        loop {
            let next = self.contributions.large().wanted.pop_first();
            let Some(key) = next else {
                return;
            };
            let (keys, stop) = self.flushes.keys().await;
            let fetched = async {
                let Some(job) = self.apply_job(&keys).await else {
                    return Ok(None);
                };
                Box::pin(self.fetch_large_of(&job, &key)).await
            };
            let fetched = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                fetched = fetched => fetched,
            };
            drop(keys);
            let failed = fetched.unwrap_or_else(|err| Some(err.to_string()));
            if failed.is_none() {
                self.contributions.large().fetched.insert(key);
                self.contributions.wanted.notify_one();
            } else {
                // The next pass that tries it again asks for them again.
                self.contributions.note(&key, failed);
            }
        }
    }

    /// Install every object of the contribution whose lease is at `key`. Returns why one is not.
    async fn fetch_large_of(&self, job: &ApplyJob, key: &str) -> Result<Option<String>> {
        let Some(lease) = job.lease_at(key).await? else {
            return Ok(None);
        };
        let named = lease.snapshot();
        if !is_stored(named.digest()) {
            return Ok(None);
        }
        // The workspace may have been stored anew, by a newer host, since the pass looked.
        job.check_format().await?;
        let authority = job.authority();
        let trust = Trust::Named(&authority, &named);
        let source = self.snapshot_source(job).await;
        let top = source.read_top(&trust).await?;
        let stored = source.read_parts(&trust, top, Wanted::Contribution).await?;
        let bundle = beside_tasks(|| stored.contribution())?;
        let linked = bundle.linked_files()?;
        let installed = job.applier.install(&bundle, &linked, Large::Fetch).await?;
        debug_assert!(!installed.lacks_large);
        Ok(installed.problem)
    }

    /// `None` if no Git can read the repository.
    async fn apply_job(&self, keys: &HasKeys) -> Option<ApplyJob> {
        let attached = self.lock_attached().await.ok()?;
        let scratch = self.scratch_dir("contributions");
        attached.apply_job(&self.contributions, keys, scratch)
    }

    async fn apply_all(&self, job: &ApplyJob, seen: &mut BTreeMap<String, Seen>) -> Result<()> {
        let held: BTreeSet<String> = job
            .held
            .keys()
            .map(|workspace| s3_keys::workspace_lease(&job.domain_keys, workspace))
            .collect();
        if let Some(outdated) = job.format.outdated() {
            return Err(outdated.into());
        }
        let mut found = job.store.list("leases/").await?;
        found.retain(|object| !held.contains(&object.key));
        // A workspace that was held here meanwhile is applied anew when it no longer is.
        seen.retain(|key, _| found.iter().any(|object| object.key == *key));
        self.contributions.report().errors.retain(|what, _| {
            let is_own = |it: WorkspaceName| {
                // Nothing is taken over for one that the grant does not permit.
                job.held.contains_key(&it) && job.grant.allows_workspace_write(&it)
            };
            WorkspaceName::new(what).is_ok_and(is_own) || seen.contains_key(what)
        });
        let mut again = std::mem::take(&mut self.contributions.report().again);
        again.append(&mut self.contributions.large().fetched);
        for object in found {
            let (before, now) = (seen.get(&object.key), Instant::now());
            let is_same = before.is_some_and(|before| before.etag == object.etag);
            let failed = before.and_then(|before| before.failed);
            let is_due = failed.is_some_and(|failed| failed.again_at <= now);
            if is_same && !is_due && !again.contains(&object.key) {
                continue;
            }
            let roots = self.contributions.report().roots;
            let applied = Box::pin(self.apply_lease(job, &object.key)).await;
            if matches!(applied, Err(SpaceError::Outdated(_))) {
                // What was shown before stays, and nothing newer is taken.
                return applied.map(drop);
            }
            let shown = applied.unwrap_or_else(|err| Shown {
                problem: Some(err.to_string()),
                ..Shown::default()
            });
            if shown.lacks_large {
                let key = object.key.clone();
                self.contributions.large().wanted.insert(key);
                self.contributions.large_wanted.notify_one();
            }
            let has_failed = shown.problem.is_some();
            self.contributions.note_shown(&object.key, shown);
            self.contributions.note_roots_since(roots);
            let earlier = failed.filter(|_| is_same);
            let failed = has_failed.then(|| Failed::after(earlier, Instant::now()));
            let etag = object.etag;
            seen.insert(object.key, Seen { etag, failed });
        }
        let now = self.options.clock.now_unix();
        if !seen.values().any(|seen| seen.failed.is_some()) {
            self.contributions.report().last_applied_at = Some(now);
        }
        Ok(())
    }

    /// Show the contribution of the workspace whose lease is at `key`.
    async fn apply_lease(&self, job: &ApplyJob, key: &str) -> Result<Shown> {
        // It may have been deleted since it was listed. What it named stays.
        let Some(lease) = job.lease_at(key).await? else {
            return Ok(Shown::default());
        };
        let (workspace, snapshot) = (&lease.lease().workspace, &lease.lease().root_snapshot);
        let name = applied_name(workspace);
        let vfs = job.applier.vfs();
        let shown = vfs.store().get_meta(&name)?.unwrap_or_default();
        let shown = shown.split_first_chunk::<DIGEST_BYTES>();
        if shown.is_some_and(|(before, _)| before == snapshot.as_bytes()) {
            return Ok(Shown::default());
        }
        // The lease was read before this, and the store has all that it names.
        job.check_format().await?;
        let (authority, named) = (job.authority(), lease.snapshot());
        let trust = Trust::Named(&authority, &named);
        let source = self.snapshot_source(job).await;
        let top = if is_stored(snapshot) {
            Some(source.read_top(&trust).await?)
        } else {
            None
        };
        if top
            .as_ref()
            .is_some_and(|top| top.header.lacks_contribution)
        {
            // What is shown may be all that is left of it.
            return Err(SpaceError::Conflict {
                reason: format!(
                    "the host that has workspace '{workspace}' could not store its contribution, \
                     and the one before is lost"
                ),
            });
        }
        let linked_root = top.as_ref().and_then(|top| top.header.linked_tree);
        let record = applied_record(snapshot, linked_root.as_ref());
        if shown.is_some_and(|(_, linked)| linked == &record[DIGEST_BYTES..]) {
            // Only files of the workspace have changed.
            job.applier.note_applied(name, record).await?;
            return Ok(Shown::default());
        }
        // Nothing here changes before all parts are read and are what the snapshot says.
        let bundle = match top {
            Some(top) => {
                let stored = source.read_parts(&trust, top, Wanted::Contribution);
                let stored = stored.await?;
                Some(beside_tasks(|| stored.contribution())?)
            }
            None => None,
        };
        let linked = match &bundle {
            Some(bundle) => bundle.linked_files()?,
            None => LinkedFiles::default(),
        };
        let shown = job.applier.show(
            workspace.as_str(),
            bundle.as_ref(),
            &linked,
            Some((name, record)),
        );
        let shown = shown.await?;
        crash_point();
        info!(%workspace, "applied a contribution");
        Ok(shown)
    }

    async fn snapshot_source<'a>(&'a self, job: &'a ApplyJob) -> SnapshotSource<'a> {
        SnapshotSource::with_peers(&self.mesh, &self.content, job.store.as_ref()).await
    }

    /// Take over the contribution of each held workspace that still has that of its last holder.
    async fn restore_all(&self, job: &ApplyJob) -> Result<()> {
        let unrestored = job.unrestored()?;
        if unrestored.is_empty() {
            return Ok(());
        }
        job.check_format().await?;
        if let Err(error) = self.publish_shared().await {
            // A branch that is not here yet then counts as one of another value.
            debug!(%error, "a workspace is taken over without the newest shared data");
        }
        for (workspace, confirmed, left) in unrestored {
            let restored = self.restore_workspace(job, &workspace, &confirmed, left);
            let restored = Box::pin(restored).await;
            if restored.is_ok() {
                info!(%workspace, "took over the branches and operations of the workspace");
            }
            let restored = restored.unwrap_or_else(|err| Shown {
                problem: Some(err.to_string()),
                ..Shown::default()
            });
            self.contributions.note_shown(workspace.as_str(), restored);
        }
        Ok(())
    }

    async fn restore_workspace(
        &self,
        job: &ApplyJob,
        workspace: &WorkspaceName,
        confirmed: &Blake3Digest,
        left: Unrestored,
    ) -> Result<Shown> {
        // While it is not taken over, every snapshot of the workspace has the same linked tree.
        let source = SnapshotSource::new(&self.content, job.store.as_ref());
        let trust = Trust::Known(&job.domain_keys, *confirmed);
        let top = source.read_top(&trust).await?;
        let stored = source.read_parts(&trust, top, Wanted::All).await?;
        let bundle = Arc::new(beside_tasks(|| stored.whole())?);
        let linked = bundle.linked_files()?;
        let mut held: BTreeSet<WorkspaceName> = job.held.keys().cloned().collect();
        held.remove(workspace);
        let takeover = Takeover {
            workspace,
            others: held,
            becomes_own: job.takes_over,
            has_worktree: left != Unrestored::Areas,
        };
        let restored = job.applier.restore(takeover, &bundle, &linked).await;
        if restored.is_ok() {
            crash_point();
            self.flushes.wanted.notify_one();
            self.copy_wanted.notify_one();
        }
        restored
    }

    /// Take over what the last holders of the workspaces of this host have left with them.
    async fn restore_held(&self) -> Result<()> {
        let _alone = self.contributions.seen.lock().await;
        let (keys, stop) = self.flushes.keys().await;
        let Some(job) = self.apply_job(&keys).await else {
            return Ok(());
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Ok(()),
            restored = self.restore_all(&job) => restored,
        }
    }

    /// Take over what `workspace` comes with, so that it can be copied in. Returns why that is not
    /// done if it is not.
    pub(super) async fn restore_for_copy(&self, workspace: &WorkspaceName) -> String {
        let restored = self.restore_held().await.err().map(|err| err.to_string());
        // Others that wait may need no more than this.
        self.copy_wanted.notify_one();
        let why = restored.or_else(|| {
            let report = self.contributions.report();
            let unapplied = report.errors.get(workspace.as_str());
            unapplied.map(|it| it.reason.clone())
        });
        why.unwrap_or_else(|| "its branches and commits are not taken over yet".into())
    }

    /// Wait for the branches, the index and the operations of a workspace that was just attached,
    /// but not for longer than a client waits. What is left is done in the background.
    pub(super) async fn await_restored(&self) {
        // Before the operations of the last holder are here, whose refs may not all come.
        self.keep_unreachable_commits(true).await;
        match timeout(ATTACH_RESTORE_WAIT, self.restore_held()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "the contribution of a workspace is taken over later"),
            Err(_) => info!("the contribution of a workspace is still being taken over"),
        }
        self.contributions.wanted.notify_one();
    }

    /// Fail if a flush has stored the files of `workspace`, but not what it contributes. The
    /// workspace is about to be given up, and then nobody would store that.
    ///
    /// A contribution that is still that of the last holder is in the snapshot. That is enough if
    /// `others_may_follow`, so that another workspace can publish the changes of this host.
    pub(super) async fn check_contributed(
        &self,
        workspace: &WorkspaceName,
        others_may_follow: bool,
    ) -> Result<()> {
        let attached = self.lock_attached().await?;
        let store = attached.local.store();
        let is_kept = matches!(
            Unrestored::read(store, workspace)?,
            Some(Unrestored::All | Unrestored::Areas)
        );
        if !attached.wants_to_contribute(workspace)? || (is_kept && others_may_follow) {
            return Ok(());
        }
        let error = attached.active_lease(workspace)?.contribution_error.clone();
        Err(SpaceError::FlushIncomplete {
            workspace: workspace.clone(),
            reason: format!(
                "its files are stored, but not its branches, commits and artifacts: {}",
                error.unwrap_or_else(|| "they have changed again".into())
            ),
        })
    }

    /// Store contributions and shared data while Git and `jj` can still read the repository, which
    /// they do through the mount. Fails if something is not stored, because that cannot be made up
    /// for without the mount. If there is no repository, everything is left to the flush that
    /// follows the unmount.
    pub(super) async fn publish_before_unmount(&self) -> Result<()> {
        let (mount, waiting) = {
            let Ok(attached) = self.lock_attached().await else {
                return Ok(());
            };
            let Some(mount) = attached.mount() else {
                return Ok(());
            };
            let held: Vec<_> = attached.leases.keys().cloned().collect();
            (mount, held)
        };
        let published = async {
            let vfs = Arc::clone(&mount.vfs);
            let asked = tokio::task::spawn_blocking(move || needs_tools(&vfs)).await;
            if !asked.map_err(std::io::Error::other)?? && !self.wants_to_publish().await? {
                return Ok(());
            }
            self.try_write_back(&mount).await?;
            self.publish_all_shared().await?;
            for workspace in waiting {
                let is_wanted = {
                    let attached = self.lock_attached().await?;
                    attached.wants_to_contribute(&workspace)?
                        && !attached.left_out_and_stored()?.contains(&workspace)
                };
                if is_wanted {
                    self.flush_workspace(&workspace).await?;
                    self.check_contributed(&workspace, false).await?;
                }
            }
            Ok(())
        };
        let in_time = timeout(TEARDOWN_PUBLISH_TIMEOUT, published).await;
        in_time.unwrap_or_else(|_| {
            let reason =
                "branches, commits and shared files are still being stored; try again soon";
            Err(SpaceError::Io(std::io::Error::other(reason)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_root_has_the_leases_that_lack_commits_tried_again() {
        let unapplied = |lacks_commits| Unapplied {
            reason: "commits are missing".into(),
            lacks_commits,
        };
        let all = || {
            let all = [("leases/1", true), ("leases/2", false), ("agent-1", true)];
            BTreeMap::from(all.map(|(what, lacks)| (what.to_owned(), unapplied(lacks))))
        };
        for (roots, is_known) in [(0, false), (1, false), (2, true)] {
            let mut report = ApplyReport {
                errors: all(),
                roots,
                ..ApplyReport::default()
            };
            assert!(report.try_incomplete_again(), "{roots}");
            assert_eq!(report.again, BTreeSet::from(["leases/1".to_owned()]));
            assert_eq!(report.errors["leases/1"], unapplied(is_known), "{roots}");
            assert!(!report.errors["leases/2"].lacks_commits);
            // One that was taken over is not looked at again.
            assert!(report.errors["agent-1"].lacks_commits);
        }
        let mut report = ApplyReport::default();
        assert!(!report.try_incomplete_again());
    }

    #[test]
    fn missing_commits_count_once_the_shared_data_was_read() {
        use crate::service::publish::SharedReports;
        use space_core::model::SharedPublicationState::{Clean, Incomplete};

        // Whether a shared ref and a contribution lack commits, and the last pass over the shared
        // data that applied all and that failed.
        for (shared, contributed, last_applied_at, last_error, state) in [
            (false, false, Some(1), None, Clean),
            (true, false, None, None, Incomplete),
            (true, false, Some(1), None, Incomplete),
            (false, true, Some(1), None, Incomplete),
            (true, true, None, None, Incomplete),
            // Nothing is known about the shared commits that it relies on.
            (false, true, None, None, Clean),
            (
                true,
                true,
                Some(1),
                Some("the store cannot be reached"),
                Clean,
            ),
        ] {
            let mut reports = SharedReports::default();
            reports.published.lacks_commits = shared;
            reports.published.last_applied_at = last_applied_at;
            reports.published.last_error = last_error.map(str::to_owned);
            for (what, lacks_commits) in [("leases/1", contributed), ("leases/2", false)] {
                let reason = "it is not complete".to_owned();
                let unapplied = Unapplied {
                    reason,
                    lacks_commits,
                };
                reports.applied.errors.insert(what.to_owned(), unapplied);
            }
            let case = (shared, contributed, last_applied_at, last_error);
            assert_eq!(reports.stored_state(), state, "{case:?}");
        }
    }
}

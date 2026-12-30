//! A Space that this host has as a local copy, because it cannot mount it.
//!
//! Everything but the way between programs and the local store is as under a mount. So this only
//! says when files are copied in, when passes run, and when the files are deleted. Whoever takes
//! the turn of the copy, for a pass, does so before the state of the daemon is locked.

use super::{state::AttachedSpace, teardown::Teardown, ActiveLease, SpaceDaemon, SpaceState};
use crate::{
    contributions::{
        apply::{correct_config, create_repository},
        earlier::copy_earlier_refs,
        tools::MountUse,
    },
    limits::{HAND_BACK_TIMEOUT, SHARED_FIRST_TIMEOUT},
    local_copy::{
        close::{discard, open_left},
        keeper::{LocalCopy, Placed},
        pass::Report,
        record::{check_place, create_root, delete_record, new_record, resolved, write_record},
    },
};
use space_core::{
    limits::{
        COPY_FLUSH_PASS_TIMEOUT_SECONDS, COPY_LAST_PASS_TIMEOUT_SECONDS, COPY_PASS_GAP_MAX_SECONDS,
        COPY_PASS_GAP_MIN_SECONDS,
    },
    local_copy::CopyProblems,
    model::{
        Blake3Digest, LocalCopyRecord, LocalCopyStatus, SpaceGrant, SpaceIpcResponse, WorkspaceName,
    },
    Result, SpaceError,
};
use space_nfs::DiskTree;
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const FLUSH_PASS_TIMEOUT: Duration = Duration::from_secs(COPY_FLUSH_PASS_TIMEOUT_SECONDS);
const LAST_PASS_TIMEOUT: Duration = Duration::from_secs(COPY_LAST_PASS_TIMEOUT_SECONDS);
/// Passes at the end of a grant. The second one finds what was written during the first.
const LAST_PASSES: u32 = 2;
const RETRY_GAP: Duration = Duration::from_secs(COPY_PASS_GAP_MAX_SECONDS);

fn refused(reason: String) -> SpaceError {
    SpaceError::Validation { reason }
}

fn failed(text: String) -> SpaceError {
    SpaceError::Io(io::Error::other(text))
}

/// Fail if a pass has left out one of `trees`, content of it, or the state of Git.
fn check_stored(report: &Report, trees: &[DiskTree]) -> Result<()> {
    if let Some(unread) = trees.iter().find(|tree| !report.trees.contains(tree)) {
        return Err(failed(format!(
            "'{}' of the local copy was not read, because it ends, or because this host does not \
             hold the workspace; what programs have changed there may be on the disk only",
            unread.path()
        )));
    }
    let mut of = trees.iter().filter_map(|tree| report.problems_of.get(tree));
    if let Some(lost) = of.find_map(CopyProblems::lost) {
        return Err(failed(format!("not everything can be stored: {lost}")));
    }
    if !report.has_git_state {
        return Err(failed(
            "the state of Git did not keep still, or lacks an object, so its last changes are not \
             stored; repeat the command once no Git command runs"
                .into(),
        ));
    }
    Ok(())
}

fn still_written(path: &str) -> SpaceError {
    let text = format!("'{path}' was changed just now; end the programs that write to the copy");
    SpaceError::Io(io::Error::new(io::ErrorKind::ResourceBusy, text))
}

fn kept_files(path: &Path, files: &str) -> SpaceError {
    failed(format!(
        "the local copy at '{}' has ended, but these files are not in the Space and stay there: \
         {files}; move them away and repeat the command, or delete them with --discard",
        path.display()
    ))
}

/// The same after the release of one workspace. The rest of the copy goes on.
fn kept_after_release(path: &Path, workspace: &WorkspaceName, files: &str) -> SpaceError {
    failed(format!(
        "workspace '{workspace}' was released, but these files are not in the Space and stay in \
         the local copy at '{}': {files}; move them away. If you attach the workspace here again \
         before, they stay below .kleya/ended",
        path.display()
    ))
}

impl AttachedSpace {
    /// The copy of the Space, if this host has it as one.
    pub(super) fn live_copy(&self) -> Option<&Arc<LocalCopy>> {
        self.copy.as_ref().filter(|copy| copy.is_there())
    }

    /// Where the copy is, or where it was to be if copying in has failed. A workspace that is
    /// attached then begins it again.
    pub(super) fn copied_to(&self) -> Option<PathBuf> {
        let copy = self.copy.as_ref();
        let copy = copy.filter(|copy| copy.is_there() || copy.has_failed());
        copy.map(|copy| copy.path().to_path_buf())
    }

    /// Where programs find the files of the Space now.
    pub(super) fn files_at(&self) -> Option<PathBuf> {
        let copy = self.live_copy().filter(|copy| copy.is_ready());
        let copied_to = copy.map(|copy| copy.path().to_path_buf());
        self.mounted_at().or(copied_to)
    }

    /// What the store needs before the files of a copy at `path` are written from it or read into
    /// it.
    fn prepare_for_copy(&mut self, path: &Path) -> Result<()> {
        self.use_scope()?;
        create_repository(&self.vfs)?;
        self.vfs.set_mount_root(Some(path.display().to_string()));
        if let Err(error) = correct_config(&self.vfs) {
            warn!(%error, "the managed settings in repo/.git/config were not checked");
        }
        if let Err(error) = copy_earlier_refs(&self.vfs) {
            warn!(%error, "the work of other hosts is not at refs/space/ yet");
        }
        Ok(())
    }

    /// Fail if the disk has files of `workspace`, for which this host has no lease, or is about to
    /// get them. Another host has taken it, or they could not be deleted.
    ///
    /// The store is about to get the files of the last holder. A pass would take the old ones on
    /// the disk for edits, and replace newer content by them.
    pub(super) fn check_no_old_files(&self, workspace: &WorkspaceName) -> Result<()> {
        let tree = DiskTree::Workspace(workspace.clone());
        let copy = self.copy.as_ref();
        if copy.is_some_and(|copy| copy.is_copying(workspace)) {
            return Err(refused(format!(
                "workspace '{workspace}' is still being copied in; repeat the command"
            )));
        }
        if !self.vfs.disk_trees()?.contains_key(&tree) {
            return Ok(());
        }
        Err(refused(format!(
            "the local copy still has files of workspace '{workspace}' from before; repeat the \
             command"
        )))
    }

    /// Fail unless the files of `workspace` can be copied in and brought back.
    fn check_may_copy(&self, workspace: &WorkspaceName) -> Result<()> {
        // One that is being copied in is there as soon as it does not wait any more.
        let copy = self.copy.as_ref();
        if copy.is_some_and(|copy| copy.is_copying(workspace) || copy.has(workspace)) {
            return Ok(());
        }
        self.check_no_old_files(workspace)?;
        let has = |name: &str| -> Result<bool> {
            let found = self
                .vfs
                .lookup_rel_path(&format!("ws/{workspace}/{name}"))?;
            Ok(found.is_some())
        };
        if has(".jj")? && !has(".git")? {
            return Err(refused(format!(
                "workspace '{workspace}' is one of jj without a Git worktree, and a local copy is \
                 for Git; use a host that can mount the Space"
            )));
        }
        Ok(())
    }
}

/// Fail if `grant` is not limited. With another one, a mistake about a file that is missing on the
/// disk would delete it for every host.
fn check_grant_for_copy(grant: &SpaceGrant) -> Result<()> {
    if grant.workspaces.is_empty() {
        return Err(refused(
            "a local copy needs a grant that is limited to workspaces".into(),
        ));
    }
    Ok(())
}

impl SpaceDaemon {
    /// Where the record of a copy is. The local store can have another place.
    fn space_dir(&self) -> PathBuf {
        LocalCopyRecord::space_dir(&self.options.state_dir, &self.options.space)
    }

    /// Knows which commands of Git run in the repository.
    fn repository_use(&self) -> Arc<MountUse> {
        Arc::clone(&self.contributions.in_use)
    }

    /// The copy that this daemon has in use.
    async fn copy_in_use(&self) -> Option<Arc<LocalCopy>> {
        match &self.state.lock().await.space {
            SpaceState::Attached(attached) => attached.live_copy().cloned(),
            SpaceState::Suspended(suspended) => {
                let copy = suspended.copy.as_ref().filter(|_| suspended.is_ending());
                copy.cloned()
            }
            SpaceState::Detached => None,
        }
    }

    /// The record of a copy whose files this host may still have, also of one that is in use.
    pub(super) fn copy_record(&self) -> Result<Option<LocalCopyRecord>> {
        LocalCopyRecord::read(&self.space_dir())
    }

    /// Whether files of a copy are left. If that is not known, they are.
    pub(super) fn has_copy_files(&self) -> bool {
        !matches!(self.copy_record(), Ok(None))
    }

    /// Fail if an earlier daemon, or an earlier grant, has left a copy.
    pub(super) fn check_no_left_copy(&self) -> Result<()> {
        let Some(record) = self.copy_record()? else {
            return Ok(());
        };
        let space = &self.options.space;
        Err(refused(format!(
            "'{}' has files of space '{space}' from a local copy that was not ended, and edits \
             in them may be stored nowhere else; attach the Space as a local copy again to go on \
             with them, or delete them and the local store with `kleya space unmount {space} \
             --discard`",
            record.path.display()
        )))
    }

    /// Fail unless the copy that was left can go on at `path`, or a new one can be made there if
    /// there is none. Changes nothing.
    pub(super) fn check_copy_place(&self, path: Option<&Path>) -> Result<()> {
        let Some(record) = self.copy_record()? else {
            return self.check_new_copy(&self.copy_path(path)?);
        };
        if path.is_some_and(|path| path != record.path) {
            return self.check_no_left_copy();
        }
        if self.store_dir.has_store() {
            return Ok(());
        }
        let space = &self.options.space;
        Err(refused(format!(
            "'{}' has files of space '{space}' from a local copy whose local store is gone, so \
             nothing says which of them are stored; save what you need of them, and delete them \
             with `kleya space unmount {space} --discard`",
            record.path.display()
        )))
    }

    /// The copy that was left, unless this daemon has it in use. Nothing reads its files yet.
    pub(super) fn find_left_copy(
        &self,
        attached: &mut AttachedSpace,
    ) -> Result<Option<Arc<LocalCopy>>> {
        if attached.live_copy().is_some_and(|copy| !copy.is_kept()) {
            return Ok(attached.copy.clone().filter(|copy| copy.is_left()));
        }
        let Some(record) = self.copy_record()? else {
            return Ok(None);
        };
        if record.space_id != attached.config.space_id {
            return Err(refused(format!(
                "the local copy at '{}' is of another Space with the same name",
                record.path.display()
            )));
        }
        let (vfs, clock) = (Arc::clone(&attached.vfs), Arc::clone(&self.options.clock));
        let copy = LocalCopy::left(record, self.space_dir(), vfs, clock, self.repository_use());
        attached.copy = Some(Arc::clone(&copy));
        Ok(Some(copy))
    }

    /// Go on with the files of `copy`, and bring what programs have changed without a daemon into
    /// the store. This comes before anything else, also before it is known who holds the
    /// workspaces: what this changes stays on this host.
    pub(super) async fn recover_copy(&self, copy: &Arc<LocalCopy>) -> Result<()> {
        let held = {
            let mut attached = self.lock_attached().await?;
            attached.prepare_for_copy(copy.path())?;
            for workspace in attached.leases.keys() {
                attached.vfs.activate_workspace_lease(workspace)?;
            }
            let epoch = |active: &ActiveLease| active.held.lease().epoch;
            let leases = attached.leases.iter();
            leases.map(|(name, it)| (name.clone(), epoch(it))).collect()
        };
        copy.recover(held).await?;
        if !copy.is_open() {
            return Ok(());
        }
        // The status says why if this fails, and no flush begins before one has succeeded.
        if let Err(err) = copy.pass(FLUSH_PASS_TIMEOUT).await {
            warn!(error = %err, "what was changed without a daemon is not stored yet");
        }
        Ok(())
    }

    /// Take the directory of a workspace that another host has taken away from programs, and
    /// bring what they have changed there into the store.
    pub(super) async fn take_from_copy(&self, workspace: &WorkspaceName, epoch: u64) -> Result<()> {
        match self.copy_in_use().await {
            // What is left was not read yet, so this fails until that is done.
            Some(copy) if copy.is_open() || copy.is_left() => {
                copy.lose(workspace, epoch, FLUSH_PASS_TIMEOUT).await
            }
            _ => Ok(()),
        }
    }

    /// Delete the files of a workspace that this host has given up to another one, whose edits
    /// here are all in the bucket.
    pub(super) async fn end_given_up(&self, workspace: &WorkspaceName) {
        let Some(copy) = self.copy_in_use().await else {
            return;
        };
        match copy.end_workspace(workspace).await {
            Ok(None) => {}
            Ok(Some(files)) => warn!(%workspace, files, "files that the store lacks are kept"),
            Err(err) => warn!(%workspace, error = %err, "the files in the local copy stay"),
        }
    }

    /// Delete the worktree of a workspace whose edits are in quarantine now.
    pub(super) async fn end_worktree_of(&self, workspace: &WorkspaceName) {
        let Some(copy) = self.copy_in_use().await else {
            return;
        };
        if let Err(err) = copy.end_lost_worktree(workspace).await {
            warn!(%workspace, error = %err, "the worktree in the local copy stays");
        }
    }

    /// Delete what the copy has of `workspace` from before, unless this host holds it.
    pub(super) async fn clear_of_copy(&self, workspace: &WorkspaceName) -> Result<()> {
        let copy = {
            let attached = self.lock_attached().await?;
            let is_held = attached.leases.contains_key(workspace);
            attached.live_copy().filter(|_| !is_held).cloned()
        };
        match copy {
            // One that is left has to be read first, so this fails for it.
            Some(copy) if copy.is_open() || copy.is_left() => copy.clear(workspace).await,
            _ => Ok(()),
        }
    }

    /// Fail if no copy can be made at `path`. Changes nothing.
    pub(super) fn check_new_copy(&self, path: &Path) -> Result<()> {
        if !cfg!(target_os = "linux") {
            return Err(refused("local copies are for Linux hosts only".into()));
        }
        self.check_no_left_copy()?;
        // The store can be elsewhere now. A move back to its usual place clears that place.
        if resolved(path)?.starts_with(resolved(&self.options.state_dir)?) {
            return Err(refused(format!(
                "no local copy at {}: it is in the state directory of Kleya",
                path.display()
            )));
        }
        check_place(path)?;
        self.check_apart(&resolved(path)?, "hold the local copy")
    }

    /// What the status says of files that no daemon keeps in step with the store.
    pub(super) fn left_copy_status(&self) -> Option<Box<LocalCopyStatus>> {
        let record = self.copy_record().ok().flatten()?;
        Some(Box::new(LocalCopyStatus::of_left(&record)))
    }

    /// Fail unless the Space can be a copy under `grant`. This comes before the last grant is
    /// replaced, which then goes on.
    pub(super) async fn check_grant_of_copy(&self, grant: &SpaceGrant) -> Result<()> {
        check_grant_for_copy(grant)?;
        let state = self.state.lock().await;
        let leases = match &state.space {
            SpaceState::Attached(attached) => &attached.leases,
            SpaceState::Suspended(suspended) => &suspended.leases,
            SpaceState::Detached => return Ok(()),
        };
        let mut held = leases.keys();
        match held.find(|workspace| !grant.allows_workspace_write(workspace)) {
            None => Ok(()),
            Some(workspace) => Err(refused(format!(
                "this host holds workspace '{workspace}', and the grant for its local copy does \
                 not permit it"
            ))),
        }
    }

    /// Have `workspace`, which was just attached, copied in, and make the copy at `path` if there
    /// is none. The caller goes on without waiting for the files.
    ///
    /// A lease that `is_new` is given back if that is refused.
    pub(super) async fn copy_in(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        path: &Path,
        is_new: bool,
    ) -> Result<()> {
        let queued = self.queue_copy(attached, path);
        if queued.is_err() && is_new {
            self.hand_back(attached, workspace).await;
        }
        queued
    }

    fn queue_copy(&self, attached: &mut AttachedSpace, path: &Path) -> Result<()> {
        // One that another host has taken is about to go.
        let held = attached.leases.iter().filter(|(_, it)| !it.is_superseded);
        let held: Vec<WorkspaceName> = held.map(|(name, _)| name.clone()).collect();
        for workspace in &held {
            attached.check_permitted(workspace)?;
            attached.check_may_copy(workspace)?;
        }
        let copy = match attached.live_copy() {
            Some(copy) => Arc::clone(copy),
            None => self.create_copy(attached, path)?,
        };
        if !copy.add(held) {
            return Err(refused(format!(
                "the local copy at '{}' is ending",
                copy.path().display()
            )));
        }
        self.copy_wanted.notify_one();
        Ok(())
    }

    /// Make the empty directories of a copy, and note where they are.
    fn create_copy(&self, attached: &mut AttachedSpace, path: &Path) -> Result<Arc<LocalCopy>> {
        assert!(attached.nfs.is_none());
        self.check_new_copy(path)?;
        if !attached.vfs.disk_trees()?.is_empty() {
            return Err(self.lost_copy());
        }
        attached.prepare_for_copy(path)?;
        let record = new_record(attached.config.space_id, path.to_path_buf())?;
        let dir = self.space_dir();
        write_record(&dir, &record)?;
        if let Err(err) = create_root(&record) {
            // The directory is as it was before, unless it has become the copy after all. If it
            // is something else by now, a record of it would be in the way for good.
            if !matches!(open_left(&record), Ok(Some(_))) {
                delete_record(&dir)?;
            }
            return Err(err);
        }
        let clock = Arc::clone(&self.options.clock);
        let vfs = Arc::clone(&attached.vfs);
        let copy = LocalCopy::new(record, dir, vfs, clock, self.repository_use());
        attached.copy = Some(Arc::clone(&copy));
        Ok(copy)
    }

    /// Why a store cannot be used in which files of a copy are noted that has no record.
    pub(super) fn lost_copy(&self) -> SpaceError {
        self.store_dir.unusable(
            "it notes the files of a local copy, and the record that says where they are is \
             missing",
        )
    }

    /// Give a workspace back that nobody has worked in here, so that no other host has to take it
    /// over.
    async fn hand_back(&self, attached: &mut AttachedSpace, workspace: &WorkspaceName) {
        let Ok(active) = attached.active_lease(workspace) else {
            return;
        };
        let snapshot: Blake3Digest = active.confirmed;
        let released = self.release_lease(attached, workspace, snapshot);
        match timeout(HAND_BACK_TIMEOUT, released).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(%workspace, error = %err, "the lease still names this host"),
            Err(_) => warn!(%workspace, "the lease may still name this host: no answer in time"),
        }
    }

    /// Copy in what waits, and bring back what programs have changed, until `shutdown`.
    pub async fn follow_local_copy(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            let gap = tokio::select! {
                () = shutdown.cancelled() => return,
                gap = self.tend_local_copy() => gap,
            };
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.copy_wanted.notified() => {}
                () = sleep(gap) => {}
            }
        }
    }

    /// Copy in the next workspace, or run one pass. Returns how long to wait until the next time.
    pub async fn tend_local_copy(&self) -> Duration {
        let copy = self.copy_in_use().await;
        let Some(copy) = copy else {
            return RETRY_GAP;
        };
        if copy.wants_repository() {
            // Later, the settings that all hosts share stay as programs have them.
            match timeout(SHARED_FIRST_TIMEOUT, self.publish_shared()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => debug!(error = %err, "the shared data is not complete yet"),
                Err(_) => debug!("the shared data takes longer than the local copy waits"),
            }
        }
        match copy.place_next().await {
            None => copy.keep_up().await,
            // Whoever has stopped it need not know of the workspaces that still wait.
            Some(Placed::Later) => Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS),
            Some(Placed::Repository) => {
                // Commands of Git can read the repository from now on.
                self.contributions.wanted.notify_one();
                self.publications.ask();
                Duration::ZERO
            }
            Some(Placed::Unrestored(workspace)) => {
                let why = self.restore_for_copy(&workspace).await;
                // This counts only if it is still not taken over.
                copy.put_off(&workspace, why, RETRY_GAP);
                Duration::ZERO
            }
            Some(Placed::Yes(_)) => {
                self.flushes.wanted.notify_one();
                Duration::ZERO
            }
            Some(Placed::No(given_up)) => {
                self.give_back_unused(&given_up).await;
                Duration::ZERO
            }
        }
    }

    /// Release workspaces that could not be copied in, unless this host has edits of them.
    async fn give_back_unused(&self, workspaces: &BTreeSet<WorkspaceName>) {
        for workspace in workspaces {
            let _turn = self.flushes.turn(workspace).await;
            let Ok(mut attached) = self.lock_attached().await else {
                return;
            };
            let has_edits = attached.local.store().edits();
            let has_edits = has_edits.map_or(true, |edits| edits.is_unflushed(workspace));
            let is_unused =
                |active: &ActiveLease| active.seq == 0 && active.last_flush_at.is_none();
            let is_unused = attached.leases.get(workspace).is_some_and(is_unused);
            if is_unused && !has_edits {
                self.hand_back(&mut attached, workspace).await;
            }
        }
    }

    /// Bring what programs have changed in the copy into the store, for a flush of `workspace`
    /// that a user has asked for. Returns why the flush is not enough, if it is not.
    pub(super) async fn pass_for_flush(&self, workspace: &WorkspaceName) -> Result<Result<()>> {
        let Some(copy) = self.copy_in_use().await else {
            return Ok(Ok(()));
        };
        // Any other one is not held, which the flush says.
        if copy.is_copying(workspace) || copy.why_failed(workspace).is_some() {
            return Err(not_there(&copy, workspace));
        }
        let report = copy.pass(FLUSH_PASS_TIMEOUT).await?;
        let trees = [DiskTree::Repository, DiskTree::Workspace(workspace.clone())];
        Ok(check_stored(&report, &trees))
    }

    /// Release a workspace of a copy, whose turn the caller has, and delete its files.
    pub(super) async fn release_copied(
        &self,
        copy: &Arc<LocalCopy>,
        workspace: &WorkspaceName,
        progress: &mut crate::snapshot_build::UploadProgress,
    ) -> Result<()> {
        self.pass_for_flush(workspace).await??;
        Box::pin(self.flush_by_turn(progress, workspace)).await?;
        let report = copy.pass(FLUSH_PASS_TIMEOUT).await?;
        let tree = DiskTree::Workspace(workspace.clone());
        if let Some(path) = report.edited.get(&tree) {
            return Err(still_written(path));
        }
        check_stored(&report, &[tree])?;
        copy.leave_out(workspace).await?;
        let released = async {
            self.lock_attached()
                .await?
                .vfs
                .release_workspace_lease(workspace);
            let snapshot = Box::pin(self.flush_by_turn(progress, workspace)).await?;
            self.check_contributed(workspace, true).await?;
            self.release_flushed(workspace, snapshot).await
        };
        if let Err(err) = released.await {
            copy.take_back(workspace).await?;
            return Err(err);
        }
        match copy.end_workspace(workspace).await? {
            None => Ok(()),
            Some(files) => Err(kept_after_release(copy.path(), workspace, &files)),
        }
    }

    /// The first steps of a teardown: store what programs have changed. Until this has succeeded,
    /// nothing has changed for them.
    pub(super) async fn store_copy_edits(&self, teardown: Teardown) -> Result<()> {
        let Some(copy) = self.copy_in_use().await else {
            return Ok(());
        };
        // What is being copied in begins again if the teardown fails.
        let _placing = copy.stop_placing().await;
        let goes_on = teardown.force || teardown.discard;
        if copy.is_left() && !(goes_on || teardown.offline) {
            // It says why nothing of it was read.
            return copy.pass(FLUSH_PASS_TIMEOUT).await.map(drop);
        }
        if !copy.is_open() {
            return Ok(());
        }
        let stored = self.store_twice(&copy, teardown, goes_on).await;
        if goes_on {
            // Also if the last pass was not reached. An edit that a later one finds would be in
            // the store after the last flush, and be released as if it were in the bucket.
            copy.hold_still().await?;
        }
        stored
    }

    /// Go on with the copy after a teardown that has failed before it deleted anything.
    pub(super) async fn go_on_with_copy(&self) {
        if let Some(copy) = self.copy_in_use().await {
            copy.go_on();
            if copy.has_repository() {
                self.contributions.in_use.open();
            }
            self.copy_wanted.notify_one();
        }
    }

    async fn store_twice(
        &self,
        copy: &Arc<LocalCopy>,
        teardown: Teardown,
        goes_on: bool,
    ) -> Result<()> {
        // Both passes together have the shorter limit.
        let until = Instant::now() + LAST_PASS_TIMEOUT;
        let limit = || {
            if goes_on {
                until.saturating_duration_since(Instant::now())
            } else {
                FLUSH_PASS_TIMEOUT
            }
        };
        let everything = |report: &Report| {
            let trees: Vec<DiskTree> = report.problems_of.keys().cloned().collect();
            check_stored(report, &trees)
        };
        let report = copy.pass(limit()).await?;
        if !goes_on && !teardown.offline {
            everything(&report)?;
        }
        if !teardown.offline {
            let held: Vec<WorkspaceName> = {
                let attached = self.lock_attached().await?;
                attached.leases.keys().cloned().collect()
            };
            for workspace in &held {
                match self.flush_workspace(workspace).await {
                    Err(err) if goes_on => {
                        warn!(%workspace, error = %err, "workspace not flushed");
                    }
                    flushed => drop(flushed?),
                }
            }
        }
        let report = copy.last_pass(limit()).await?;
        if goes_on || teardown.offline {
            return Ok(());
        }
        if let Some(path) = report.edited.values().next() {
            return Err(still_written(path));
        }
        everything(&report)
    }

    /// What takes the place of the last write-back when a grant ends: bring what programs have
    /// changed into the local store, and delete the files. Returns what stays on the disk, or why
    /// that is not known.
    pub(super) async fn end_with_grant(&self, copy: &Arc<LocalCopy>) -> Option<String> {
        if !copy.is_there() {
            return None;
        }
        if copy.is_left() {
            return Some("nothing of it was read since the daemon began".into());
        }
        for _ in 0..LAST_PASSES {
            if let Err(err) = copy.last_pass(LAST_PASS_TIMEOUT).await {
                warn!(error = %err, "the last pass of the grant has failed");
            }
        }
        match copy.end().await {
            Ok(files) => files,
            Err(err) => Some(err.to_string()),
        }
    }

    /// The last step before the store is closed: delete the files of the copy, except those that
    /// the store does not have. With them left, this fails, and can be repeated.
    pub(super) async fn end_copy(&self, teardown: Teardown) -> Result<()> {
        let copy = self.copy_in_use().await;
        if copy.is_some() {
            self.contributions.in_use.close().await;
        }
        match copy {
            Some(copy) if teardown.discard => copy.discard().await,
            // The next attach goes on with it, as after a crash.
            Some(copy) if copy.is_left() && teardown.accepts_unflushed() => Ok(()),
            Some(copy) => match copy.end().await? {
                None => Ok(()),
                Some(files) => Err(kept_files(copy.path(), &files)),
            },
            None if teardown.discard => self.discard_left_copy().await,
            None if teardown.accepts_unflushed() => Ok(()),
            None => self.check_no_left_copy(),
        }
    }

    /// Delete the files that an earlier daemon has left. It needs no key.
    async fn discard_left_copy(&self) -> Result<()> {
        let Some(record) = self.copy_record()? else {
            return Ok(());
        };
        let dir = self.space_dir();
        let deleting = tokio::task::spawn_blocking(move || {
            if let Some(disk) = open_left(&record)? {
                discard(&disk, &record.path)?;
            }
            delete_record(&dir)
        });
        deleting.await.map_err(io::Error::other)?
    }

    /// Refuse a command that puts files into the Space through its mount.
    pub(super) async fn check_not_copied(&self, what: &str) -> Result<()> {
        if self.copy_in_use().await.is_none() {
            return Ok(());
        }
        Err(refused(format!(
            "{what} needs a host that mounts the Space, and this one has a local copy"
        )))
    }

    /// The answer to a flush that a user has asked for.
    pub(super) async fn flush_for_user(
        &self,
        workspace: &WorkspaceName,
    ) -> Result<SpaceIpcResponse> {
        let passed = self.pass_for_flush(workspace).await?;
        self.flush_workspace(workspace).await?;
        passed.map(|()| SpaceIpcResponse::Ok)
    }
}

/// Why a workspace is not in a copy.
pub(super) fn not_there(copy: &LocalCopy, workspace: &WorkspaceName) -> SpaceError {
    failed(match copy.why_failed(workspace) {
        Some(why) => format!("workspace '{workspace}' was not copied in: {why}"),
        None => format!(
            "workspace '{workspace}' is still being copied in; repeat the command once it is there"
        ),
    })
}

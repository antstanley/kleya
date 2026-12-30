//! Going on with leases after a restart, and giving way to a host that has taken a workspace.
//!
//! The order in which a workspace is fenced is what keeps its edits: the kernel writes back what
//! it has cached, the workspace becomes read-only, a snapshot with every edit is stored and named
//! by a confirmed `QuarantineRecord`, and only then does the local tree move to the quarantine
//! directory. One transaction moves it, shows the tree of the new holder, and notes both. So a
//! crash before it starts again with the whole tree.

use super::{
    access::AccessAttempts,
    durable::{error_text, put_carry, Fence},
    flush::{Begun, FlushAttempt, FlushJob},
    state::{not_listed, AttachedSpace},
    SpaceDaemon,
};
use crate::{
    snapshot_build::{store_snapshot, LinkedSource, UploadProgress, UploadedSnapshot},
    snapshot_sync::{load_snapshot, SnapshotSource},
};
use space_core::{
    authority::{AcceptedLease, RecordAuthority},
    leases::{CurrentLease, FlushStart},
    model::{QuarantineName, QuarantineRecord, UnpublishedArea, WorkspaceName},
    ports::ObjectStore,
    Result, SpaceError,
};
use space_nfs::{crash_point, storage::EditMark, DiskTree, Staged};
use std::{collections::BTreeSet, sync::Arc};
use tracing::{info, warn};

const NOT_SHOWN: &str =
    "the tree of the new holder is not shown yet; the edits made here are in quarantine";

/// Who holds a workspace after the daemon has tried to take up its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TakenUp {
    /// This host, under the key of this run.
    Held,
    /// This host, by a lease that no other host accepts. The next one has to name a snapshot that
    /// is certain to be complete, which only a flush makes.
    NeedsFlush,
    /// Another host.
    ByAnother,
}

/// What is left to do for a workspace that an earlier run held. It may take long, so the state of
/// the daemon is not locked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsettled {
    /// Flush it, because its last snapshot came too late, or because another host has it and there
    /// are edits here that no snapshot has. The flush then stores them in quarantine.
    Flush,
    /// Another host has it, and nothing here is missing from the bucket.
    Leave,
}

/// What to do after the lease was `taken_up`. `None` means that this host goes on with its tree
/// and edits.
const fn after_restart(taken_up: TakenUp, has_edits: bool) -> Option<Unsettled> {
    match (taken_up, has_edits) {
        (TakenUp::Held, _) => None,
        (TakenUp::NeedsFlush, _) | (TakenUp::ByAnother, true) => Some(Unsettled::Flush),
        (TakenUp::ByAnother, false) => Some(Unsettled::Leave),
    }
}

impl SpaceDaemon {
    /// Take up the lease of each workspace that an earlier run of the daemon held, and return what
    /// it could not finish for them.
    ///
    /// A failure stays with its workspace: its edits are kept, and the next flush finds the same
    /// cause again.
    pub(super) async fn take_up_workspaces(
        &self,
        attached: &mut AttachedSpace,
    ) -> Vec<(WorkspaceName, Unsettled)> {
        let key = self.member_signer.public_key();
        let mut waiting: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        waiting.retain(|workspace| {
            let is_permitted = attached.grant.allows_workspace_write(workspace);
            let held = attached.leases.get(workspace).map(|active| &active.held);
            is_permitted && held.is_some_and(|held| !held.is_signed_by(key))
        });
        let mut unsettled = Vec::new();
        for workspace in waiting {
            match self.take_up_workspace(attached, &workspace).await {
                Ok(left) => unsettled.extend(left.map(|left| (workspace, left))),
                Err(err) => attached.note_unsettled(&workspace, &err),
            }
        }
        unsettled
    }

    async fn take_up_workspace(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<Option<Unsettled>> {
        let taken_up = self.take_up_lease(attached, workspace).await?;
        let has_edits = attached.local.store().edits()?.is_unflushed(workspace);
        let left = after_restart(taken_up, has_edits);
        if left.is_none() {
            info!(%workspace, "going on with the workspace and its local edits");
            let carry = Arc::clone(&attached.active_lease(workspace)?.carry);
            attached.vfs.carry_chunks(workspace, carry);
        }
        // Programs may only write to a workspace whose edits this host can commit.
        attached.active_lease_mut(workspace)?.is_superseded = taken_up == TakenUp::ByAnother;
        Ok(left)
    }

    /// Finish what [`SpaceDaemon::take_up_workspaces`] has left.
    pub(super) async fn settle_workspace(&self, workspace: &WorkspaceName, left: Unsettled) {
        let settled = match left {
            Unsettled::Flush => self.flush_workspace(workspace).await.map(drop),
            Unsettled::Leave => self.leave_workspace(workspace).await,
        };
        match settled {
            Ok(()) | Err(SpaceError::LeaseFenced { .. }) => {}
            Err(err) => {
                if let Ok(mut attached) = self.lock_attached().await {
                    attached.note_unsettled(workspace, &err);
                }
            }
        }
    }

    async fn leave_workspace(&self, workspace: &WorkspaceName) -> Result<()> {
        // A flush in the background may have found it before.
        let mut turn = self.flushes.turn(workspace).await;
        if self.lock_attached().await?.active_lease(workspace).is_err() {
            return Ok(());
        }
        if self.has_late_edits(workspace).await? {
            // The flush meets the lease of the other host, and fences the workspace.
            let flush = Box::pin(self.flush_by_turn(&mut turn.progress, workspace));
            return flush.await.map(drop);
        }
        self.keep_before_leaving(workspace).await?;
        info!(%workspace, "another host has taken the workspace, which had no edits here");
        self.lock_attached().await?.forget_workspace(workspace)?;
        self.end_given_up(workspace).await;
        Ok(())
    }

    /// Take the files of a local copy away from programs, whose last edits may be among them.
    /// Returns whether there are edits now that the bucket lacks.
    async fn has_late_edits(&self, workspace: &WorkspaceName) -> Result<bool> {
        let epoch = {
            let attached = self.lock_attached().await?;
            attached.active_lease(workspace)?.held.lease().epoch
        };
        self.take_from_copy(workspace, epoch).await?;
        let attached = self.lock_attached().await?;
        Ok(attached.local.store().edits()?.is_unflushed(workspace))
    }

    /// Show the trees of new holders that could not be loaded before.
    pub(super) async fn adopt_winners(&self, attached: &mut AttachedSpace) {
        let fenced = attached.fenced.iter().filter(|(_, fence)| !fence.adopted);
        let unfinished: Vec<WorkspaceName> = fenced.map(|(name, _)| name.clone()).collect();
        for workspace in unfinished {
            self.adopt_winner(attached, &workspace).await;
        }
    }

    /// Hold the lease of `workspace` under the key of this run, unless another host has taken the
    /// workspace, or only a flush can do that.
    pub(super) async fn take_up_lease(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<TakenUp> {
        let mut attempts = AccessAttempts::default();
        loop {
            match self.try_take_up_lease(attached, workspace).await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                done => return done,
            }
        }
    }

    async fn try_take_up_lease(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<TakenUp> {
        let asked = self.options.clock.moment();
        let held = &attached.active_lease(workspace)?.held;
        let current = attached
            .lease_manager(&attached.subkeys)
            .current(held)
            .await?;
        let own = match current {
            CurrentLease::Taken(_) => return Ok(TakenUp::ByAnother),
            CurrentLease::OwnRefused(own) => {
                self.go_on_from(attached, workspace, own).await?;
                return Ok(TakenUp::NeedsFlush);
            }
            CurrentLease::Own(own) => own,
        };
        let is_ours = own.lease().signer_public_key == *self.member_signer.public_key();
        if is_ours && own.lease().holder.is_some() {
            self.go_on_from(attached, workspace, own).await?;
        } else {
            self.reattach(attached, workspace, &own).await?;
        }
        attached.note_checked(workspace, asked);
        Ok(TakenUp::Held)
    }

    /// Replace `own`, which this host has stored under a key that is gone or to release the
    /// workspace, by a lease that holds it again.
    ///
    /// `own` kept the snapshot, so the local tree and the carry set still apply.
    pub(super) async fn reattach(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        own: &AcceptedLease,
    ) -> Result<()> {
        let signer = &self.member_signer;
        let next_epoch = own.lease().epoch.saturating_add(1);
        let active = attached.active_lease_mut(workspace)?;
        active.held.note(next_epoch, signer.public_key());
        attached.save(|_| Ok(()))?;
        crash_point();
        let now = self.options.clock.now_unix();
        let (grant, holder) = (Some(attached.grant.clone()), attached.host_endpoint);
        let again = attached
            .lease_manager(attached.current_subkeys(now)?)
            .reattach(signer, grant, own, holder)
            .await?;
        crash_point();
        assert_eq!(again.lease().epoch, next_epoch);
        // Until a flush is confirmed, a repair starts from the snapshot that was confirmed last.
        if again.lease().root_snapshot == attached.active_lease(workspace)?.confirmed {
            attached.lease_manager(&attached.subkeys).save_mark(&again);
        }
        self.go_on_from(attached, workspace, again).await
    }

    /// Give way to the host that holds `winning`, which a heartbeat has found.
    ///
    /// Nothing is edited here any more before the edits are captured. If there are none, the
    /// workspace has nothing to put in quarantine. If this fails, the next heartbeat goes on.
    pub(super) async fn give_way(
        &self,
        workspace: &WorkspaceName,
        winning: &AcceptedLease,
    ) -> Result<()> {
        let winning_epoch = winning.lease().epoch;
        if !self.make_read_only(workspace, winning_epoch).await? {
            return Ok(());
        }
        // A flush that is under way often meets the lease of the other host itself.
        let mut turn = self.flushes.turn(workspace).await;
        let has_edits = {
            let attached = self.lock_attached().await?;
            if !attached.is_taken_by(workspace, winning_epoch) {
                return Ok(());
            }
            attached.local.store().edits()?.is_unflushed(workspace)
        };
        if has_edits {
            // The flush meets the lease of the other host, and fences the workspace.
            let flush = Box::pin(self.flush_by_turn(&mut turn.progress, workspace));
            return match flush.await {
                Err(SpaceError::LeaseFenced { .. }) => Ok(()),
                other => other.map(drop),
            };
        }
        self.keep_before_leaving(workspace).await?;
        let mut attached = self.lock_attached().await?;
        if !attached.is_taken_by(workspace, winning_epoch) {
            return Ok(());
        }
        attached.leave_to(workspace, winning_epoch)?;
        crash_point();
        drop(attached);
        // What the store has noted of the files goes once the tree of the other host is shown.
        self.end_given_up(workspace).await;
        let mut attached = self.lock_attached().await?;
        self.adopt_winner(&mut attached, workspace).await;
        self.publish_peer_presence(&mut attached).await;
        info!(%workspace, "another host has taken the workspace, which had no edits here");
        Ok(())
    }

    /// Let nobody edit a workspace that another host has taken with `winning_epoch`, once the
    /// kernel has sent what programs have written. This holds until it is attached again.
    ///
    /// It needs no turn, so a long flush does not hold it up. Returns `false` if the workspace is
    /// no longer held by the lease that was taken.
    async fn make_read_only(&self, workspace: &WorkspaceName, winning_epoch: u64) -> Result<bool> {
        let (mounted_at, is_superseded, epoch) = {
            let attached = self.lock_attached().await?;
            if !attached.is_taken_by(workspace, winning_epoch) {
                return Ok(false);
            }
            let active = attached.active_lease(workspace)?;
            let epoch = active.held.lease().epoch;
            (attached.mounted_at(), active.is_superseded, epoch)
        };
        // Also if this was known before: a daemon that has just begun finds that out first.
        self.take_from_copy(workspace, epoch).await?;
        if is_superseded {
            self.lock_attached().await?.vfs.fence_workspace(workspace);
            return Ok(true);
        }
        // A paused workspace was written back before, and accepts nothing now.
        if !self.leases.is_paused(workspace) {
            self.leases.let_write_back(workspace);
            if let Some(mountpoint) = mounted_at {
                self.try_write_back(&mountpoint).await?;
            }
        }
        let mut attached = self.lock_attached().await?;
        if !attached.is_taken_by(workspace, winning_epoch) {
            return Ok(false);
        }
        attached.vfs.fence_workspace(workspace);
        attached.active_lease_mut(workspace)?.is_superseded = true;
        attached.sync_watch();
        Ok(true)
    }

    /// Give way to `winning`, once everything edited here is safe in quarantine.
    ///
    /// Ends with `LeaseFenced`, or asks for another attempt. Until the quarantine is noted, the
    /// workspace stays in the lease list with its edits.
    pub(super) async fn quarantine_and_leave(
        &self,
        job: &FlushJob,
        winning: &AcceptedLease,
        progress: &mut UploadProgress,
    ) -> Result<FlushAttempt> {
        let changed = || FlushAttempt::Repeat("the lease or the grant has changed".into());
        let workspace = &job.workspace;
        let winning_epoch = winning.lease().epoch;
        if !self.make_read_only(workspace, winning_epoch).await? {
            return Ok(changed());
        }
        let Some(mut begun) = self.begin_snapshot(job, progress).await? else {
            return Ok(changed());
        };
        // The new holder need not keep what the last snapshot of this host contains.
        begun.snapshot.files.uploads_all = true;
        // Nothing of this host is in a contribution that it has not taken over.
        if begun.snapshot.linked.source == LinkedSource::Previous {
            begun.snapshot.linked.source = LinkedSource::Nowhere;
        }
        let Begun {
            start,
            capture,
            snapshot,
        } = begun;
        let uploaded = store_snapshot(&snapshot, capture, progress).await?.snapshot;
        let uploaded = uploaded.ok_or_else(|| SpaceError::Validation {
            reason: "a quarantine needs a snapshot of its own".into(),
        })?;
        // Nobody can edit it, but a new grant may come with patterns by which it has more files.
        if job.vfs.is_edited_since_capture(workspace)? {
            return Ok(changed());
        }
        crash_point();
        let record = match self.store_quarantine(job, winning, &uploaded, &start).await {
            Ok(record) => record,
            Err(err @ (SpaceError::FlushIncomplete { .. } | SpaceError::AccessChanged)) => {
                progress.forget();
                return Ok(FlushAttempt::Repeat(err.to_string()));
            }
            Err(err) => return Err(err),
        };
        self.keep_before_quarantine(job, &uploaded).await?;
        crash_point();
        let winner = self
            .load_tree(job.store.as_ref(), &job.authority(), winning)
            .await;
        let mut attached = self.lock_attached().await?;
        let is_same = attached.active_lease(workspace)?.held.accepted() == job.held.accepted();
        if !is_same || job.vfs.is_edited_since_capture(workspace)? {
            return Ok(changed());
        }
        attached.quarantine(
            workspace,
            (record.fenced_epoch, record.winning_epoch),
            winner,
        )?;
        crash_point();
        progress.forget();
        self.publish_peer_presence(&mut attached).await;
        drop(attached);
        self.end_worktree_of(workspace).await;
        Err(SpaceError::LeaseFenced {
            workspace: workspace.to_string(),
            local_epoch: record.fenced_epoch,
            remote_epoch: record.winning_epoch,
        })
    }

    /// Store and confirm the record that keeps the uploaded snapshot.
    async fn store_quarantine(
        &self,
        job: &FlushJob,
        winning: &AcceptedLease,
        uploaded: &UploadedSnapshot,
        start: &FlushStart,
    ) -> Result<QuarantineRecord> {
        let (signer, grant) = (&self.member_signer, Some(job.grant.clone()));
        let (held, manager) = (job.held.lease(), job.lease_manager());
        let record = manager
            .publish_quarantine(signer, grant, held, winning, uploaded.digest, start)
            .await?;
        crash_point();
        let (time, objects) = (record.created_at, &uploaded.objects);
        manager.confirm(start, time, objects).await?;
        let attached = self.lock_attached().await?;
        self.check_same_access(&attached)?;
        Ok(record)
    }

    /// Keep the content of files that go on here: host-local scratch of the workspace, which moves
    /// to the quarantine directory with its tree, and files elsewhere.
    async fn keep_before_quarantine(
        &self,
        job: &FlushJob,
        uploaded: &UploadedSnapshot,
    ) -> Result<()> {
        let leaving = job.vfs.stop_carrying(&job.workspace, &job.carry, None);
        let unnamed = leaving.difference(&uploaded.chunks).copied().collect();
        let keeper = self.lock_attached().await?.keeper(&job.workspace);
        keeper.keep(unnamed).await?;
        keeper.keep_elsewhere(leaving).await
    }

    /// Show the tree of the host that has taken `workspace`, read-only, if that failed before. A
    /// failure is kept in the status, and the next attach tries again.
    async fn adopt_winner(&self, attached: &mut AttachedSpace, workspace: &WorkspaceName) {
        match attached.still_ends(workspace) {
            Ok(false) => {}
            Ok(true) => return,
            Err(err) => return warn!(%workspace, error = %err, "{}", NOT_SHOWN),
        }
        let manager = attached.lease_manager(&attached.subkeys);
        let tree = match manager.fetch(workspace).await {
            Ok(Some(winning)) => {
                let authority = attached.authority(&attached.subkeys);
                let store = attached.store.as_ref();
                self.load_tree(store, &authority, &winning).await
            }
            Ok(None) => Err(SpaceError::NotFound {
                key: format!("lease of workspace '{workspace}'"),
            }),
            Err(err) => Err(err),
        };
        let shown = tree.and_then(|tree| attached.show_winner(workspace, tree));
        if let Err(err) = shown {
            warn!(%workspace, error = %err, "{}", NOT_SHOWN);
            if let Some(fence) = attached.fenced.get_mut(workspace) {
                fence.last_error = Some(error_text(&err));
            }
        }
        crash_point();
    }

    async fn load_tree(
        &self,
        store: &dyn ObjectStore,
        authority: &RecordAuthority<'_>,
        lease: &AcceptedLease,
    ) -> Result<Staged> {
        // What a newer host has stored is not shown here.
        self.format.check(store, authority.root_public_key).await?;
        let source = SnapshotSource::with_peers(&self.mesh, &self.content, store).await;
        let loaded = load_snapshot(&source, authority, lease).await;
        loaded.map(|loaded| loaded.tree)
    }
}

impl AttachedSpace {
    /// Whether this host still holds `workspace` by the lease that `winning_epoch` has replaced.
    fn is_taken_by(&self, workspace: &WorkspaceName, winning_epoch: u64) -> bool {
        let active = self.leases.get(workspace);
        active.is_some_and(|active| active.held.lease().epoch < winning_epoch)
    }

    /// Whether a local copy has files of `workspace` that the store notes in the tree there. If
    /// that of the other host took its place, nothing would say any more which are stored.
    fn still_ends(&self, workspace: &WorkspaceName) -> Result<bool> {
        let tree = DiskTree::Workspace(workspace.clone());
        let is_noted = self.vfs.disk_trees()?.contains_key(&tree);
        Ok(is_noted && self.vfs.quarantined_at(&tree)?.is_none())
    }

    fn note_unsettled(&mut self, workspace: &WorkspaceName, err: &SpaceError) {
        warn!(%workspace, error = %err, "the workspace keeps its edits, but is not settled");
        if let Some(active) = self.leases.get_mut(workspace) {
            active.last_error = Some(error_text(err));
        }
    }

    /// Take a workspace off the lease list. Its tree stays as it is, read-only, until it is
    /// attached again.
    pub(super) fn forget_workspace(&mut self, workspace: &WorkspaceName) -> Result<()> {
        self.vfs.release_workspace_lease(workspace);
        // Removing ActiveLease drops and zeroizes its memory-only commit-signing key.
        if let Some(active) = self.leases.remove(workspace) {
            self.vfs.stop_carrying(workspace, &active.carry, None);
        }
        self.give_up_host_files(workspace);
        self.save(|tx| {
            put_carry(tx, workspace, &BTreeSet::new())?;
            tx.update_edits(|edits| edits.forget(workspace))
        })
    }

    /// Delete what the workspace has outside the mount. This waits for nothing.
    pub(super) fn give_up_host_files(&self, workspace: &WorkspaceName) {
        let space_id = self.config.space_id;
        self.host_files.give_up(space_id, Some(workspace));
    }

    /// Note that another host has taken `workspace` with `winning_epoch`, whose edits here are all
    /// in the bucket. Its tree stays, read-only, until that of the other host is shown.
    fn leave_to(&mut self, workspace: &WorkspaceName, winning_epoch: u64) -> Result<()> {
        let active = self.leases.remove(workspace);
        let active = active.ok_or_else(|| not_listed(workspace))?;
        let fenced_epoch = active.held.lease().epoch;
        assert!(active.is_superseded && fenced_epoch < winning_epoch);
        let fence = Fence {
            fenced_epoch,
            winning_epoch,
            adopted: false,
            last_flush_at: active.last_flush_at,
            last_error: None,
        };
        self.fenced.insert(workspace.clone(), fence);
        let saved = self.save(|tx| {
            put_carry(tx, workspace, &BTreeSet::new())?;
            tx.update_edits(|edits| edits.forget(workspace))
        });
        if saved.is_err() {
            self.fenced.remove(workspace);
            self.leases.insert(workspace.clone(), active);
        } else {
            self.vfs.stop_carrying(workspace, &active.carry, None);
            self.give_up_host_files(workspace);
        }
        saved
    }

    /// Move the tree of `workspace`, whose edits are stored in quarantine, out of the way of
    /// `winner`, and note that. From then on it is never captured again. `epochs` are the one
    /// that this host held and the one that took the workspace.
    fn quarantine(
        &mut self,
        workspace: &WorkspaceName,
        epochs: (u64, u64),
        winner: Result<Staged>,
    ) -> Result<()> {
        assert!(epochs.0 < epochs.1);
        let active = self.leases.remove(workspace);
        let error = winner.as_ref().err().map(error_text);
        if let Some(error) = &error {
            warn!(%workspace, error, "{}", NOT_SHOWN);
        }
        let fence = Fence {
            fenced_epoch: epochs.0,
            winning_epoch: epochs.1,
            adopted: winner.is_ok(),
            last_flush_at: active.as_ref().and_then(|active| active.last_flush_at),
            last_error: error,
        };
        self.fenced.insert(workspace.clone(), fence);
        let name = QuarantineName {
            workspace: workspace.clone(),
            epoch: epochs.0,
        };
        let name = name.to_string();
        let moved = self.record().and_then(|record| {
            self.vfs
                .quarantine_workspace(workspace, &name, winner.ok(), |tx| {
                    put_carry(tx, workspace, &BTreeSet::new())?;
                    tx.update_edits(|edits| {
                        let is_forgotten = edits.forget(workspace);
                        // Only this host can show them, so the store has to be kept.
                        let area = EditMark::Area(UnpublishedArea::Quarantine);
                        edits.mark(&area) || is_forgotten
                    })?;
                    record.put(tx)
                })
        });
        if moved.is_err() {
            self.fenced.remove(workspace);
            self.leases
                .extend(active.map(|active| (workspace.clone(), active)));
        } else {
            self.give_up_host_files(workspace);
        }
        self.sync_watch();
        moved
    }

    /// Show the tree of the new holder of a workspace that has not been shown since it was fenced.
    fn show_winner(&mut self, workspace: &WorkspaceName, tree: Staged) -> Result<()> {
        let fence = self.fenced.get_mut(workspace);
        let fence = fence.ok_or_else(|| SpaceError::NotFound {
            key: format!("fenced workspace '{workspace}'"),
        })?;
        let before = std::mem::replace(&mut fence.adopted, true);
        assert!(!before);
        let shown = self.record().and_then(|record| {
            self.vfs
                .show_workspace(tree, workspace, |tx| record.put(tx))
        });
        if let Some(fence) = self.fenced.get_mut(workspace) {
            fence.adopted = shown.is_ok();
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_workspace_with_edits_is_quarantined() {
        use TakenUp::{ByAnother, Held, NeedsFlush};
        for has_edits in [false, true] {
            assert_eq!(after_restart(Held, has_edits), None);
            assert_eq!(after_restart(NeedsFlush, has_edits), Some(Unsettled::Flush));
        }
        assert_eq!(after_restart(ByAnother, true), Some(Unsettled::Flush));
        assert_eq!(after_restart(ByAnother, false), Some(Unsettled::Leave));
    }
}

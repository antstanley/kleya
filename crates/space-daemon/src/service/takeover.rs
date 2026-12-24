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
    keep::Leaving,
    state::{not_listed, AttachedSpace},
    Capture, FlushAttempt, SpaceDaemon,
};
use crate::snapshot_sync::load_snapshot;
use space_core::{
    authority::AcceptedLease,
    crypto::AttachSubkeys,
    leases::CurrentLease,
    model::{UnpublishedArea, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{crash_point, storage::EditMark, Staged};
use std::collections::BTreeSet;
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

/// What to do with a workspace that an earlier run held, by who stored its lease last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterRestart {
    /// Hold it again. Its tree and edits are current.
    GoOn,
    /// Another host has it, and edits here are in no snapshot.
    Quarantine,
    /// Another host has it, and nothing here is missing from the bucket.
    Leave,
}

const fn after_restart(is_taken: bool, has_edits: bool) -> AfterRestart {
    match (is_taken, has_edits) {
        (false, _) => AfterRestart::GoOn,
        (true, true) => AfterRestart::Quarantine,
        (true, false) => AfterRestart::Leave,
    }
}

impl SpaceDaemon {
    /// Finish for each workspace what an earlier run of the daemon could not.
    ///
    /// A failure stays with its workspace: its edits are kept, and the next flush finds the same
    /// cause again.
    pub(super) async fn settle_workspaces(&self, attached: &mut AttachedSpace) {
        let key = self.member_signer.public_key();
        let mut waiting: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        waiting.retain(|workspace| {
            let is_permitted = attached.grant.allows_workspace_write(workspace);
            let held = attached.leases.get(workspace).map(|active| &active.held);
            is_permitted && held.is_some_and(|held| !held.is_signed_by(key))
        });
        for workspace in waiting {
            let settled = self.settle_workspace(attached, &workspace).await;
            if let Err(err) = settled {
                warn!(%workspace, error = %err, "the workspace keeps its edits, but is not settled");
                if let Some(active) = attached.leases.get_mut(&workspace) {
                    active.last_error = Some(error_text(&err));
                }
            }
        }
        let fenced = attached.fenced.iter().filter(|(_, fence)| !fence.adopted);
        let unfinished: Vec<WorkspaceName> = fenced.map(|(name, _)| name.clone()).collect();
        for workspace in unfinished {
            self.adopt_winner(attached, &workspace).await;
        }
    }

    async fn settle_workspace(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<()> {
        let taken_up = self.take_up_lease(attached, workspace).await?;
        if taken_up == TakenUp::NeedsFlush {
            info!(%workspace, "storing the workspace anew, as its last snapshot came too late");
            return self
                .flush_workspace_locked(attached, workspace)
                .await
                .map(drop);
        }
        let is_taken = taken_up == TakenUp::ByAnother;
        let has_edits = attached.local.store().edits()?.is_unflushed(workspace);
        match after_restart(is_taken, has_edits) {
            AfterRestart::GoOn => {
                info!(%workspace, "going on with the workspace and its local edits");
                Ok(())
            }
            AfterRestart::Quarantine => {
                match self.flush_workspace_locked(attached, workspace).await {
                    Err(SpaceError::LeaseFenced { .. }) => Ok(()),
                    other => other.map(drop),
                }
            }
            AfterRestart::Leave => {
                self.keep_content(attached, workspace, Leaving::Workspace)
                    .await?;
                info!(%workspace, "another host has taken the workspace, which had no edits here");
                attached.forget_workspace(workspace)
            }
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
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        winning: &AcceptedLease,
    ) -> Result<()> {
        self.make_read_only(attached, workspace).await?;
        if attached.local.store().edits()?.is_unflushed(workspace) {
            // The flush meets the lease of the other host, and fences the workspace.
            return match self.flush_workspace_locked(attached, workspace).await {
                Err(SpaceError::LeaseFenced { .. }) => Ok(()),
                other => other.map(drop),
            };
        }
        self.keep_content(attached, workspace, Leaving::Workspace)
            .await?;
        crash_point();
        attached.leave_to(workspace, winning.lease().epoch)?;
        crash_point();
        self.adopt_winner(attached, workspace).await;
        self.publish_peer_presence(attached).await;
        info!(%workspace, "another host has taken the workspace, which had no edits here");
        Ok(())
    }

    /// Let nobody edit a workspace that another host has taken, once the kernel has sent what
    /// programs have written. This holds until it is attached again.
    async fn make_read_only(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<()> {
        if attached.active_lease(workspace)?.is_superseded {
            return Ok(());
        }
        // A paused workspace was written back before, and accepts nothing now.
        if !self.leases.is_paused(workspace) {
            self.leases.let_write_back(workspace);
            if let Some(mountpoint) = attached
                .mountpoint
                .as_ref()
                .filter(|_| attached.nfs.is_some())
            {
                self.try_write_back(mountpoint).await?;
            }
        }
        attached.vfs.fence_workspace(workspace);
        attached.active_lease_mut(workspace)?.is_superseded = true;
        attached.sync_watch();
        Ok(())
    }

    /// Give way to `winning`, once everything edited here is safe in quarantine.
    ///
    /// Ends with `LeaseFenced`, or asks for another attempt. Until the quarantine is noted, the
    /// workspace stays in the lease list with its edits.
    pub(super) async fn fence(
        &self,
        attached: &mut AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
        winning: &AcceptedLease,
        mut capture: Capture,
    ) -> Result<FlushAttempt> {
        self.make_read_only(attached, workspace).await?;
        if attached.vfs.is_edited_since_capture(workspace)? {
            capture = self.capture(attached, subkeys, workspace).await?;
        }
        assert!(!attached.vfs.is_edited_since_capture(workspace)?);
        crash_point();
        let (signer, grant) = (&self.member_signer, Some(attached.grant.clone()));
        let held = attached.active_lease(workspace)?.held.lease();
        let (start, uploaded) = (&capture.start, &capture.snapshot);
        let manager = attached.lease_manager(subkeys);
        let record = manager
            .publish_quarantine(signer, grant, held, winning, uploaded.digest, start)
            .await?;
        crash_point();
        let confirmed = manager.confirm(start, record.created_at, &uploaded.objects);
        let confirmed = confirmed
            .await
            .and_then(|()| self.check_same_access(attached));
        if let Err(err) = confirmed {
            return Ok(FlushAttempt::Repeat(err.to_string()));
        }
        let named = uploaded.bundle.chunk_digests();
        for leaving in [Leaving::Snapshot(&named), Leaving::Workspace] {
            self.keep_content(attached, workspace, leaving).await?;
        }
        crash_point();
        let (epoch, by) = (record.fenced_epoch, record.winning_epoch);
        let winner = self.load_tree(attached, winning).await;
        attached.quarantine(workspace, (epoch, by), winner)?;
        crash_point();
        self.publish_peer_presence(attached).await;
        Err(SpaceError::LeaseFenced {
            workspace: workspace.to_string(),
            local_epoch: record.fenced_epoch,
            remote_epoch: record.winning_epoch,
        })
    }

    /// Show the tree of the host that has taken `workspace`, read-only, if that failed before. A
    /// failure is kept in the status, and the next attach tries again.
    async fn adopt_winner(&self, attached: &mut AttachedSpace, workspace: &WorkspaceName) {
        let manager = attached.lease_manager(&attached.subkeys);
        let tree = match manager.fetch(workspace).await {
            Ok(Some(winning)) => self.load_tree(attached, &winning).await,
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

    async fn load_tree(&self, attached: &AttachedSpace, lease: &AcceptedLease) -> Result<Staged> {
        let (store, authority) = (
            attached.store.as_ref(),
            attached.authority(&attached.subkeys),
        );
        let loaded = load_snapshot(&self.mesh, store, &authority, lease).await;
        loaded.map(|loaded| loaded.tree)
    }
}

impl AttachedSpace {
    /// Take a workspace off the lease list. Its tree stays as it is, read-only, until it is
    /// attached again.
    pub(super) fn forget_workspace(&mut self, workspace: &WorkspaceName) -> Result<()> {
        self.vfs.release_workspace_lease(workspace);
        // Removing ActiveLease drops and zeroizes its memory-only commit-signing key.
        self.leases.remove(workspace);
        self.save(|tx| {
            put_carry(tx, workspace, &BTreeSet::new())?;
            tx.update_edits(|edits| edits.forget(workspace))
        })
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
        let name = format!("{workspace}@epoch-{}", epochs.0);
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
        assert_eq!(after_restart(false, false), AfterRestart::GoOn);
        assert_eq!(after_restart(false, true), AfterRestart::GoOn);
        assert_eq!(after_restart(true, true), AfterRestart::Quarantine);
        assert_eq!(after_restart(true, false), AfterRestart::Leave);
    }
}

//! Taking on a grant that permits fewer workspaces than the one that it replaces.
//!
//! Only the old grant lets this host store the edits of the workspaces that are left out. So they
//! become read-only and are flushed before the new one takes effect.

use super::{
    state::{AttachedSpace, SpaceState},
    SpaceDaemon,
};
use crate::{contributions::Unrestored, limits::LEFT_OUT_FLUSH_TIMEOUT, local_store::LocalStore};
use space_core::{
    model::{SpaceGrant, WorkspaceName},
    Result,
};
use std::collections::BTreeSet;
use tokio::time::timeout;
use tracing::{info, warn};

impl AttachedSpace {
    /// Held workspaces that the current grant permits and `grant` does not.
    fn left_out(&self, grant: &SpaceGrant) -> BTreeSet<WorkspaceName> {
        let is_left_out = |workspace: &&WorkspaceName| {
            self.grant.allows_workspace_write(workspace) && !grant.allows_workspace_write(workspace)
        };
        self.leases.keys().filter(is_left_out).cloned().collect()
    }

    /// Held workspaces that the grant does not permit and that have nothing to be stored.
    pub(super) fn left_out_and_stored(&self) -> Result<Vec<WorkspaceName>> {
        let held = self.leases.keys();
        let left_out = held.filter(|workspace| !self.grant.allows_workspace_write(workspace));
        let mut stored = Vec::new();
        for workspace in left_out {
            if is_stored(&self.local, workspace)? {
                stored.push(workspace.clone());
            }
        }
        Ok(stored)
    }
}

/// Whether the confirmed snapshot of a workspace has its files, index and operations.
pub(super) fn is_stored(local: &LocalStore, workspace: &WorkspaceName) -> Result<bool> {
    let store = local.store();
    let edits = store.edits()?;
    if edits.is_unflushed(workspace) {
        return Ok(false);
    }
    // What this host has not taken over is in every snapshot as the last holder stored it.
    let is_kept = Unrestored::read(store, workspace)? == Some(Unrestored::All);
    Ok(is_kept || !edits.lacks_contribution(workspace))
}

impl SpaceDaemon {
    /// Make the held workspaces that `grant` leaves out read-only and store their edits, as long
    /// as the current grant permits that. The caller then has `grant` take effect.
    ///
    /// If this or what follows fails, [`SpaceDaemon::go_on_with_grant`] takes it back. An edit
    /// that cannot be stored in time stays in the local store, and the status of its workspace
    /// says so.
    pub(super) async fn store_left_out(&self, grant: &SpaceGrant) -> Result<()> {
        let now = self.options.clock.now_unix();
        let (left_out, loses_shared, mounted_at) = match &mut self.state.lock().await.space {
            SpaceState::Attached(attached) if attached.grant_end(now).is_none() => {
                attached.next_grant = Some(grant.clone());
                let loses_shared = attached.writes_shared() && !grant.allows_shared_write();
                (
                    attached.left_out(grant),
                    loses_shared,
                    attached.mounted_at(),
                )
            }
            _ => return Ok(()),
        };
        if left_out.is_empty() && !loses_shared {
            return Ok(());
        }
        // Later the kernel would have it refused, and drop it.
        if let Some(mountpoint) = mounted_at {
            self.try_write_back(&mountpoint).await?;
        }
        if let Ok(attached) = self.lock_attached().await {
            for workspace in &left_out {
                attached.vfs.release_workspace_lease(workspace);
            }
        }
        let stored = async {
            if loses_shared {
                // What is changed after this goes with a workspace, or stays on this host.
                if let Err(err) = self.publish_all_shared().await {
                    warn!(error = %err, "not all shared data is stored before the new grant");
                }
            }
            self.flush_each(&left_out).await;
        };
        if timeout(LEFT_OUT_FLUSH_TIMEOUT, stored).await.is_err() {
            warn!("the new grant takes effect before every edit of the old one is stored");
        }
        Ok(())
    }

    /// Let programs edit what the grant in effect permits, after another one was not taken on.
    pub(super) async fn go_on_with_grant(&self) {
        let Ok(mut attached) = self.lock_attached().await else {
            return;
        };
        attached.next_grant = None;
        if let Err(err) = self.apply_grant_to_leases(&mut attached) {
            warn!(error = %err, "a workspace stays read-only until it is attached again");
        }
    }

    async fn flush_each(&self, left_out: &BTreeSet<WorkspaceName>) {
        for workspace in left_out {
            let stored = match Box::pin(self.flush_workspace(workspace)).await {
                Ok(_) => self.check_contributed(workspace, true).await,
                Err(err) => Err(err),
            };
            // It may have been released, or given up to another host.
            let attached = self.lock_attached().await;
            if attached.is_ok_and(|attached| !attached.leases.contains_key(workspace)) {
                continue;
            }
            match stored {
                Ok(()) => {
                    info!(%workspace, "the new grant does not permit it; its edits are stored");
                }
                Err(err) => warn!(
                    %workspace,
                    error = %err,
                    "the new grant does not permit it; not everything of it is stored"
                ),
            }
        }
    }

    /// Give up, at a teardown, each held workspace that the grant does not permit and that has
    /// nothing to be stored. Without a grant for it, its stored lease goes on naming this host.
    pub(super) async fn leave_left_out(&self) -> Result<()> {
        let done = self.lock_attached().await?.left_out_and_stored()?;
        for workspace in &done {
            // A heartbeat may give it up to another host at the same time.
            let _turn = self.flushes.turn(workspace).await;
            if self.lock_attached().await?.active_lease(workspace).is_err() {
                continue;
            }
            self.keep_before_leaving(workspace).await?;
            self.lock_attached().await?.forget_workspace(workspace)?;
            warn!(%workspace, "the grant does not permit releasing it; a takeover can attach it");
        }
        Ok(())
    }
}

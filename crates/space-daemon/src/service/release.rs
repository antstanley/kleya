//! Releasing a workspace, so that any host can attach it.

use super::{access::AccessAttempts, state::AttachedSpace, turns::FlushTurn, SpaceDaemon};
use space_core::{
    model::{Blake3Digest, SpaceIpcResponse, WorkspaceName},
    Result,
};
use space_nfs::crash_point;

impl SpaceDaemon {
    /// Flush and release a workspace. No edit is accepted meanwhile, because nobody would store
    /// it. If this fails, the workspace can be edited again.
    pub(super) async fn handle_ws_release(
        &self,
        workspace: WorkspaceName,
    ) -> Result<SpaceIpcResponse> {
        let mut turn = self.flushes.turn(&workspace).await;
        let releasing = self.flushes.begin_release(&workspace);
        let released = self.release_by_turn(&mut turn, &workspace).await;
        drop(releasing);
        let attached = self.lock_attached().await;
        if let Err(err) = released {
            if let Ok(attached) = attached {
                attached.let_edit(&workspace)?;
            }
            return Err(err);
        }
        self.publish_peer_presence(&mut *attached?).await;
        Ok(SpaceIpcResponse::Ok)
    }

    async fn release_by_turn(&self, turn: &mut FlushTurn, workspace: &WorkspaceName) -> Result<()> {
        let (mounted_at, copy) = {
            let attached = self.lock_attached().await?;
            attached.active_lease(workspace)?;
            (attached.mounted_at(), attached.live_copy().cloned())
        };
        if let Some(copy) = copy {
            return Box::pin(self.release_copied(&copy, workspace, &mut turn.progress)).await;
        }
        self.write_back_mounted(mounted_at.as_deref()).await?;
        // The next attach replaces the tree, so no edit may be made that the flush has missed.
        self.lock_attached()
            .await?
            .vfs
            .release_workspace_lease(workspace);
        let snapshot = Box::pin(self.flush_by_turn(&mut turn.progress, workspace)).await?;
        self.check_contributed(workspace, true).await?;
        self.release_flushed(workspace, snapshot).await
    }

    /// Release a workspace whose current tree is stored as `final_snapshot`.
    pub(super) async fn release_flushed(
        &self,
        workspace: &WorkspaceName,
        final_snapshot: Blake3Digest,
    ) -> Result<()> {
        self.keep_before_leaving(workspace).await?;
        let mut attached = self.lock_attached().await?;
        self.release_lease(&mut attached, workspace, final_snapshot)
            .await
    }

    /// Keep the content of files elsewhere that only the snapshots of `workspace` keep in the
    /// bucket. This host is about to give it up.
    pub(super) async fn keep_before_leaving(&self, workspace: &WorkspaceName) -> Result<()> {
        let (keeper, leaving) = {
            let attached = self.lock_attached().await?;
            let carry = &attached.active_lease(workspace)?.carry;
            let leaving = attached.vfs.stop_carrying(workspace, carry, None);
            (attached.keeper(workspace), leaving)
        };
        keeper.keep_elsewhere(leaving).await?;
        crash_point();
        Ok(())
    }

    /// Store the release of a workspace, and take it off the lease list.
    pub(super) async fn release_lease(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        final_snapshot: Blake3Digest,
    ) -> Result<()> {
        let (mut attempts, signer) = (AccessAttempts::default(), &self.member_signer);
        loop {
            let now = self.options.clock.now_unix();
            let manager = attached.lease_manager(attached.current_subkeys(now)?);
            let (grant, holder) = (Some(attached.grant.clone()), attached.host_endpoint);
            let released = manager.release(signer, grant, workspace, holder, final_snapshot);
            match released.await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                Err(err) => return Err(err),
                Ok(_) => break,
            }
        }
        crash_point();
        attached.forget_workspace(workspace)?;
        crash_point();
        Ok(())
    }
}

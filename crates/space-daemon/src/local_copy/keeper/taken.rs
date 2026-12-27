//! A workspace of the copy that another host has taken.

use super::{io_error, Engine, LocalCopy};
use crate::local_copy::{
    end::{end_worktree, kept_aside, set_dir_aside, unstored},
    place::{new_place, worktree_path},
    recover::{end_for_good, forget, is_there, move_to_quarantine, quarantine_place},
};
use space_core::{
    local_copy::{PassPurpose, TreeState},
    model::WorkspaceName,
    Result,
};
use space_nfs::{crash_point, DiskTree};
use std::{io, sync::Arc, time::Duration};
use tracing::warn;

/// How often the last pass over a lost workspace is repeated for a state of Git that keeps still.
/// Commands in other workspaces of the copy can disturb it. What is never stored stays on the disk.
const LAST_PASSES_MAX: u32 = 3;

impl LocalCopy {
    /// Take the directory of `workspace` away from programs, because another host has taken it,
    /// and bring what they have changed into the store. `epoch` is the one of the lease that this
    /// host had.
    ///
    /// Edits are taken only until the workspace is fenced in the store. This does nothing after
    /// that, or if there are no files of it. If it fails, it can be repeated.
    pub async fn lose(
        self: &Arc<Self>,
        workspace: &WorkspaceName,
        epoch: u64,
        limit: Duration,
    ) -> Result<()> {
        self.check_not_left()?;
        self.stop_copying(workspace).await?;
        let (mut turn, deadline) = self.turn(Some(limit)).await?;
        let workspace = workspace.clone();
        self.beside(move |copy| copy.move_away(&mut turn.0, &workspace, epoch, deadline))
            .await
    }

    /// Give up copying in a workspace. Fails for as long as that is under way: whoever does it has
    /// a turn that comes before those of the caller, so nobody may wait for it here.
    async fn stop_copying(self: &Arc<Self>, workspace: &WorkspaceName) -> Result<()> {
        let tree = DiskTree::Workspace(workspace.clone());
        let was_waiting = self.shown().waiting.remove(workspace);
        if !was_waiting && self.vfs.disk_trees()?.get(&tree) != Some(&TreeState::New) {
            return Ok(());
        }
        self.interrupt();
        let Ok(alone) = Arc::clone(&self.placing).try_lock_owned() else {
            return Err(io_error(
                io::ErrorKind::ResourceBusy,
                format!("workspace '{workspace}' is still being copied in"),
            ));
        };
        self.beside(move |copy| {
            let _alone = alone;
            if copy.vfs.disk_trees()?.get(&tree) != Some(&TreeState::New) {
                return Ok(());
            }
            crate::local_copy::end::delete_all(&copy.disk()?, &new_place(&tree))?;
            copy.vfs.set_disk_tree(&tree, None)
        })
        .await
    }

    fn move_away(
        &self,
        engine: &mut Engine,
        workspace: &WorkspaceName,
        epoch: u64,
        deadline: Option<Duration>,
    ) -> Result<()> {
        let tree = DiskTree::Workspace(workspace.clone());
        match self.vfs.disk_trees()?.get(&tree) {
            Some(TreeState::Placed) => {
                self.vfs.set_disk_tree(&tree, Some(TreeState::Lost))?;
                crash_point();
            }
            Some(TreeState::Lost) => {}
            None | Some(TreeState::New | TreeState::Ended) => return Ok(()),
        }
        self.shown().placed.remove(workspace);
        let disk = self.disk()?;
        let place = match quarantine_place(&disk, &tree)? {
            Some(place) => place,
            None if !is_there(&disk, &tree.path())? => {
                // A takeover goes on with what the store has.
                engine.trees.remove(&tree);
                return forget(&self.vfs, &tree, TreeState::Lost);
            }
            None => move_to_quarantine(&disk, workspace, epoch)?,
        };
        engine.trees.insert(tree, place);
        if !self.vfs.takes_edits(workspace) {
            // It is fenced, so a pass has read it before.
            return Ok(());
        }
        for _ in 0..LAST_PASSES_MAX {
            let report = self.run_pass(engine, PassPurpose::Awaited, deadline)?;
            if report.has_git_state {
                break;
            }
        }
        self.settle(engine)
    }

    /// Delete the worktree of a workspace whose edits are in quarantine. The workspace itself
    /// stays where it is until the end, because programs can still be in it.
    pub async fn end_lost_worktree(self: &Arc<Self>, workspace: &WorkspaceName) -> Result<()> {
        let (turn, _) = self.turn(None).await?;
        self.vfs.store().synced().await?;
        let workspace = workspace.clone();
        self.beside(move |copy| {
            let _turn = turn;
            let (disk, repository) = (copy.disk()?, DiskTree::Repository.path());
            if !end_worktree(&copy.vfs, &disk, &repository, &workspace)?.is_empty() {
                let place = format!("{repository}/{}", worktree_path(&workspace));
                set_dir_aside(&disk, &place)?;
                copy.shown().aside = kept_aside(&disk)?;
            }
            Ok(())
        })
        .await
    }

    /// Delete what is left on the disk of a workspace that this host does not hold, so that it can
    /// be copied in anew. Files that the store does not have are kept under another name.
    pub async fn clear(self: &Arc<Self>, workspace: &WorkspaceName) -> Result<()> {
        self.check_not_left()?;
        self.stop_copying(workspace).await?;
        let (mut turn, _) = self.turn(None).await?;
        self.vfs.store().synced().await?;
        let workspace = workspace.clone();
        self.beside(move |copy| {
            let tree = DiskTree::Workspace(workspace.clone());
            turn.0.trees.remove(&tree);
            let disk = copy.disk()?;
            end_for_good(&copy.vfs, &disk, &workspace)?;
            let aside = kept_aside(&disk)?;
            if aside.count() > 0 {
                warn!(%workspace, "files of the local copy that the store does not have are kept");
            }
            let mut shown = copy.shown();
            shown.placed.remove(&workspace);
            shown.kept.remove(&tree);
            shown.aside = aside;
            Ok(())
        })
        .await
    }

    /// Name the files that programs have changed in lost workspaces since their last pass.
    pub(super) fn look_after_lost(&self, engine: &Engine) -> Result<()> {
        let states = self.vfs.disk_trees()?;
        for (tree, place) in &engine.trees {
            let DiskTree::Workspace(workspace) = tree else {
                continue;
            };
            let is_lost = states.get(tree) == Some(&TreeState::Lost);
            if is_lost && !self.vfs.takes_edits(workspace) {
                let found = unstored(&self.vfs, &self.disk()?, tree, place)?;
                self.note_kept(tree.clone(), found);
            }
        }
        Ok(())
    }
}

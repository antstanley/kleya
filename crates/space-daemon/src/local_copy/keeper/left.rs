//! Going on with a copy that an earlier daemon or grant has left.

use super::{LocalCopy, Phase, Reach};
use crate::{
    contributions::tools::MountUse,
    local_copy::{
        end::kept_aside,
        recover::{recover, HeldEpochs},
    },
};
use space_core::{
    model::{LocalCopyRecord, WorkspaceName},
    ports::Clock as WallClock,
    Result, SpaceError,
};
use space_nfs::{DiskTree, SpaceVfs};
use std::{io, path::PathBuf, sync::Arc};

impl LocalCopy {
    /// The copy in `record`, whose files are there from before. Nothing reads them, and no flush
    /// begins, before it is [recovered](Self::recover).
    pub fn left(
        record: LocalCopyRecord,
        space_dir: PathBuf,
        vfs: Arc<SpaceVfs>,
        wall_clock: Arc<dyn WallClock>,
        in_use: Arc<MountUse>,
    ) -> Arc<Self> {
        let copy = Self::new(record, space_dir, vfs, wall_clock, in_use);
        copy.shown().phase = Phase::Left;
        copy
    }

    /// Whether its files are from before, and no pass reads them yet.
    #[must_use]
    pub fn is_left(&self) -> bool {
        self.shown().phase == Phase::Left
    }

    /// Whether files are left of it that the store does not have, and it has ended.
    #[must_use]
    pub fn is_kept(&self) -> bool {
        self.shown().phase == Phase::Kept
    }

    pub(super) fn check_not_left(&self) -> Result<()> {
        if !self.is_left() {
            return Ok(());
        }
        Err(SpaceError::Io(io::Error::other(format!(
            "what programs have changed in the local copy at '{}' was not read yet; attach the \
             Space again",
            self.record.path.display()
        ))))
    }

    /// Bring the files that are there to where passes read them, or to their end. `held` are the
    /// leases of this host. A copy of which nothing is left is gone after that.
    ///
    /// If this fails, the copy is left as before, and it can be repeated.
    pub async fn recover(self: &Arc<Self>, held: HeldEpochs) -> Result<()> {
        debug_assert!(self.is_left());
        let _alone = self.stop_placing().await;
        let (mut turn, _) = self.turn(None).await?;
        self.vfs.store().synced().await?;
        self.beside(move |copy| {
            let engine = &mut turn.0;
            let found = recover(&copy.vfs, &copy.space_dir, &copy.record, &held)?;
            let Some(trees) = found else {
                copy.shown().phase = Phase::Gone;
                return Ok(());
            };
            let aside = kept_aside(&copy.disk()?)?;
            engine.trees = trees;
            if !engine.trees.is_empty() {
                // Nothing may be flushed before a pass has seen what was changed meanwhile.
                engine.gate.begin();
            }
            let is_placed = |workspace: &WorkspaceName| {
                let tree = DiskTree::Workspace(workspace.clone());
                engine.trees.get(&tree) == Some(&tree.path())
            };
            let placed = held.keys().filter(|workspace| is_placed(workspace));
            let mut shown = copy.shown();
            shown.placed = placed.cloned().collect();
            if engine.trees.contains_key(&DiskTree::Repository) {
                shown.reach = Reach::Workspace;
                copy.in_use.open();
            }
            shown.aside = aside;
            shown.phase = Phase::Open;
            Ok(())
        })
        .await
    }
}

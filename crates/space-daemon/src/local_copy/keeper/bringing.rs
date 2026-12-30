//! What other hosts have done, on its way from the store to a repository that programs use.

use super::{io_error, LocalCopy, Phase, Placed, Reach};
use crate::{
    contributions::tools::{Before, RefEdit, RepoTools},
    local_copy::{
        disk::Disk,
        names::find_folding,
        objects::{drop_unfinished_packs, missing_objects},
        pass::Stop,
        place::{check_room, Placing, Progress, TreePlan},
        refs::{bring_signers, compare_refs, has_worktrees, unpack_own_refs},
    },
};
use space_core::{
    local_copy::PassPurpose,
    model::WorkspaceName,
    shared::{Folding, RefName},
    Result, SpaceError,
};
use space_nfs::{measure_volume, DiskTree};
use std::{
    collections::BTreeSet,
    io,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::runtime::Handle;

/// A workspace whose last holder left branches and commits that could not be taken over yet.
pub(super) struct PutOff {
    /// Time of the clock at which it is tried again.
    pub(super) until: Duration,
    /// Why it could not be done.
    pub(super) why: String,
}

impl LocalCopy {
    /// Whether the repository is on the disk, so that Git can be asked and passes read it. That is
    /// so before the first workspace is there.
    #[must_use]
    pub fn has_repository(&self) -> bool {
        let shown = self.shown();
        shown.phase == Phase::Open && shown.reach >= Reach::Repository
    }

    /// Whether the repository is the next that is copied in.
    #[must_use]
    pub fn wants_repository(&self) -> bool {
        let shown = self.shown();
        let is_open = shown.phase == Phase::Open && !shown.is_held;
        is_open && shown.reach == Reach::Nothing && !shown.waiting.is_empty()
    }

    /// Whether the copy can still change: it is there, and does not end.
    fn takes_changes(&self) -> bool {
        self.has_repository() && !self.shown().is_held
    }

    /// Say that the store has got objects from elsewhere.
    pub fn expect_objects(&self) {
        self.lacks_objects.store(true, Ordering::SeqCst);
    }

    /// Bring the objects to the disk that only the store has. This waits for a workspace that is
    /// being copied in, and does nothing if there are none.
    pub async fn bring_objects(self: &Arc<Self>) -> Result<()> {
        if !self.lacks_objects.load(Ordering::SeqCst) || !self.takes_changes() {
            return Ok(());
        }
        let alone = Arc::clone(&self.placing).lock_owned().await;
        let tasks = Handle::current();
        self.beside(move |copy| {
            let _alone = alone;
            // Whatever comes after this is brought the next time.
            if !copy.lacks_objects.swap(false, Ordering::SeqCst) {
                return Ok(());
            }
            let brought = copy.write_objects(&tasks);
            if brought.is_err() {
                copy.expect_objects();
            }
            brought
        })
        .await
    }

    fn write_objects(&self, tasks: &Handle) -> Result<()> {
        let now_ns = self.wall_clock.now_unix().saturating_mul(1_000_000_000);
        let plan = missing_objects(&self.vfs, now_ns)?;
        if plan.count() == 0 {
            return Ok(());
        }
        check_room(&[&plan], &measure_volume(&self.record.path)?)?;
        let disk = self.disk()?;
        let placing = Placing {
            vfs: &self.vfs,
            disk: &disk,
            tasks,
            // The status shows the progress of workspaces only.
            progress: &Progress::default(),
            stop: &Stop {
                is_wanted: self.current_stop(),
                deadline: None,
            },
            clock: &self.clock,
        };
        let brought = placing.write_objects(&plan).and_then(|()| {
            let _engine = self.engine.blocking_lock();
            if !self.takes_changes() {
                let text = "the local copy is about to end";
                return Err(io_error(io::ErrorKind::Interrupted, text.into()));
            }
            placing.show_objects(&plan)
        });
        brought.and(placing.clear_new())
    }

    /// Make the refs of the daemon, and its file with the signers, those that the store has. That
    /// undoes what programs have changed there. The objects of new ones come first.
    ///
    /// Returns refs whose commits this host has lost. They are not there until somebody has
    /// brought the commits again. Fails with `Conflict` if a command has locked the refs.
    pub async fn bring_refs(self: &Arc<Self>, tools: &RepoTools) -> Result<BTreeSet<RefName>> {
        self.bring_objects().await?;
        let (turn, _) = self.turn(None).await?;
        if !self.takes_changes() {
            return Ok(BTreeSet::new());
        }
        let bring = self.beside(|copy| {
            let disk = copy.disk()?;
            bring_signers(&disk, &copy.vfs.allowed_signers())?;
            let stop = Stop {
                is_wanted: copy.current_stop(),
                deadline: None,
            };
            let folding = copy.folding_of(&disk)?;
            compare_refs(&copy.vfs, &disk, folding, (&stop, &copy.clock))
        });
        let bring = bring.await?;
        let missing = bring.update.values().copied().collect();
        let missing = tools.missing_objects(&missing).await?;
        let (gone, update): (Vec<_>, Vec<_>) = bring
            .update
            .into_iter()
            .partition(|(_, oid)| missing.contains(oid));
        let deleted = bring.delete.into_iter().map(|name| (name, None));
        let written = update.into_iter().map(|(name, oid)| (name, Some(oid)));
        let edits = deleted.chain(written).map(|(name, to)| RefEdit {
            name,
            before: Before::Any,
            to,
        });
        let edits: Vec<_> = edits.collect();
        let changed = tools.update_refs(&edits).await?;
        drop(turn);
        changed.map_err(|reason| SpaceError::Conflict {
            reason: format!("the refs of other hosts cannot be shown yet: {reason}"),
        })?;
        Ok(gone.into_iter().map(|(name, _)| name).collect())
    }

    /// Change branches for a workspace that comes with them. They change only if each is what its
    /// edit says, and if the disk has no worktree yet or the edits `are_new`.
    ///
    /// Returns `false` if there is a worktree. Fails with `Conflict` if Git refuses the change.
    pub async fn change_branches(
        self: &Arc<Self>,
        tools: &RepoTools,
        edits: &[RefEdit],
        are_new: bool,
    ) -> Result<bool> {
        self.bring_objects().await?;
        // Neither a worktree nor a pass comes in between.
        let (_turn, _) = self.turn(None).await?;
        if !self.takes_changes() {
            let text = "the local copy takes no branches now";
            return Err(io_error(io::ErrorKind::Interrupted, text.into()));
        }
        if !are_new && self.has_worktrees().await? {
            return Ok(false);
        }
        let changed = tools.update_refs(edits).await?;
        let changed = changed.map_err(|reason| SpaceError::Conflict {
            reason: format!("the branches cannot be changed now: {reason}"),
        });
        changed.map(|()| true)
    }

    /// What the file system of the copy ignores in the names of files.
    pub async fn folding(self: &Arc<Self>) -> Result<Folding> {
        if let Some(folding) = self.folding.get() {
            return Ok(*folding);
        }
        // Two at a time would delete each other's files.
        let (_turn, _) = self.turn(None).await?;
        self.beside(|copy| copy.folding_of(&copy.disk()?)).await
    }

    /// The same. The caller has the turn, or nobody else can have it yet.
    fn folding_of(&self, disk: &Disk) -> Result<Folding> {
        if let Some(folding) = self.folding.get() {
            return Ok(*folding);
        }
        let folding = find_folding(disk)?;
        Ok(*self.folding.get_or_init(|| folding))
    }

    /// Whether a worktree is on the disk, in which programs can have a branch checked out.
    pub async fn has_worktrees(self: &Arc<Self>) -> Result<bool> {
        self.beside(|copy| has_worktrees(&copy.disk()?)).await
    }

    /// Delete what an ended `git index-pack` has left of the pack that begins with `begin`.
    pub async fn drop_unfinished_packs(self: &Arc<Self>, begin: Vec<u8>) -> Result<()> {
        self.beside(move |copy| drop_unfinished_packs(&copy.disk()?, &begin))
            .await
    }

    /// Say that the branches and commits that come with `workspace` could not be taken over, so
    /// that others are copied in first, and passes run.
    pub fn put_off(&self, workspace: &WorkspaceName, why: String, wait: Duration) {
        let until = (self.clock)().saturating_add(wait);
        let put_off = PutOff { until, why };
        self.shown().put_off.insert(workspace.clone(), put_off);
    }

    /// Bring the repository to the disk, without any worktree, and have passes read it.
    pub(super) async fn place_repository(self: &Arc<Self>, alone: super::Alone) -> Result<Placed> {
        let tasks = Handle::current();
        self.beside(move |copy| {
            let _alone = alone;
            unpack_own_refs(&copy.vfs)?;
            let folding = copy.folding_of(&copy.disk()?)?;
            let mut plan = TreePlan::new(&copy.vfs, DiskTree::Repository)?;
            plan.leave_out_refs(folding);
            let stop = Stop {
                is_wanted: copy.current_stop(),
                deadline: None,
            };
            copy.place_trees(&[&plan], (&tasks, &stop), |placing| placing.place(&plan))?;
            // The store can have got more since they were listed.
            copy.expect_objects();
            let mut engine = copy.engine.blocking_lock();
            let tree = DiskTree::Repository;
            let place = tree.path();
            engine.trees.insert(tree, place);
            engine.gate.begin();
            copy.shown().reach = Reach::Repository;
            copy.in_use.open();
            // The status says it if this fails.
            let _ = copy.run_pass(&mut engine, PassPurpose::Background, None);
            Ok(Placed::Repository)
        })
        .await
    }
}

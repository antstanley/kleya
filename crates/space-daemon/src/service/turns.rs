//! Which flushes run, and how they are ended.
//!
//! One flush of a workspace runs at a time. It has the turn of the workspace, which is taken
//! before the state of the daemon is locked and never after it.

use crate::{flush_pace::FlushPace, limits::FLUSH_STOP_TIMEOUT, snapshot_build::UploadProgress};
use space_core::model::WorkspaceName;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// The right to flush a workspace.
pub(super) struct FlushTurn {
    /// What its failed flushes have uploaded.
    pub(super) progress: OwnedMutexGuard<UploadProgress>,
    /// Dropped after the field above, so whoever is notified finds the turn free.
    _ended: NotifiesOnDrop,
}

struct NotifiesOnDrop(Arc<Notify>);

impl Drop for NotifiesOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Held by whatever has keys for a flush. The keys are gone once all of these are dropped.
pub(super) type HasKeys = Arc<OwnedRwLockReadGuard<()>>;

#[derive(Default)]
struct Known {
    turns: BTreeMap<WorkspaceName, Arc<AsyncMutex<UploadProgress>>>,
    paces: BTreeMap<WorkspaceName, FlushPace>,
    /// Workspaces whose flush is under way.
    flushing: BTreeSet<WorkspaceName>,
    /// Workspaces that are being released. Whoever releases one has its turn.
    releasing: BTreeSet<WorkspaceName>,
    stop: CancellationToken,
}

/// The flushes of a daemon.
#[derive(Default)]
pub(super) struct Flushes {
    known: Mutex<Known>,
    keys: Arc<RwLock<()>>,
    /// Notified when a workspace may have to be flushed earlier than was known.
    pub(super) wanted: Arc<Notify>,
}

/// Says that a workspace is being released, for as long as it exists.
pub(super) struct Releasing<'a> {
    flushes: &'a Flushes,
    workspace: WorkspaceName,
}

impl Drop for Releasing<'_> {
    fn drop(&mut self) {
        self.flushes.known().releasing.remove(&self.workspace);
    }
}

/// Says that a workspace is being flushed, for as long as it exists.
pub(super) struct Flushing<'a> {
    flushes: &'a Flushes,
    workspace: WorkspaceName,
}

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        self.flushes.known().flushing.remove(&self.workspace);
    }
}

impl Flushes {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn turn_of(&self, workspace: &WorkspaceName) -> Arc<AsyncMutex<UploadProgress>> {
        let mut known = self.known();
        Arc::clone(known.turns.entry(workspace.clone()).or_default())
    }

    fn with_turn(&self, progress: OwnedMutexGuard<UploadProgress>) -> FlushTurn {
        FlushTurn {
            progress,
            _ended: NotifiesOnDrop(Arc::clone(&self.wanted)),
        }
    }

    /// Wait until no other flush of `workspace` runs.
    pub(super) async fn turn(&self, workspace: &WorkspaceName) -> FlushTurn {
        let turn = self.turn_of(workspace).lock_owned().await;
        self.with_turn(turn)
    }

    /// The turn of `workspace`, unless somebody has it.
    pub(super) fn try_turn(&self, workspace: &WorkspaceName) -> Option<FlushTurn> {
        let turn = self.turn_of(workspace).try_lock_owned().ok()?;
        Some(self.with_turn(turn))
    }

    /// Say that the flush of a workspace begins.
    pub(super) fn begin(&self, workspace: &WorkspaceName) -> Flushing<'_> {
        self.known().flushing.insert(workspace.clone());
        Flushing {
            flushes: self,
            workspace: workspace.clone(),
        }
    }

    /// Say that `workspace` is being released. The caller has its turn, and drops this first.
    pub(super) fn begin_release(&self, workspace: &WorkspaceName) -> Releasing<'_> {
        self.known().releasing.insert(workspace.clone());
        Releasing {
            flushes: self,
            workspace: workspace.clone(),
        }
    }

    pub(super) fn is_releasing(&self, workspace: &WorkspaceName) -> bool {
        self.known().releasing.contains(workspace)
    }

    /// Workspaces whose flush is under way.
    pub(super) fn flushing(&self) -> BTreeSet<WorkspaceName> {
        self.known().flushing.clone()
    }

    pub(super) fn pace(&self, workspace: &WorkspaceName) -> FlushPace {
        let known = self.known();
        known.paces.get(workspace).copied().unwrap_or_default()
    }

    pub(super) fn change_pace(
        &self,
        workspace: &WorkspaceName,
        change: impl FnOnce(&mut FlushPace),
    ) {
        change(self.known().paces.entry(workspace.clone()).or_default());
    }

    /// Repeat what has failed without waiting for longer.
    pub(super) fn try_again(&self) {
        self.known()
            .paces
            .values_mut()
            .for_each(FlushPace::try_again);
        self.wanted.notify_one();
    }

    /// Permission to have keys, and the token that ends it.
    pub(super) async fn keys(&self) -> (HasKeys, CancellationToken) {
        loop {
            // In this order, so that whoever waits for the permission has ended the token.
            let stop = self.known().stop.clone();
            let keys = Arc::clone(&self.keys).read_owned().await;
            if !stop.is_cancelled() {
                return (Arc::new(keys), stop);
            }
        }
    }

    /// End every flush at once, and wait until no copy of a key is left. Flushes that begin later
    /// are not affected.
    pub(super) async fn stop(&self) {
        std::mem::take(&mut self.known().stop).cancel();
        if timeout(FLUSH_STOP_TIMEOUT, self.keys.write())
            .await
            .is_err()
        {
            warn!("a flush that was stopped has not ended yet");
        }
    }
}

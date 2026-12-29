//! Which flushes run, and how they are ended.
//!
//! One flush of a workspace runs at a time. It has the turn of the workspace, which is taken
//! before the state of the daemon is locked and never after it.

use crate::{flush_pace::FlushPace, limits::FLUSH_STOP_TIMEOUT, snapshot_build::UploadProgress};
use space_core::model::WorkspaceName;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::ready,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, OwnedRwLockReadGuard, RwLock},
    task::unconstrained,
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
        // This gets in line before there is a new token, so whoever takes that has to wait until
        // this is done. Otherwise a flush that has just begun would hold up the end of the others.
        let mut gone = pin!(unconstrained(self.keys.write()));
        let is_idle = tokio::select! {
            biased;
            idle = &mut gone => Some(idle),
            () = ready(()) => None,
        };
        std::mem::take(&mut self.known().stop).cancel();
        if is_idle.is_none() && timeout(FLUSH_STOP_TIMEOUT, gone).await.is_err() {
            warn!("a flush that was stopped has not ended yet");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Flushes begin all the time, and end as soon as they are stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_that_begins_does_not_hold_up_the_end_of_the_others() {
        const STOPS: usize = 20_000;
        let flushes = Arc::new(Flushes::default());
        let flushing: Vec<_> = (0..4)
            .map(|_| {
                let flushes = Arc::clone(&flushes);
                tokio::spawn(async move {
                    loop {
                        let (keys, stop) = flushes.keys().await;
                        stop.cancelled().await;
                        drop(keys);
                    }
                })
            })
            .collect();
        for number in 0..STOPS {
            let stopped = timeout(FLUSH_STOP_TIMEOUT / 2, flushes.stop()).await;
            assert!(stopped.is_ok(), "stop {number} waits for a new flush");
        }
        flushing.iter().for_each(tokio::task::JoinHandle::abort);
    }

    #[tokio::test(start_paused = true)]
    async fn whoever_stops_the_flushes_waits_for_the_keys_but_not_forever() {
        let flushes = Flushes::default();
        let (keys, stop) = flushes.keys().await;
        let began = tokio::time::Instant::now();
        flushes.stop().await;
        assert!(stop.is_cancelled());
        assert_eq!(began.elapsed(), FLUSH_STOP_TIMEOUT);

        let stopping = flushes.stop();
        let ending = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(keys);
        };
        tokio::join!(stopping, ending);
        assert_eq!(began.elapsed(), FLUSH_STOP_TIMEOUT + Duration::from_secs(1));
        let (_keys, stop) = flushes.keys().await;
        assert!(!stop.is_cancelled());
    }
}

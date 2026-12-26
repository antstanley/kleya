//! Flushes workspaces in the background, and gives up local extents that are no longer needed.
//!
//! A workspace without anything to store causes no request to the bucket.

use super::{state::AttachedSpace, ActiveLease, SpaceDaemon};
use crate::limits::{BACKGROUND_FLUSHES_MAX, RECLAIM_POLL_INTERVAL};
use space_core::{model::WorkspaceName, Result};
use std::sync::Arc;
use tokio::{
    task::JoinSet,
    time::{sleep, sleep_until, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

impl AttachedSpace {
    /// Whether a flush of a held workspace would store more of what this host contributes.
    pub(super) fn wants_to_contribute(&self, workspace: &WorkspaceName) -> Result<bool> {
        let edits = self.local.store().edits()?;
        let is_contributor = self.contributor() == Some(workspace);
        let active = self.leases.get(workspace);
        let is_held = active.is_some_and(|active| !active.is_superseded);
        let has_edits = edits.is_unflushed(workspace);
        Ok(is_held && (has_edits || edits.wants_contribution(workspace, is_contributor)))
    }

    /// Whether a flush of a held workspace has anything to do.
    fn wants_flush(&self, workspace: &WorkspaceName, active: &ActiveLease) -> Result<bool> {
        if !self.grant.allows_workspace_write(workspace) {
            return Ok(false);
        }
        let edits = self.local.store().edits()?;
        let is_edited = edits.is_unflushed(workspace);
        let is_contributor = self.contributor() == Some(workspace);
        let is_behind =
            !active.is_superseded && edits.wants_contribution(workspace, is_contributor);
        let has_new_mode = !active.is_superseded && active.mode != active.held.lease().mode;
        // Without a carry set in use, it is not certain that this host still holds the workspace.
        let is_unsettled = !active.is_superseded && !self.vfs.is_carrying(workspace);
        Ok(is_edited || is_behind || has_new_mode || is_unsettled)
    }
}

impl SpaceDaemon {
    /// Flush each workspace when it is due, until `shutdown`. What is under way then is ended,
    /// and the teardown goes on with it.
    pub async fn flush_in_background(self: Arc<Self>, shutdown: CancellationToken) {
        let mut running = JoinSet::new();
        loop {
            let next = self.start_due_flushes(&mut running).await;
            let is_known = next.is_some();
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.flushes.wanted.notified() => {}
                Some(_) = running.join_next() => {}
                () = sleep_until(next.unwrap_or_else(Instant::now)), if is_known => {}
            }
        }
    }

    /// Start the flushes that are due, and return when the next one is.
    async fn start_due_flushes(self: &Arc<Self>, running: &mut JoinSet<()>) -> Option<Instant> {
        let waiting = self.waiting_flushes().await;
        let now = Instant::now();
        for (due, workspace) in waiting {
            if due > now {
                return Some(due);
            }
            if running.len() >= BACKGROUND_FLUSHES_MAX {
                break;
            }
            // Whoever has the turn notifies this loop at its end.
            let Some(mut turn) = self.flushes.try_turn(&workspace) else {
                continue;
            };
            let daemon = Arc::clone(self);
            running.spawn(async move {
                // The reason of a failure is logged and kept for the status.
                let flush = daemon.flush_by_turn(&mut turn.progress, &workspace);
                let _ = Box::pin(flush).await;
            });
        }
        None
    }

    /// Workspaces with something to store, and when each is due, the earliest first.
    async fn waiting_flushes(&self) -> Vec<(Instant, WorkspaceName)> {
        let state = self.state.lock().await;
        let (now, space) = (self.options.clock.now_unix(), &self.options.space);
        let Some(attached) = state.attached(space, now).ok().filter(|_| !state.closing) else {
            return Vec::new();
        };
        if attached.live_copy().is_some_and(|copy| !copy.is_ready()) {
            // Git cannot read the repository yet, which contributions need.
            return Vec::new();
        }
        let (flushing, now) = (self.flushes.flushing(), Instant::now());
        let mut waiting = Vec::new();
        for (workspace, active) in &attached.leases {
            if flushing.contains(workspace) {
                continue;
            }
            match attached.wants_flush(workspace, active) {
                Ok(true) => {
                    let is_contributor = attached.contributor() == Some(workspace);
                    let edits = attached.vfs.edit_times(workspace, is_contributor);
                    let due = self.flushes.pace(workspace).due(edits, now);
                    waiting.push((due, workspace.clone()));
                }
                Ok(false) => {}
                Err(error) => warn!(%workspace, %error, "whether edits wait is not known"),
            }
        }
        waiting.sort_unstable();
        waiting
    }

    /// Give up the local extents of flushed files that have been quiet for long enough, until
    /// `shutdown`.
    pub async fn reclaim_in_background(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = sleep(RECLAIM_POLL_INTERVAL) => {}
            }
            self.reclaim_flushed().await;
        }
    }

    /// Give up the local extents of files that were flushed and have been quiet for long enough.
    pub async fn reclaim_flushed(&self) {
        let Some(vfs) = self.vfs().await else { return };
        let (keys, stop) = self.flushes.keys().await;
        let reclaimed = tokio::task::spawn_blocking(move || {
            let _keys = keys;
            if stop.is_cancelled() {
                return Ok(());
            }
            let now_ns = vfs.store().next_monotonic_ns();
            let reclaimed = vfs.reclaim_quiet(now_ns, || stop.is_cancelled());
            match reclaimed {
                Err(_) if stop.is_cancelled() => Ok(()),
                other => other.map(drop),
            }
        });
        match reclaimed.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "flushed files keep their local extents"),
            Err(error) => warn!(%error, "flushed files keep their local extents"),
        }
    }
}

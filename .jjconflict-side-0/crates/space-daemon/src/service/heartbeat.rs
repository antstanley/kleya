//! Lease heartbeats, as "Lease heartbeats and offline limits" in
//! `05-loopback-nfs-and-recovery.md` specifies.
//!
//! A check of an unchanged lease needs neither the state of the daemon nor a key, so nothing holds
//! it up. Only a changed lease is judged with the state, like at a flush. Giving way to another
//! host takes the turn of the workspace, as every flush does.

use super::{access::is_store_failure, access::AccessAttempts, durable::error_text};
use super::{
    state::{AttachedSpace, DaemonState, SpaceState},
    SpaceDaemon,
};
use crate::{
    lease_watch::{Beat, LeaseWatch, WatchedLease, WatchedSpace},
    limits::{LEASE_LAST_CHECK_ATTEMPT, LEASE_LAST_CHECK_PAUSE, LEASE_WATCH_INTERVAL},
};
use space_core::{
    crypto::s3_keys,
    leases::CurrentLease,
    limits::COLD_READ_JUKEBOX_SECONDS,
    model::{LeaseMode, WorkspaceName},
    ports::{ConditionalObject, Moment},
    Result, SpaceError,
};
use space_nfs::LeaseGate as _;
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::{sync::MutexGuard, task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const LAST_CHECK_LIMIT: Duration = Duration::from_secs(COLD_READ_JUKEBOX_SECONDS);

/// The [`LeaseWatch`], for as long as a Space is attached.
pub(super) struct Watching(Arc<LeaseWatch>);

impl Watching {
    pub(super) fn new(watch: &Arc<LeaseWatch>) -> Self {
        Self(Arc::clone(watch))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// Lets the next beat of a workspace begin, however this one ends.
struct EndBeat<'a>(&'a LeaseWatch, &'a WorkspaceName);

impl Drop for EndBeat<'_> {
    fn drop(&mut self) {
        self.0.end_beat(self.1);
    }
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Checked {
    /// The lease is this host's.
    Held,
    /// The store has another lease than this host can go on with, or none.
    Refused,
    /// There was no answer in time.
    Unanswered,
    /// The workspace is no longer held here.
    Gone,
}

/// The state of the daemon, with the stored lease of a workspace that was read under it.
type Judged<'a> = (MutexGuard<'a, DaemonState>, Option<Result<CurrentLease>>);

impl AttachedSpace {
    /// Tell heartbeats and writes about the current lease list.
    pub(super) fn sync_watch(&self) {
        let keys = &self.subkeys.domain_keys;
        let watched = |(workspace, active): (&WorkspaceName, &super::ActiveLease)| {
            let lease = WatchedLease {
                key: s3_keys::workspace_lease(keys, workspace),
                etag: active.held.accepted().etag().to_owned(),
                // One that another host has is read-only for good, so there is nothing to pause.
                is_strict: active.mode == LeaseMode::Strict && !active.is_superseded,
                checked: active.checked,
            };
            (workspace.clone(), lease)
        };
        let leases: BTreeMap<WorkspaceName, WatchedLease> =
            self.leases.iter().map(watched).collect();
        let superseded = self.leases.iter().filter(|(_, it)| it.is_superseded);
        let fenced = self.fenced.keys().chain(superseded.map(|(name, _)| name));
        let mountpoint = self.mountpoint.clone().filter(|_| self.nfs.is_some());
        let space = WatchedSpace {
            store: Arc::clone(&self.store),
            vfs: Arc::downgrade(&self.vfs),
            mountpoint,
        };
        self.watching
            .0
            .sync(space, leases, fenced.cloned().collect());
    }

    /// Note that the stored lease of `workspace` was this host's at `at`.
    pub(super) fn note_checked(&mut self, workspace: &WorkspaceName, at: Moment) {
        if let Some(active) = self.leases.get_mut(workspace) {
            active.checked = active.checked.later(at);
        }
        self.sync_watch();
    }
}

impl SpaceDaemon {
    /// Check leases whenever that is due, until the daemon ends.
    pub(crate) async fn run_heartbeats(self: Arc<Self>) {
        let mut beats = JoinSet::new();
        while !self.leases.stopped().is_cancelled() {
            self.begin_heartbeats(&mut beats);
            tokio::select! {
                () = self.leases.stopped().cancelled() => {}
                () = self.leases.limit_met() => {}
                () = tokio::time::sleep(LEASE_WATCH_INTERVAL) => {}
            }
            while beats.try_join_next().is_some() {}
        }
        // What has been begun with the state of the daemon is finished.
        while beats.join_next().await.is_some() {}
    }

    /// End [`SpaceDaemon::run_heartbeats`]. From then on, no write is held up any more.
    pub(crate) fn stop_heartbeats(&self) {
        self.leases.stop();
    }

    /// Do what is due for the held leases now, and return how many that were (for tests that do
    /// not run the daemon's tasks).
    pub async fn heartbeat(self: &Arc<Self>) -> usize {
        let mut beats = JoinSet::new();
        self.begin_heartbeats(&mut beats);
        beats.join_all().await.len()
    }

    /// Each workspace has a task of its own, so that they do not wait for each other.
    fn begin_heartbeats(self: &Arc<Self>, beats: &mut JoinSet<()>) {
        for (workspace, beat) in self.leases.begin_beats() {
            let daemon = Arc::clone(self);
            beats.spawn(async move {
                let _end = EndBeat(&daemon.leases, &workspace);
                match beat {
                    Beat::Check => drop(daemon.check_lease(&workspace, None).await),
                    Beat::LastCheck => daemon.check_or_pause(&workspace).await,
                }
            });
        }
    }

    /// Check the lease of a workspace whose limit has passed, with writes held up, and pause the
    /// workspace if that fails.
    ///
    /// A host that has just woken may need a moment until it is online, so a check without an
    /// answer is repeated.
    async fn check_or_pause(&self, workspace: &WorkspaceName) {
        let (began, began_at) = (Instant::now(), self.options.clock.moment());
        // The clocks of the host count as well, because it may fall asleep again.
        let elapsed = || {
            began
                .elapsed()
                .max(self.options.clock.moment().since(began_at))
        };
        loop {
            let left = LAST_CHECK_LIMIT.saturating_sub(elapsed());
            let limit = left.min(LEASE_LAST_CHECK_ATTEMPT);
            match self.check_lease(workspace, Some(limit)).await {
                Checked::Held | Checked::Gone => return,
                Checked::Refused => break,
                Checked::Unanswered => {}
            }
            if self.leases.stopped().is_cancelled() {
                return;
            }
            if elapsed() + LEASE_LAST_CHECK_PAUSE >= LAST_CHECK_LIMIT {
                break;
            }
            tokio::time::sleep(LEASE_LAST_CHECK_PAUSE).await;
        }
        self.pause(workspace).await;
    }

    /// Make a workspace read-only until a check succeeds, once the kernel has sent what programs
    /// have written. Its edits stay.
    async fn pause(&self, workspace: &WorkspaceName) {
        if let Some(mountpoint) = self.leases.begin_write_back(workspace) {
            if let Err(err) = self.try_write_back(&mountpoint).await {
                warn!(%workspace, error = %err, "pausing before everything was written back");
            }
        }
        if self.leases.end_write_back(workspace) {
            warn!(
                %workspace,
                "the lease could not be checked for as long as strict mode allows; the workspace \
                 is read-only until a check succeeds, and keeps its edits"
            );
        }
    }

    /// Ask the store for the lease of `workspace`, for `limit` or for as long as one heartbeat
    /// may take.
    async fn check_lease(&self, workspace: &WorkspaceName, limit: Option<Duration>) -> Checked {
        let Some((store, lease, asked)) = self.leases.begin_check(workspace) else {
            return Checked::Gone;
        };
        let mut given_up = std::pin::pin!(self.give_up(workspace, asked, limit));
        let reply = tokio::select! {
            biased;
            reply = store.get_if_changed(&lease.key, Some(&lease.etag)) => reply,
            () = &mut given_up => Err(no_answer()),
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(err) => {
                if !self.leases.stopped().is_cancelled() {
                    self.note_unreachable(workspace, &err);
                }
                return Checked::Unanswered;
            }
        };
        self.note_reached(true);
        if reply.object == ConditionalObject::Unchanged {
            self.note_held(workspace, asked);
            return Checked::Held;
        }
        let Some((state, current)) = self.judge(workspace, given_up).await else {
            return Checked::Unanswered;
        };
        // From here on only the end of the daemon stops it.
        self.act_on(state, workspace, asked, current).await
    }

    /// Wait until a check that began at `asked` is to be given up.
    async fn give_up(&self, workspace: &WorkspaceName, asked: Moment, limit: Option<Duration>) {
        let expired = async {
            if let Some(limit) = limit {
                return tokio::time::sleep(limit).await;
            }
            let mut holds = self.leases.holds();
            while !self.leases.has_expired(workspace, asked) {
                tokio::select! {
                    () = tokio::time::sleep(LEASE_WATCH_INTERVAL) => {}
                    // A write has met the limit, and waits for the last check.
                    _ = holds.changed() => {}
                }
            }
        };
        tokio::select! {
            () = self.leases.stopped().cancelled() => {}
            () = expired => {}
        }
    }

    /// Read a lease that has changed again, and judge it as a flush does. The state may be in use
    /// by a flush, which then has often changed the lease itself.
    ///
    /// Returns `None` once `given_up` ends. That cuts off requests, but never the change to an
    /// access record that was read, which would otherwise be taken over only in part.
    async fn judge(
        &self,
        workspace: &WorkspaceName,
        mut given_up: Pin<&mut impl Future<Output = ()>>,
    ) -> Option<Judged<'_>> {
        let mut state = until(given_up.as_mut(), self.state.lock()).await?;
        let SpaceState::Attached(attached) = &mut state.space else {
            return Some((state, None));
        };
        let mut attempts = AccessAttempts::default();
        loop {
            let Some(active) = attached.leases.get(workspace) else {
                return Some((state, None));
            };
            let manager = attached.lease_manager(&attached.subkeys);
            let current = until(given_up.as_mut(), manager.current(&active.held)).await?;
            let repeats = current.as_ref().is_err_and(|err| attempts.may_repeat(err));
            if !repeats {
                return Some((state, Some(current)));
            }
            let read = until(given_up.as_mut(), self.access.refresh(&attached.source)).await?;
            let adopted = match read {
                Ok(followed) => self.adopt(attached, followed).await,
                Err(err) => Err(err),
            };
            if let Err(err) = adopted {
                return Some((state, Some(Err(err))));
            }
        }
    }

    /// Do what follows from the stored lease.
    async fn act_on(
        &self,
        state: MutexGuard<'_, DaemonState>,
        workspace: &WorkspaceName,
        asked: Moment,
        current: Option<Result<CurrentLease>>,
    ) -> Checked {
        let Some(current) = current else {
            return Checked::Gone;
        };
        let failure = match current {
            Ok(CurrentLease::Own(_) | CurrentLease::OwnRefused(_)) => {
                self.note_held(workspace, asked);
                return Checked::Held;
            }
            Ok(CurrentLease::Taken(winning)) => {
                self.leases.note_taken(workspace);
                // A flush may have to end first, and other requests go on meanwhile.
                drop(state);
                let given_way = tokio::select! {
                    biased;
                    // The teardown goes on with it.
                    () = self.leases.stopped().cancelled() => return Checked::Gone,
                    given_way = Box::pin(self.give_way(workspace, &winning)) => given_way,
                };
                match given_way {
                    Ok(()) => return Checked::Gone,
                    Err(err) => err,
                }
            }
            Err(err) if is_store_failure(&err) => {
                self.note_unreachable(workspace, &err);
                return Checked::Unanswered;
            }
            Err(err) => err,
        };
        warn!(%workspace, error = %failure, "the lease of the workspace was not confirmed");
        self.leases.note_refused(workspace, error_text(&failure));
        Checked::Refused
    }

    /// Note that the stored lease was this host's at `asked`.
    pub(super) fn note_held(&self, workspace: &WorkspaceName, asked: Moment) {
        if self.leases.note_checked(workspace, asked) {
            info!(%workspace, "the lease is unchanged; the workspace can be edited again");
        }
    }

    fn note_unreachable(&self, workspace: &WorkspaceName, err: &SpaceError) {
        if self.leases.set_online(false) {
            warn!(%workspace, error = %err, "offline: the object store cannot be reached");
        }
    }

    /// Look for claims that have changed, until `shutdown` is cancelled.
    pub(crate) async fn follow_claims(self: Arc<Self>, shutdown: CancellationToken) {
        self.claims.run(shutdown).await;
    }

    /// Read the claims in the store now, and complete what was left to do for those of this host
    /// (for integration tests that decide on the order of all requests).
    pub async fn poll_claims(&self) {
        self.claims.pass().await;
    }

    /// Note whether the store has answered.
    pub(super) fn note_reached(&self, is_reached: bool) {
        if self.leases.set_online(is_reached) {
            self.claims.wake();
            info!(
                online = is_reached,
                "whether the object store can be reached has changed"
            );
        }
    }
}

/// What `request` ends with, or `None` if `given_up` ends first.
async fn until<T>(
    given_up: Pin<&mut impl Future<Output = ()>>,
    request: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        answer = request => Some(answer),
        () = given_up => None,
    }
}

fn no_answer() -> SpaceError {
    let late = std::io::Error::from(std::io::ErrorKind::TimedOut);
    SpaceError::storage("object-store", late)
}

//! When each held lease was last found unchanged, and what follows from that for writes.
//!
//! The daemon's state lock can be held while the store is slow to answer. What a heartbeat and a
//! write need is therefore kept here, under a lock of its own that is never held across an await.
//! [`crate::service::SpaceDaemon`] copies the lease list to it after each change.
//!
//! | State of a `strict` workspace | Writes |
//! |---|---|
//! | [`Phase::Open`], checked less than `LEASE_STRICT_GRACE_SECONDS` ago | accepted |
//! | [`Phase::LastCheck`]: the limit has passed, and the daemon checks once more | held |
//! | [`Phase::WriteBack`]: that failed, and the kernel sends what it still has | accepted |
//! | [`Phase::Paused`] | refused |
//!
//! A successful check or flush leads back to [`Phase::Open`] from everywhere. An `optimistic`
//! workspace is always open.

use crate::service::refused::Mount;
use space_core::{
    limits::{LEASE_HEARTBEAT_SECONDS, LEASE_STRICT_GRACE_SECONDS},
    model::{WorkspaceDurability, WorkspaceFlushState, WorkspaceLeaseState, WorkspaceName},
    ports::{Clock, Moment, ObjectStore},
};
use space_nfs::{LeaseGate, SpaceVfs, Writes};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

const HEARTBEAT: Duration = Duration::from_secs(LEASE_HEARTBEAT_SECONDS);
const STRICT_GRACE: Duration = Duration::from_secs(LEASE_STRICT_GRACE_SECONDS);

/// What a heartbeat needs to know of a held lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchedLease {
    /// Key of the lease object.
    pub(crate) key: String,
    /// `ETag` of the lease that this host stored or accepted last.
    pub(crate) etag: String,
    pub(crate) is_strict: bool,
    /// A moment at which the lease was still this host's.
    pub(crate) checked: Moment,
}

/// Where the leases are stored, and where their workspaces are used.
#[derive(Clone)]
pub(crate) struct WatchedSpace {
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) vfs: Weak<SpaceVfs>,
    /// Where the Space is mounted now.
    pub(crate) mountpoint: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    LastCheck,
    WriteBack,
    Paused,
}

/// What is to be done for a workspace now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Beat {
    /// Check its lease.
    Check,
    /// Its limit has passed: check it once more, and pause it if that fails.
    LastCheck,
}

struct Entry {
    lease: WatchedLease,
    /// When the last check or the last commit of a flush began.
    tried: Moment,
    phase: Phase,
    /// Whether a beat runs, which decides on the phase.
    is_busy: bool,
    /// A check has found that another host has the workspace, which is being fenced.
    is_taken: bool,
    /// Why the last check that the store answered was not a success.
    error: Option<String>,
}

impl Entry {
    fn new(lease: WatchedLease) -> Self {
        Self {
            tried: lease.checked,
            lease,
            phase: Phase::Open,
            is_busy: false,
            is_taken: false,
            error: None,
        }
    }

    /// Whether the workspace may no longer be written to without another check.
    fn is_overdue(&self, now: Moment) -> bool {
        self.lease.is_strict && now.since(self.lease.checked) >= STRICT_GRACE
    }

    fn next_beat(&self, now: Moment) -> Option<Beat> {
        if self.is_busy {
            return None;
        }
        // Writes that are held wait for a check, also if the wall clock has been set back since. A
        // paused workspace goes on being checked as before.
        let is_overdue = self.phase != Phase::Paused && self.is_overdue(now);
        if is_overdue || self.phase == Phase::LastCheck {
            return Some(Beat::LastCheck);
        }
        (now.since(self.tried) >= HEARTBEAT).then_some(Beat::Check)
    }

    /// Note that the lease was this host's at `at`.
    fn note_checked(&mut self, at: Moment, now: Moment) {
        self.lease.checked = self.lease.checked.later(at);
        self.tried = self.tried.later(at);
        // An answer from before the host fell asleep says nothing about the time since.
        if !self.is_overdue(now) {
            self.phase = Phase::Open;
        }
    }
}

#[derive(Default)]
struct Watched {
    space: Option<WatchedSpace>,
    entries: BTreeMap<WorkspaceName, Entry>,
    /// Workspaces that another host has taken since they were attached here.
    fenced: BTreeSet<WorkspaceName>,
    /// Workspaces that were paused when the Space was forgotten. The server still takes what
    /// programs have written before, but not to these.
    left_paused: BTreeSet<WorkspaceName>,
}

/// The leases that this daemon holds, as its heartbeats see them.
pub(crate) struct LeaseWatch {
    clock: Arc<dyn Clock>,
    watched: Mutex<Watched>,
    /// Whether a workspace is in [`Phase::LastCheck`].
    holds: watch::Sender<bool>,
    /// A write has met the limit.
    limit_met: Notify,
    /// The daemon ends, and nobody will check any more.
    stopped: CancellationToken,
}

impl LeaseWatch {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            watched: Mutex::default(),
            holds: watch::channel(false).0,
            limit_met: Notify::new(),
            stopped: CancellationToken::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Watched> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Publish whether anything is held, before the lock on `watched` is given back.
    fn publish(&self, watched: &Watched) {
        let mut entries = watched.entries.values();
        let holds =
            entries.any(|entry| entry.phase == Phase::LastCheck) && !self.stopped.is_cancelled();
        self.holds
            .send_if_modified(|before| std::mem::replace(before, holds) != holds);
    }

    /// Take over the lease list of `space`, and which workspaces were taken by other hosts.
    ///
    /// A workspace that stays held keeps its phase. A lease that was stored since counts as a
    /// check at the moment that comes with it.
    pub(crate) fn sync(
        &self,
        space: WatchedSpace,
        leases: BTreeMap<WorkspaceName, WatchedLease>,
        fenced: BTreeSet<WorkspaceName>,
    ) {
        let now = self.clock.moment();
        let mut watched = self.lock();
        let mut before = std::mem::take(&mut watched.entries);
        for (workspace, lease) in leases {
            let entry = match before.remove(&workspace) {
                Some(mut entry) => {
                    let checked = lease.checked;
                    let last = std::mem::replace(&mut entry.lease, lease).checked;
                    entry.lease.checked = last;
                    entry.note_checked(checked, now);
                    entry
                }
                None => Entry::new(lease),
            };
            watched.entries.insert(workspace, entry);
        }
        watched.fenced = fenced;
        watched.left_paused.clear();
        watched.space = Some(space);
        self.publish(&watched);
    }

    /// Forget the Space, and with it the access to its store. A pause lasts, because no check can
    /// end it any more.
    pub(crate) fn clear(&self) {
        let mut watched = self.lock();
        let last = std::mem::take(&mut *watched);
        let paused = last.entries.into_iter();
        let paused = paused.filter(|(_, entry)| entry.phase == Phase::Paused);
        watched.left_paused = last.left_paused;
        watched.left_paused.extend(paused.map(|(name, _)| name));
        self.publish(&watched);
    }

    /// Hold nothing any more, because no check will come that ends it.
    pub(crate) fn stop(&self) {
        let watched = self.lock();
        self.stopped.cancel();
        self.publish(&watched);
    }

    /// Cancelled by [`LeaseWatch::stop`].
    pub(crate) const fn stopped(&self) -> &CancellationToken {
        &self.stopped
    }

    /// Wait until a write meets the limit.
    pub(crate) async fn limit_met(&self) {
        self.limit_met.notified().await;
    }

    /// The beats that are due, each of which is to end with [`LeaseWatch::end_beat`].
    pub(crate) fn begin_beats(&self) -> Vec<(WorkspaceName, Beat)> {
        let now = self.clock.moment();
        let mut watched = self.lock();
        if self.stopped.is_cancelled() {
            return Vec::new();
        }
        let mut due = Vec::new();
        for (workspace, entry) in &mut watched.entries {
            if let Some(beat) = entry.next_beat(now) {
                entry.is_busy = true;
                if beat == Beat::LastCheck {
                    entry.phase = Phase::LastCheck;
                }
                due.push((workspace.clone(), beat));
            }
        }
        self.publish(&watched);
        due
    }

    pub(crate) fn end_beat(&self, workspace: &WorkspaceName) {
        if let Some(entry) = self.lock().entries.get_mut(workspace) {
            entry.is_busy = false;
            if entry.phase == Phase::LastCheck {
                // A write has met the limit meanwhile.
                self.limit_met.notify_one();
            }
        }
    }

    /// Begin a check now. Returns the store, the lease to ask for, and the moment that counts if
    /// it is unchanged. `None` if the workspace is no longer held.
    pub(crate) fn begin_check(
        &self,
        workspace: &WorkspaceName,
    ) -> Option<(Arc<dyn ObjectStore>, WatchedLease, Moment)> {
        let now = self.clock.moment();
        let mut watched = self.lock();
        let store = Arc::clone(&watched.space.as_ref()?.store);
        let entry = watched.entries.get_mut(workspace)?;
        entry.tried = entry.tried.later(now);
        Some((store, entry.lease.clone(), now))
    }

    /// Whether a check that began at `asked` has taken too long, by the clocks of the host: it
    /// may have slept meanwhile, which the timers of the program do not notice.
    pub(crate) fn has_expired(&self, workspace: &WorkspaceName, asked: Moment) -> bool {
        let now = self.clock.moment();
        let watched = self.lock();
        let entry = watched.entries.get(workspace);
        // The last check takes over from this one.
        let is_last = |entry: &Entry| entry.phase != Phase::Paused && entry.is_overdue(now);
        entry.is_none_or(is_last) || now.since(asked) >= HEARTBEAT
    }

    /// The lease was this host's at `at`.
    ///
    /// Returns whether that ends a pause.
    pub(crate) fn note_checked(&self, workspace: &WorkspaceName, at: Moment) -> bool {
        let now = self.clock.moment();
        let mut watched = self.lock();
        let Some(entry) = watched.entries.get_mut(workspace) else {
            return false;
        };
        let was_paused = entry.phase == Phase::Paused;
        entry.error = None;
        entry.note_checked(at, now);
        let is_open = entry.phase == Phase::Open;
        self.publish(&watched);
        was_paused && is_open
    }

    /// The store has answered, but not with a lease that this host can accept.
    pub(crate) fn note_refused(&self, workspace: &WorkspaceName, error: String) {
        if let Some(entry) = self.lock().entries.get_mut(workspace) {
            entry.error = Some(error);
        }
    }

    /// Another host has the workspace. Programs that ask are told so from now on, also if it takes
    /// several attempts to fence it.
    pub(crate) fn note_taken(&self, workspace: &WorkspaceName) {
        if let Some(entry) = self.lock().entries.get_mut(workspace) {
            entry.is_taken = true;
        }
    }

    /// Accept what programs have written to a workspace that another host has taken, until it is
    /// fenced. The limit may be met meanwhile, and nothing is left to be checked then.
    pub(crate) fn let_write_back(&self, workspace: &WorkspaceName) {
        let mut watched = self.lock();
        if let Some(entry) = watched.entries.get_mut(workspace) {
            if entry.phase != Phase::Paused {
                entry.phase = Phase::WriteBack;
            }
        }
        self.publish(&watched);
    }

    /// Let the kernel write back what programs have written, although the limit has passed and the
    /// last check has failed. Returns the mount of the Space.
    pub(crate) fn begin_write_back(&self, workspace: &WorkspaceName) -> Option<Mount> {
        let mut watched = self.lock();
        if let Some(entry) = watched.entries.get_mut(workspace) {
            if entry.phase == Phase::LastCheck {
                entry.phase = Phase::WriteBack;
            }
        }
        self.publish(&watched);
        let space = watched.space.as_ref()?;
        let (at, vfs) = (space.mountpoint.clone()?, space.vfs.upgrade()?);
        Some(Mount { at, vfs })
    }

    /// Refuse writes from now on, unless a check or flush has succeeded since
    /// [`LeaseWatch::begin_write_back`]. Returns whether they are refused.
    pub(crate) fn end_write_back(&self, workspace: &WorkspaceName) -> bool {
        let mut watched = self.lock();
        let Some(entry) = watched.entries.get_mut(workspace) else {
            return false;
        };
        if entry.phase == Phase::WriteBack {
            entry.phase = Phase::Paused;
        }
        entry.phase == Phase::Paused
    }

    /// Whether writes to `workspace` are refused until a check succeeds.
    pub(crate) fn is_paused(&self, workspace: &WorkspaceName) -> bool {
        let watched = self.lock();
        let entry = watched.entries.get(workspace);
        entry.is_some_and(|entry| entry.phase == Phase::Paused)
    }

    /// Whether programs may go on in `workspace`.
    pub(crate) fn lease_state(&self, workspace: &WorkspaceName) -> WorkspaceLeaseState {
        let watched = self.lock();
        let entry = watched.entries.get(workspace);
        if watched.fenced.contains(workspace) || entry.is_some_and(|entry| entry.is_taken) {
            return WorkspaceLeaseState::Fenced;
        }
        match entry.map(|entry| entry.phase) {
            None => WorkspaceLeaseState::Absent,
            Some(Phase::Paused) => WorkspaceLeaseState::Paused,
            Some(Phase::Open | Phase::LastCheck | Phase::WriteBack) => WorkspaceLeaseState::Held,
        }
    }

    /// Add to the status of a held workspace what its heartbeats have found.
    pub(crate) fn complete_status(&self, status: &mut WorkspaceDurability) {
        let watched = self.lock();
        let entry = watched.entries.get(&status.workspace);
        // What is left to do for a workspace that was taken is in its status already.
        let Some(entry) = entry.filter(|_| !watched.fenced.contains(&status.workspace)) else {
            return;
        };
        if status.last_error.is_none() {
            status.last_error.clone_from(&entry.error);
            if entry.error.is_some() && status.state == WorkspaceFlushState::Pending {
                status.state = WorkspaceFlushState::Failing;
            }
        }
        if entry.phase == Phase::Paused {
            status.state = WorkspaceFlushState::Paused;
        }
    }

    /// Whether the Space is attached, but holds no lease whose checks would tell whether the
    /// store can be reached.
    pub(crate) fn has_no_leases(&self) -> bool {
        let watched = self.lock();
        watched.space.is_some() && watched.entries.is_empty()
    }

    /// Workspaces that this host holds the lease of.
    pub(crate) fn leased(&self) -> Vec<WorkspaceName> {
        let watched = self.lock();
        let held = watched
            .entries
            .iter()
            .filter(|(workspace, entry)| !entry.is_taken && !watched.fenced.contains(*workspace));
        held.map(|(workspace, _)| workspace.clone()).collect()
    }

    /// Whether the Space is attached and its store could be reached last.
    pub(crate) fn is_online(&self) -> bool {
        let watched = self.lock();
        let vfs = watched.space.as_ref().and_then(|space| space.vfs.upgrade());
        vfs.is_some_and(|vfs| vfs.is_online())
    }

    /// Note whether the store could be reached. Returns whether that is new.
    pub(crate) fn set_online(&self, online: bool) -> bool {
        let watched = self.lock();
        let vfs = watched.space.as_ref().and_then(|space| space.vfs.upgrade());
        let Some(vfs) = vfs.filter(|vfs| vfs.is_online() != online) else {
            return false;
        };
        vfs.set_online(online);
        true
    }
}

#[cfg(test)]
mod tests;

impl LeaseGate for LeaseWatch {
    fn writes(&self, workspace: &WorkspaceName) -> Writes {
        let now = self.clock.moment();
        let mut watched = self.lock();
        let has_stopped = self.stopped.is_cancelled();
        if watched.left_paused.contains(workspace) {
            return Writes::Refused;
        }
        let Some(entry) = watched.entries.get_mut(workspace) else {
            // Not in the list yet: its lease was taken a moment ago.
            return Writes::Allowed;
        };
        if entry.phase == Phase::Open && entry.is_overdue(now) && !has_stopped {
            entry.phase = Phase::LastCheck;
            self.publish(&watched);
            self.limit_met.notify_one();
            return Writes::Held;
        }
        match entry.phase {
            Phase::LastCheck if !has_stopped => Writes::Held,
            Phase::Open | Phase::LastCheck | Phase::WriteBack => Writes::Allowed,
            Phase::Paused => Writes::Refused,
        }
    }

    fn holds(&self) -> watch::Receiver<bool> {
        self.holds.subscribe()
    }
}

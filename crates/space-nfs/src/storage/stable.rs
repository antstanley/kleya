//! When committed changes survive a power failure.
//!
//! A transaction is committed without a sync, which programs see at once. One *round* then makes
//! every change that was committed before it durable, in this order:
//!
//! 1. The extent files that these changes name are synced, and then their directory.
//! 2. An empty durable transaction of `redb` makes the changes before it durable as well.
//! 3. The extents that they have replaced are deleted.
//!
//! So a power failure leaves the store as some transaction has left it, which is no older than
//! the last round that was completed. No row of it names an extent that is not there. Everybody
//! who waits for a sync shares the next round, however many changes it covers.
//!
//! | Failure in | Changes since the last round | What it leaves behind |
//! |---|---|---|
//! | 1 | lost | extents that no row names |
//! | 2 | all lost, or none | extents that no row names, new or old |
//! | 3 | none lost | old extents |
//!
//! What is left behind is deleted when the store is next opened.

use super::{
    disk::{remove_extent, Disk},
    map_redb,
    pins::Replaced,
};
use crate::{
    crash_point,
    limits::{
        STORE_BACKLOG_CHANGES_MAX, STORE_BACKLOG_EXTENTS_MAX, STORE_SYNC_AHEAD_CHANGES,
        STORE_SYNC_AT_CHANGES, STORE_SYNC_AT_EXTENTS, STORE_SYNC_DELAY_MS, STORE_SYNC_THREADS,
    },
};
use redb::{Database, Durability};
use space_core::{Result, SpaceError};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::watch,
};
use tracing::{debug, warn};

/// Times that new extents are synced beside writers before a round holds them up for the rest.
const PASSES_MAX: usize = 3;

/// Number of a committed change. Later changes have greater ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Change(u64);

/// Makes room on the volume for a write to the database, or fails. Is told whether somebody waits
/// for that. Otherwise it leaves the space alone that is kept for a full volume.
type MakeRoom = Box<dyn Fn(bool) -> Result<()> + Send + Sync>;

/// How often the store was synced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncStats {
    /// Transactions that were committed.
    pub changes: u64,
    /// Those of them that survive a power failure.
    pub durable: u64,
    /// Rounds that made them durable.
    pub rounds: u64,
    /// Extents that were synced.
    pub extents: u64,
}

/// Makes the changes of a store durable, and its thread for as long as this exists.
pub(super) struct Stable {
    core: Arc<Core>,
    thread: Option<JoinHandle<()>>,
}

pub(super) struct Core {
    make_room: MakeRoom,
    /// Held shared while extents are looked up and read, and exclusively to delete some.
    extents_in_use: Arc<RwLock<()>>,
    state: Mutex<State>,
    /// Tells the thread that there is something to sync, or that it is to end.
    changed: Condvar,
    /// Held during a round. Comes before `state` and the write lock of the database.
    rounds: Mutex<Files>,
    /// Whoever holds it starts the next round for everybody behind it.
    turn: tokio::sync::Mutex<()>,
    holding_up: watch::Sender<Holders>,
}

/// Those who keep every change waiting until the disk has answered.
#[derive(Debug, Clone, Copy, Default)]
struct Holders {
    now: usize,
    ended: u64,
}

/// Every change waits for the disk until this is dropped.
struct HoldsUp<'c>(&'c watch::Sender<Holders>);

impl<'c> HoldsUp<'c> {
    fn new(core: &'c Core) -> Self {
        core.holding_up.send_modify(|holders| holders.now += 1);
        Self(&core.holding_up)
    }
}

impl Drop for HoldsUp<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|holders| {
            debug_assert!(holders.now > 0);
            holders.now -= 1;
            holders.ended += 1;
        });
    }
}

/// Do `work`, which may wait for the disk, and let another thread go on with the tasks of this
/// one meanwhile. The daemon has only a few, and most of its tasks need no change of the store.
fn beside_tasks<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// What a round syncs.
struct Files {
    /// `None` once the store is closed. Another one can open the files then, although a task may
    /// still wait for a round of this one.
    open: Option<(Arc<Database>, Disk)>,
}

#[derive(Default)]
struct State {
    committed: u64,
    durable: u64,
    /// When the oldest change that is not durable was committed.
    waiting_since: Option<Instant>,
    /// How long it may wait until the thread starts a round.
    delay: Duration,
    /// Extents that no durable change has named yet, and whether each is synced.
    fresh: BTreeMap<PathBuf, bool>,
    /// Extents that a durable change may name and the newest one does not.
    replaced: Vec<PathBuf>,
    /// Whether the round under way has taken some of them, to delete them at its end.
    is_freeing: bool,
    /// Why nothing can become durable any more.
    failure: Option<String>,
    /// Whether the thread waits until it is told of a change.
    is_idle: bool,
    stop: bool,
    rounds: u64,
    /// Extents that were synced.
    synced: u64,
}

impl State {
    fn has_backlog(&self, changes: u64, extents: usize) -> bool {
        self.committed - self.durable >= changes
            || self.fresh.len() + self.replaced.len() >= extents
    }

    /// Note that there is something to do for a round, and return whether to wake the thread.
    fn wait_for_round(&mut self) -> bool {
        self.waiting_since.get_or_insert_with(Instant::now);
        self.is_idle || self.has_backlog(STORE_SYNC_AT_CHANGES, STORE_SYNC_AT_EXTENTS)
    }

    fn check(&self) -> Result<()> {
        match &self.failure {
            None => Ok(()),
            Some(why) => Err(SpaceError::Io(io::Error::other(format!(
                "the local store could not be synced and takes no changes until the Space is \
                 unmounted and mounted again: {why}"
            )))),
        }
    }
}

impl Stable {
    pub(super) fn start(
        db: Arc<Database>,
        disk: Disk,
        extents_in_use: Arc<RwLock<()>>,
        make_room: MakeRoom,
    ) -> Result<Self> {
        let core = Arc::new(Core {
            make_room,
            extents_in_use,
            state: Mutex::new(State {
                delay: Duration::from_millis(STORE_SYNC_DELAY_MS),
                ..State::default()
            }),
            changed: Condvar::new(),
            rounds: Mutex::new(Files {
                open: Some((db, disk)),
            }),
            turn: tokio::sync::Mutex::default(),
            holding_up: watch::Sender::default(),
        });
        let working = Arc::clone(&core);
        let thread = std::thread::Builder::new().name("space-sync".into());
        let thread = thread.spawn(move || working.work())?;
        Ok(Self {
            core,
            thread: Some(thread),
        })
    }
}

impl std::ops::Deref for Stable {
    type Target = Arc<Core>;

    fn deref(&self) -> &Arc<Core> {
        &self.core
    }
}

impl Drop for Stable {
    fn drop(&mut self) {
        self.core.state().stop = true;
        self.core.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let synced = self.core.sync_at_the_end();
        let files = self.core.rounds().open.take();
        if let Err(error) = synced {
            // `redb` ends with a durable commit of its own, which would name unsynced extents.
            if let Some((_, disk)) = &files {
                disk.freeze();
            }
            warn!(%error, "the last changes of the local store are not on the disk");
        }
    }
}

impl Core {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn rounds(&self) -> MutexGuard<'_, Files> {
        self.rounds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fail if an earlier sync has. What is on the disk is unknown then.
    pub(super) fn check(&self) -> Result<()> {
        self.state().check()
    }

    /// Count a transaction that is about to be committed, and note the extents it names. Needs
    /// the write lock of the database, so that no round comes in between.
    pub(super) fn note(&self, written: Vec<PathBuf>) -> Change {
        let mut state = self.state();
        state.committed += 1;
        state
            .fresh
            .extend(written.into_iter().map(|file| (file, false)));
        let change = Change(state.committed);
        if state.wait_for_round() {
            self.changed.notify_all();
        }
        assert!(change.0 > state.durable);
        change
    }

    /// Delete extents that nobody reads any more and that the newest change does not name. One
    /// that the last durable change may name stays until the next round.
    pub(super) fn retire(&self, extents: Vec<Replaced>) {
        let mut unneeded = Vec::new();
        {
            let mut state = self.state();
            for Replaced { extent, by } in extents {
                let was_never_durable = state.fresh.remove(&extent.path).is_some();
                if was_never_durable || state.durable >= by.0 {
                    unneeded.push(extent.path);
                } else {
                    state.replaced.push(extent.path);
                }
            }
            if !state.replaced.is_empty() && state.wait_for_round() {
                self.changed.notify_all();
            }
        }
        self.delete(&unneeded);
    }

    fn delete(&self, extents: &[PathBuf]) {
        if extents.is_empty() {
            return;
        }
        // A reader that has looked an extent up holds this lock until it has read the file. Later
        // ones do not find these any more, so they need not wait until all are deleted.
        drop(self.extents_in_use.write());
        for file in extents {
            remove_extent(file);
            crash_point();
        }
    }

    fn is_durable(&self, change: Change) -> bool {
        self.state().durable >= change.0
    }

    /// The last change that was committed.
    fn last_change(&self) -> Change {
        Change(self.state().committed)
    }

    /// Whether replaced extents wait for a round, which frees their space, or for the end of the
    /// one under way.
    pub(super) fn has_replaced(&self) -> bool {
        let state = self.state();
        state.is_freeing || !state.replaced.is_empty()
    }

    /// Whether so much waits to be synced that whoever adds to it should wait, too.
    pub(super) fn is_behind(&self) -> bool {
        let state = self.state();
        state.has_backlog(STORE_BACKLOG_CHANGES_MAX, STORE_BACKLOG_EXTENTS_MAX)
    }

    pub(super) fn stats(&self) -> SyncStats {
        let state = self.state();
        SyncStats {
            changes: state.committed,
            durable: state.durable,
            rounds: state.rounds,
            extents: state.synced,
        }
    }

    /// Wait until nothing keeps a change waiting for the disk, or until one who did has ended.
    /// Whoever waited for a moment without any could wait for ever while others go on changing
    /// files. So this only spares most changes a wait that would block their thread.
    pub(super) async fn until_free(&self) {
        let mut holding_up = self.holding_up.subscribe();
        let before = holding_up.borrow_and_update().ended;
        let is_free = |holders: &Holders| holders.now == 0 || holders.ended != before;
        // An error is impossible, because the sender is part of this.
        let _ = holding_up.wait_for(is_free).await;
    }

    /// Do `work`, which begins a change and may have to wait for others to end theirs.
    pub(super) fn begin_change<T>(&self, work: impl FnOnce() -> T) -> T {
        if self.holding_up.borrow().now > 0 {
            beside_tasks(work)
        } else {
            work()
        }
    }

    /// Make every change so far durable, and free what it has replaced.
    pub(super) fn sync(&self) -> Result<()> {
        self.sync_if_room(true)
    }

    fn sync_if_room(&self, is_awaited: bool) -> Result<()> {
        beside_tasks(|| {
            let files = self.rounds();
            self.check()?;
            if self.state().waiting_since.is_none() {
                return Ok(());
            }
            // Nothing is lost if there is no room, so the next round can succeed.
            (self.make_room)(is_awaited)?;
            self.round(&files)
        })
    }

    /// The same for a caller that keeps others from changing anything meanwhile.
    pub(super) fn sync_for_change(&self) -> Result<()> {
        let _holds_up = HoldsUp::new(self);
        self.sync()
    }

    /// Make what room there is, for a round that is better tried without enough of it than not.
    fn make_some_room(&self) {
        if let Err(error) = (self.make_room)(true) {
            debug!(%error, "the local store is synced although there is little space");
        }
    }

    /// The last [`Core::sync`]. What it does not make durable is lost, so a full volume does not
    /// keep it from trying.
    fn sync_at_the_end(&self) -> Result<()> {
        let files = self.rounds();
        self.check()?;
        if self.state().waiting_since.is_none() {
            return Ok(());
        }
        self.make_some_room();
        self.round(&files)
    }

    /// Make every change up to `change` durable, for a caller that has just made it and may keep
    /// others from changing anything meanwhile.
    ///
    /// The caller takes a failure for one of the change, which can be seen already. So this fails
    /// only if the store takes no more changes, and not because the room that was there when the
    /// change was begun has gone since.
    pub(super) fn sync_to(&self, change: Change) -> Result<()> {
        if self.is_durable(change) {
            return Ok(());
        }
        let _holds_up = HoldsUp::new(self);
        let make_room = || {
            self.make_some_room();
            Ok(())
        };
        beside_tasks(|| self.round_for(change, make_room))
    }

    fn round_for(&self, change: Change, make_room: impl Fn() -> Result<()>) -> Result<()> {
        let files = self.rounds();
        // Meanwhile a round of somebody else may have covered it.
        if self.is_durable(change) {
            return Ok(());
        }
        self.check()?;
        make_room()?;
        self.round(&files)?;
        assert!(self.is_durable(change));
        Ok(())
    }

    /// The same for every change so far, away from the tasks of the runtime. It is completed even
    /// if the caller gives up.
    pub(super) async fn synced(self: &Arc<Self>) -> Result<()> {
        let change = self.last_change();
        if self.is_durable(change) {
            return Ok(());
        }
        let _turn = self.turn.lock().await;
        if self.is_durable(change) {
            return Ok(());
        }
        let core = Arc::clone(self);
        let round = move || core.round_for(change, || (core.make_room)(true));
        let round = tokio::task::spawn_blocking(round);
        let ended = round.await;
        ended.unwrap_or_else(|err| Err(SpaceError::Io(io::Error::other(err))))
    }

    /// Wait for a round if the disk is far behind.
    pub(super) async fn keep_pace(self: &Arc<Self>) -> Result<()> {
        if self.is_behind() {
            self.synced().await
        } else {
            Ok(())
        }
    }

    fn round(&self, files: &Files) -> Result<()> {
        self.check()?;
        let closed = || SpaceError::Io(io::Error::other("the local store has been closed"));
        let (db, disk) = files.open.as_ref().ok_or_else(closed)?;
        let done = self
            .make_durable(db, disk)
            .map(|replaced| self.delete(&replaced));
        let mut state = self.state();
        state.is_freeing = false;
        if let Err(err) = &done {
            // The system reports a failed sync once and may have dropped the data.
            state.failure = Some(err.to_string());
        }
        done
    }

    /// Returns the extents that no durable change names any more.
    fn make_durable(&self, db: &Database, disk: &Disk) -> Result<Vec<PathBuf>> {
        // Most of the work is done while others go on writing.
        for _ in 0..PASSES_MAX {
            if self.sync_fresh(disk)? <= STORE_SYNC_THREADS {
                break;
            }
        }
        if self
            .state()
            .has_backlog(STORE_SYNC_AHEAD_CHANGES, usize::MAX)
        {
            disk.sync_database_pages()?;
        }
        crash_point();
        let _holds_up = HoldsUp::new(self);
        let mut tx = db.begin_write().map_err(map_redb)?;
        // Until this transaction ends, no other is committed.
        self.sync_fresh(disk)?;
        crash_point();
        if !self.state().fresh.is_empty() {
            disk.sync_extents_dir()?;
        }
        crash_point();
        tx.set_durability(Durability::Immediate);
        let (durable, replaced) = {
            let mut state = self.state();
            assert!(state.fresh.values().all(|is_synced| *is_synced));
            // From here on a durable change names them.
            state.fresh.clear();
            state.waiting_since = None;
            state.is_freeing = !state.replaced.is_empty();
            (state.committed, std::mem::take(&mut state.replaced))
        };
        tx.commit().map_err(map_redb)?;
        crash_point();
        let mut state = self.state();
        assert!(durable >= state.durable);
        state.durable = durable;
        state.rounds += 1;
        Ok(replaced)
    }

    /// Sync the extents that are not, and return how many there were.
    fn sync_fresh(&self, disk: &Disk) -> Result<usize> {
        let waiting: Vec<PathBuf> = {
            let state = self.state();
            let fresh = state.fresh.iter();
            fresh
                .filter(|(_, is_synced)| !**is_synced)
                .map(|(file, _)| file.clone())
                .collect()
        };
        // One that was replaced meanwhile is gone.
        let is_needed = |file: &Path| self.state().fresh.contains_key(file);
        disk.sync_extents(&waiting, is_needed)?;
        let mut state = self.state();
        state.synced += waiting.len() as u64;
        for file in &waiting {
            if let Some(is_synced) = state.fresh.get_mut(file) {
                *is_synced = true;
            }
        }
        Ok(waiting.len())
    }

    /// What the thread does: start a round for changes that nobody waits for, once they are old
    /// enough or there are many.
    fn work(&self) {
        let mut has_failed = false;
        let mut state = self.state();
        while !state.stop {
            let Some(since) = state.waiting_since else {
                state.is_idle = true;
                let woken = self.changed.wait(state);
                state = woken.unwrap_or_else(PoisonError::into_inner);
                state.is_idle = false;
                continue;
            };
            let left = state.delay.saturating_sub(since.elapsed());
            let is_due = state.has_backlog(STORE_SYNC_AT_CHANGES, STORE_SYNC_AT_EXTENTS);
            if is_due || left.is_zero() {
                drop(state);
                // Another program may be filling the volume, and would take what is kept, too.
                let synced = self.sync_if_room(false);
                has_failed = synced.is_err_and(|error| self.pause_after(&error, has_failed));
                state = self.state();
            } else {
                let woken = self.changed.wait_timeout(state, left);
                state = woken.unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }

    /// Wait before the next round. A reason that lasts is logged once. Returns that there is one.
    fn pause_after(&self, error: &SpaceError, was_failing: bool) -> bool {
        if was_failing {
            debug!(%error, "changes of the local store are still not on the disk");
        } else {
            warn!(%error, "changes of the local store are not on the disk yet");
        }
        let state = self.state();
        let goes_on = |state: &mut State| !state.stop;
        if state.failure.is_some() {
            // There is nothing left to do but to end.
            drop(self.changed.wait_while(state, goes_on));
        } else {
            let pause = state.delay;
            drop(self.changed.wait_timeout_while(state, pause, goes_on));
        }
        true
    }
}

#[cfg(test)]
mod tests;

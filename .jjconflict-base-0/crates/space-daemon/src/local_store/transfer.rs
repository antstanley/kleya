//! Moving the local store to another place.
//!
//! At every moment the record names one whole store, or a place without one. The numbers of the
//! steps are those of "Moving the local store" in `05-loopback-nfs-and-recovery.md`.

use super::{
    settle::{refused, row_without_store, set_leftover, Row},
    store_in,
    target::{Found, Target},
    volume::volume_of,
    StoreDir, Wish, LOCK_FILE,
};
use crate::local_store::Setting;
use kleya_ipc::store_place::{has_store_in, quoted, ChosenPlace, StoreLocation, StorePlace};
use space_core::{
    model::{SpaceIpcResponse, StoreMoveState, StoreVolume, LOCAL_STORE_RECORD_FILE},
    Result, SpaceError,
};
use space_nfs::{crash_point, full_disk_point, limits::STORE_RESERVE_BYTES, storage::StoreFiles};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, ErrorKind},
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Why a move ends before the new place counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Somebody does not want it any more. Nothing is left of the copy.
    Cancelled,
    /// The daemon ends, and does not wait. The next start deletes what is left.
    Ending,
}

#[derive(Debug)]
struct Shown {
    state: StoreMoveState,
    store_dir: String,
    done_bytes: u64,
    total_bytes: u64,
    volume: Option<StoreVolume>,
    leftover: Option<String>,
    stop: Option<Stop>,
    /// Whether the new place may count, so that the move is not stopped any more.
    has_switched: bool,
    /// Whether a thread may write to one of the places now.
    is_working: bool,
}

#[cfg(test)]
pub(crate) type OnState = Box<dyn Fn(&Progress, StoreMoveState) + Send + Sync>;

/// How far a move is, for whoever asks meanwhile, and whether it is to go on.
pub(crate) struct Progress {
    shown: Mutex<Shown>,
    /// Cancelled by the first [`Self::stop`].
    was_asked_to_stop: CancellationToken,
    /// Called when a state begins.
    #[cfg(test)]
    pub(crate) on_state: OnState,
}

pub(crate) fn stopped() -> SpaceError {
    SpaceError::Io(io::Error::new(
        ErrorKind::Interrupted,
        "the move of the local store was stopped",
    ))
}

impl Progress {
    /// Begin with `store_dir`, the place that counts.
    pub(crate) fn new(store_dir: String) -> Self {
        Self {
            shown: Mutex::new(Shown {
                state: StoreMoveState::Checking,
                store_dir,
                done_bytes: 0,
                total_bytes: 0,
                volume: None,
                leftover: None,
                stop: None,
                has_switched: false,
                is_working: false,
            }),
            was_asked_to_stop: CancellationToken::new(),
            #[cfg(test)]
            on_state: Box::new(|_, _| {}),
        }
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn answer(&self) -> SpaceIpcResponse {
        let shown = self.shown();
        SpaceIpcResponse::StoreMove {
            state: shown.state,
            store_dir: shown.store_dir.clone(),
            done_bytes: shown.done_bytes,
            total_bytes: shown.total_bytes,
            volume: shown.volume.clone(),
            leftover: shown.leftover.clone(),
        }
    }

    /// Ask for an end. The first reason counts. Does nothing once the new place may count.
    pub(crate) fn stop(&self, why: Stop) {
        self.shown().stop.get_or_insert(why);
        self.was_asked_to_stop.cancel();
    }

    /// Return once the move is to end while it only waits for its turn. It then never works, and
    /// nothing was changed. Does not return if a thread works, which notices the stop itself.
    pub(crate) async fn stopped_before_work(&self) {
        self.was_asked_to_stop.cancelled().await;
        let is_idle = {
            let shown = self.shown();
            !shown.is_working && !shown.has_switched
        };
        if !is_idle {
            std::future::pending::<()>().await;
        }
    }

    /// Why the move has ended early, if it has.
    pub(crate) fn stopped_by(&self) -> Option<Stop> {
        let shown = self.shown();
        shown.stop.filter(|_| !shown.has_switched)
    }

    pub(crate) fn show(&self, state: StoreMoveState) {
        let mut shown = self.shown();
        if state == StoreMoveState::Comparing {
            shown.done_bytes = 0;
        }
        shown.state = state;
        drop(shown);
        #[cfg(test)]
        (self.on_state)(self, state);
    }

    /// Whether a thread may write to one of the places now. Once this is `false` after a stop, it
    /// stays so.
    pub(crate) fn is_working(&self) -> bool {
        self.shown().is_working
    }

    /// Fail if the move is to end. Otherwise it works until [`Self::end_work`].
    pub(crate) fn begin_work(&self) -> Result<()> {
        let mut shown = self.shown();
        if shown.stop.is_some() {
            return Err(stopped());
        }
        shown.is_working = true;
        Ok(())
    }

    fn end_work(&self) {
        self.shown().is_working = false;
    }

    /// Fail if the move is to end.
    fn go_on(&self) -> Result<()> {
        self.stopped_by().map_or(Ok(()), |_| Err(stopped()))
    }

    fn advance(&self, bytes: u64) -> Result<()> {
        let mut shown = self.shown();
        // A file that has grown since it was listed fails the copy at its end.
        let done = shown.done_bytes.saturating_add(bytes);
        shown.done_bytes = done.min(shown.total_bytes);
        drop(shown);
        self.go_on()
    }

    /// From here on nothing stops the move, because the new place may count.
    fn switch(&self) -> Result<()> {
        let mut shown = self.shown();
        if shown.stop.is_some() {
            return Err(stopped());
        }
        shown.has_switched = true;
        Ok(())
    }

    fn has_switched(&self) -> bool {
        self.shown().has_switched
    }

    fn leave(&self, place: &Path) {
        self.shown().leftover = Some(place.display().to_string());
    }
}

impl StoreDir {
    /// Move the store to the place that `dir`, the setting, names. Without a store, that place
    /// is only recorded.
    ///
    /// The daemon holds the lock of the Space and has not opened the store. If this fails, the
    /// old store counts, unless the message names both.
    pub(crate) fn transfer(&self, dir: Option<&Path>, progress: &Progress) -> Result<()> {
        progress.begin_work()?;
        let moved = self.carry_over(dir, progress);
        progress.end_work();
        moved
    }

    fn carry_over(&self, dir: Option<&Path>, progress: &Progress) -> Result<()> {
        progress.show(StoreMoveState::Checking);
        let (setting, is_open) = (Setting::Is(dir), false);
        let settled = self.settle(Wish { setting, is_open })?;
        progress.shown().store_dir = settled.place.display().to_string();
        if settled.agrees() {
            progress.shown().volume = settled.volume;
        } else if let Err(err) = self.bring_over(dir, progress) {
            if !progress.has_switched() && progress.stopped_by() != Some(Stop::Ending) {
                progress.show(StoreMoveState::Deleting);
                if let Err(left) = self.tidy() {
                    warn!(error = %left, "an unfinished copy of the local store is left");
                }
            }
            return Err(err);
        }
        self.name_leftover(progress)
    }

    /// Say which old store could not be deleted, if there is one.
    fn name_leftover(&self, progress: &Progress) -> Result<()> {
        let left = self.location()?.and_then(|location| location.leftover);
        if let Some(left) = left {
            progress.leave(&self.deletable(&left));
        }
        Ok(())
    }

    /// What the user can delete of an old store. The default place also has the lock, the lease
    /// marks and the record that names the new place.
    fn deletable(&self, old: &StorePlace) -> PathBuf {
        let place = self.path_of(old);
        if old.is_default() {
            store_in(&place)
        } else {
            place
        }
    }

    /// Fail if a daemon of an earlier version, which goes by another lock, has come to use `place`
    /// since `had_lock` was looked up. The copy may be torn then, or lack an edit.
    fn check_not_used(place: &Path, had_lock: bool) -> Result<()> {
        // Its lock is held if there was one.
        if had_lock || !place.join(LOCK_FILE).exists() {
            return Ok(());
        }
        Err(refused(format!(
            "a kleya-spaced of an earlier version has used {} meanwhile. The local store stays \
             there. Repeat the command once the Space is unmounted with that version",
            quoted(place)
        )))
    }

    fn bring_over(&self, dir: Option<&Path>, progress: &Progress) -> Result<()> {
        let target = self.empty_target(dir)?;
        let recorded = self.location()?;
        let mut location = recorded.unwrap_or(StoreLocation::new(StorePlace::DEFAULT));
        let old = self.path_of(&location.current);
        let from = store_in(&old);
        // An older daemon would go on writing to what is copied here.
        self.hold_place(&old, false)?;
        let had_lock = location.current.is_default() || old.join(LOCK_FILE).exists();
        // Step 1
        let files = StoreFiles::of(&from)?;
        let volume = volume_of(&self.above(&target))?;
        check_room(files.bytes(), &volume)?;
        {
            let mut shown = progress.shown();
            (shown.total_bytes, shown.volume) = (files.bytes(), Some(volume));
        }
        progress.go_on()?;
        // Steps 2 to 4
        let place = self.begin_place(&mut location, target, progress)?;
        let to = self.path_of(&place);
        copy_store(files, &from, &store_in(&to), progress)?;
        Self::check_not_used(&old, had_lock)?;
        // Step 5
        progress.switch()?;
        let old = std::mem::replace(&mut location.current, place);
        location.leftover = Some(old);
        self.write_location(&location)
            .map_err(|err| both_kept(&err, &from, &to))?;
        progress.shown().store_dir = to.display().to_string();
        info!(place = %to.display(), "moved the local store");
        // Steps 6 and 7. The new store counts, whatever becomes of the old one.
        progress.show(StoreMoveState::Deleting);
        if let Err(err) = self.tidy() {
            warn!(error = %err, "the old local store was not deleted");
        }
        self.release_place();
        Ok(())
    }

    /// A directory on the volume of the new place.
    fn above(&self, target: &Target) -> PathBuf {
        match target {
            Target::At { path, .. } => {
                let path = Path::new(path);
                path.parent().unwrap_or(path).to_owned()
            }
            _ => self.default_place(),
        }
    }

    /// The place that `dir` names, if a store can be copied there.
    fn empty_target(&self, dir: Option<&Path>) -> Result<Target> {
        let find = || Target::find(self.state_dir(), self.space(), dir);
        let mut target = find();
        if let Target::At {
            path,
            found: Found::Earlier { has_store: false },
        } = &target
        {
            self.clear_earlier(Path::new(path))?;
            target = find();
        }
        match row_without_store(target) {
            Row::UseEmpty(target) => Ok(target),
            Row::Refused(reason) => Err(refused(reason)),
            _ => Err(changes()),
        }
    }

    /// Bring what an earlier version has left in `place`, which has no store, to the state
    /// directory. The place is empty then. Every step can be repeated.
    pub(super) fn clear_earlier(&self, place: &Path) -> Result<()> {
        let lock = self.lock_earlier(place)?;
        // Until then an older daemon could begin one.
        if has_store_in(place)? {
            return Err(changes());
        }
        self.check_same_space(place)?;
        self.bring_records(place)?;
        super::delete_store_in(place)?;
        fs::remove_file(place.join(LOCK_FILE))?;
        File::open(place)?.sync_all()?;
        drop(lock);
        crash_point();
        Ok(())
    }

    /// Steps 2 and 3: record the new place as a leftover, and then make it.
    fn begin_place(
        &self,
        location: &mut StoreLocation,
        target: Target,
        progress: &Progress,
    ) -> Result<StorePlace> {
        if let Some(forgotten) = &location.leftover {
            // There is room for one entry only.
            progress.leave(&self.deletable(forgotten));
        }
        let place = match target {
            Target::At { path, .. } => StorePlace::Chosen(ChosenPlace {
                path,
                place_id: super::new_place_id()?,
            }),
            _ => StorePlace::DEFAULT,
        };
        set_leftover(location, Some(place.clone()));
        self.write_location(location)?;
        match &place {
            StorePlace::Chosen(chosen) => super::make_place(chosen)?,
            // What an interrupted creation or deletion has left there is no store.
            StorePlace::Default(_) => super::delete_store_in(&self.default_place())?,
        }
        Ok(place)
    }
}

fn changes() -> SpaceError {
    let why = "the new place of the local store changes while it is looked at; repeat the command";
    refused(why.into())
}

/// Step 4. The record comes last, because whatever has one is a whole store.
fn copy_store(mut files: StoreFiles, from: &Path, to: &Path, progress: &Progress) -> Result<()> {
    full_disk_point()?;
    DirBuilder::new().mode(0o700).create(to)?;
    crash_point();
    let record = files.split_off(LOCAL_STORE_RECORD_FILE);
    let advance = |bytes| progress.advance(bytes);
    progress.show(StoreMoveState::Copying);
    files.copy(from, to, &advance)?;
    super::sync_names_of(to)?;
    progress.show(StoreMoveState::Comparing);
    files.compare(to, &advance)?;
    // It is so small that nobody has to see how far it is.
    let quietly = |_| progress.go_on();
    record.copy(from, to, &quietly)?;
    super::sync_names_of(to)?;
    record.compare(to, &quietly)?;
    let mut shown = progress.shown();
    shown.done_bytes = shown.total_bytes;
    Ok(())
}

/// Fail unless the volume has room for `bytes`, and keeps what a store in use needs.
fn check_room(bytes: u64, volume: &StoreVolume) -> Result<()> {
    if bytes.saturating_add(STORE_RESERVE_BYTES) <= volume.available_bytes {
        return Ok(());
    }
    Err(SpaceError::Io(io::Error::new(
        ErrorKind::StorageFull,
        format!(
            "there is too little room on volume {}: the local store has {bytes} bytes, \
             {STORE_RESERVE_BYTES} have to stay free, and there are {}. Nothing was changed",
            quoted(Path::new(&volume.mountpoint)),
            volume.available_bytes
        ),
    )))
}

fn both_kept(err: &SpaceError, from: &Path, to: &Path) -> SpaceError {
    SpaceError::Io(io::Error::other(format!(
        "the new place of the local store could not be recorded for certain: {err}. Both stores \
         are whole and were kept, at {} and {}. Repeat the command, which settles it",
        quoted(from),
        quoted(to)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_needs_room_for_itself_and_the_reserve() {
        let volume = |available_bytes| StoreVolume {
            mountpoint: "/disk".into(),
            file_system: "xfs".into(),
            available_bytes,
            ignores_owners: false,
        };
        let needed = 1_000 + STORE_RESERVE_BYTES;
        for (available, has_room) in [(needed - 1, false), (needed, true), (needed + 1, true)] {
            assert_eq!(check_room(1_000, &volume(available)).is_ok(), has_room);
        }
        let said = check_room(1_000, &volume(5)).unwrap_err().to_string();
        assert!(said.contains("'/disk'") && said.contains(" 5"), "{said}");
        assert!(check_room(u64::MAX, &volume(u64::MAX - 1)).is_err());
    }

    #[test]
    fn a_move_is_stopped_only_before_the_new_place_counts() {
        let progress = Progress::new("/a".into());
        progress.go_on().unwrap();
        progress.stop(Stop::Cancelled);
        progress.stop(Stop::Ending);
        assert_eq!(progress.stopped_by(), Some(Stop::Cancelled));
        assert!(progress.go_on().is_err() && progress.switch().is_err());

        let progress = Progress::new("/a".into());
        progress.switch().unwrap();
        progress.stop(Stop::Cancelled);
        assert_eq!(progress.stopped_by(), None);
        progress.go_on().unwrap();
    }
}

//! Deleting a place where nothing counts any more, and giving up one that is gone.

use super::{delete_store_in, remove_marker, settle::refused, target, StoreDir, LOCK_FILE};
use crate::run::lock_in;
use kleya_ipc::store_place::{
    has_store_in, store_in, ChosenPlace, Missing, StoreLocation, StorePlace,
};
use nix::fcntl::Flock;
use space_core::{Result, SpaceError};
use space_nfs::{crash_point, EncryptedLocalStore};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tracing::{info, warn};

/// What becomes of the entry of a leftover.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    /// Nothing is left there, or it is not this host's to delete.
    Drop,
    /// It cannot be deleted now.
    Keep,
}

impl StoreDir {
    /// Whether the record names a place that has to be deleted.
    pub(crate) fn has_leftover(&self) -> bool {
        self.location()
            .is_ok_and(|location| location.is_some_and(|location| location.leftover.is_some()))
    }

    /// Delete what an interrupted change of the place has left, before a store is opened.
    pub(crate) fn tidy(&self) -> Result<()> {
        match self.location()? {
            Some(location) => self.clear_leftover(location).map(drop),
            None => Ok(()),
        }
    }

    /// Delete the `leftover` of `location`, unless it may be the only store that is left.
    ///
    /// Fails if the record cannot be written again, or a store at the default place cannot be
    /// deleted. Nothing may be opened then: the first could go back to the old store after a
    /// power failure, and the second would soon be another store.
    pub(super) fn clear_leftover(&self, mut location: StoreLocation) -> Result<StoreLocation> {
        let Some(leftover) = location.leftover.clone() else {
            return Ok(location);
        };
        let Ok(has_store) = self.look_at(&location.current) else {
            // The old store may be the only one.
            return Ok(location);
        };
        // A sync that has failed can report success the next time, so the file is made anew.
        self.write_location(&location)?;
        let current = store_in(&self.path_of(&location.current));
        let entry = match &leftover {
            StorePlace::Default(_) => {
                let old = self.default_place();
                if has_store_in(&old)? && !(has_store && is_same_store(&store_in(&old), &current)?)
                {
                    // An earlier version may have used it, so both count until the user decides.
                    return Ok(location);
                }
                delete_store_in(&old)?;
                Entry::Drop
            }
            StorePlace::Chosen(old) => {
                let held = self.take_hold_of(Path::new(&old.path));
                delete_chosen(old, &current, held)
            }
        };
        if entry == Entry::Drop {
            location.leftover = None;
            self.write_location(&location)?;
        }
        Ok(location)
    }

    /// Give up the store, as the user has agreed to. Returns whether it was deleted, which it is
    /// not if its place is missing.
    pub(crate) fn discard(&self) -> Result<bool> {
        let recorded = self.location()?;
        let Some(location) = recorded else {
            return delete_store_in(&self.default_place()).map(|()| true);
        };
        if self.look_at(&location.current).is_err() {
            self.give_up(&location)?;
            return Ok(false);
        }
        self.hold_place(&self.path_of(&location.current), false)?;
        let location = self.clear_leftover(location)?;
        let is_default = location.current.is_default();
        if !is_default && has_store_in(&self.default_place())? {
            if has_store_in(&self.path_of(&location.current))? {
                return Err(refused(self.two_stores_default(&location.current)));
            }
            return delete_store_in(&self.default_place()).map(|()| true);
        }
        delete_store_in(&self.path_of(&location.current)).map(|()| true)
    }

    /// Forget a place that is missing. If the old store of a move is still whole, it counts again.
    fn give_up(&self, location: &StoreLocation) -> Result<()> {
        let old = location
            .leftover
            .clone()
            .filter(|old| self.look_at(old) == Ok(true));
        let mut kept = StoreLocation::new(old.unwrap_or(StorePlace::DEFAULT));
        kept.takeover.clone_from(&location.takeover);
        warn!(
            place = %self.path_of(&location.current).display(),
            "gave up the local store at a place that is missing"
        );
        self.write_location(&kept)?;
        self.release_place();
        Ok(())
    }
}

/// Whether two stores have the same database, byte for byte.
fn is_same_store(a: &Path, b: &Path) -> Result<bool> {
    EncryptedLocalStore::has_same_database(a, b)
}

/// `held` is the lock of an earlier version there, if this daemon has it already.
fn delete_chosen(old: &ChosenPlace, current: &Path, held: Option<Flock<File>>) -> Entry {
    let place = Path::new(&old.path);
    match old.look() {
        Ok(has_store) => {
            // An earlier version could have used it, because it knows no marker.
            let was_shared = place.join(LOCK_FILE).exists();
            let is_free = was_shared && held.is_none();
            let _lock = match is_free.then(|| lock_in(place)).transpose() {
                Ok(lock) => lock.or(held),
                Err(err) => {
                    warn!(place = %old.path, error = %err, "an old local store is still in use");
                    return Entry::Keep;
                }
            };
            let is_same = || is_same_store(&store_in(place), current).unwrap_or(false);
            if was_shared && has_store && !is_same() {
                warn!(place = %old.path, "an old local store was used again and is not deleted");
                return Entry::Drop;
            }
            match delete_place(place) {
                Ok(()) => {
                    info!(place = %old.path, "deleted what was left of an old local store");
                    Entry::Drop
                }
                Err(err) => {
                    warn!(place = %old.path, error = %err, "an old local store was not deleted");
                    Entry::Keep
                }
            }
        }
        Err(Missing::Absent) if !target::has_dir_above(place) => {
            warn!(place = %old.path, "an old local store cannot be reached, and is not deleted");
            Entry::Keep
        }
        // A crash can leave a directory without its marker, and an empty one is nobody's store.
        Err(Missing::Absent) if !place.exists() => {
            warn!(
                place = %old.path,
                "nothing is at the place of an old local store; if it is on a disk that is not \
                 connected, delete it there"
            );
            Entry::Drop
        }
        Err(Missing::Absent | Missing::Unfit(_)) if target::is_empty(place) => {
            let _ = fs::remove_file(place.join("place.json.tmp"));
            let _ = fs::remove_dir(place);
            Entry::Drop
        }
        Err(Missing::Silent) => {
            warn!(place = %old.path, "an old local store does not answer, and is not deleted");
            Entry::Keep
        }
        Err(Missing::Absent | Missing::Unfit(_)) => {
            warn!(
                place = %old.path,
                "what is at the place of an old local store is not known, and is not deleted"
            );
            Entry::Drop
        }
    }
}

/// Delete the store, its marker and its directory, in this order.
fn delete_place(place: &Path) -> Result<()> {
    delete_store_in(place)?;
    match fs::remove_file(place.join(LOCK_FILE)) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
        _ => crash_point(),
    }
    remove_marker(place)?;
    crash_point();
    match fs::remove_dir(place) {
        // Somebody has put a file there, which is not deleted.
        Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => {}
        removed => removed?,
    }
    crash_point();
    Ok(())
}

/// Path of a place as text, which every recorded one is.
pub(super) fn text_of(place: &Path) -> Result<String> {
    let text = PathBuf::from(place).into_os_string().into_string();
    text.map_err(|_| SpaceError::Validation {
        reason: "the path of the local store is not valid UTF-8".into(),
    })
}

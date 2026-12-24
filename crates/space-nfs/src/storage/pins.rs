//! Extents that a snapshot under way still has to read.
//!
//! A change of a file writes new extents and deletes the ones that it replaces. While a snapshot
//! is read, the replaced ones that it needs stay on disk, so that it contains the files as they
//! were when it was begun, and no program waits for it. They are deleted once their file has been
//! read, or when the snapshot is done with.
//!
//! No row of the database names a replaced extent. One that a crash leaves behind is removed when
//! the store is next opened.

use super::EncryptedLocalStore;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// An extent file that a transaction has replaced.
pub(super) struct Replaced {
    pub(super) ino: u64,
    pub(super) version: u64,
    pub(super) path: PathBuf,
}

struct Pin {
    /// Files that are still to be read, or `None` for all of them.
    files: Option<BTreeSet<u64>>,
    /// Extents of this version or a later one are not part of the snapshot.
    end_version: u64,
    /// Replaced extents that are kept for this pin.
    kept: Vec<Replaced>,
    /// The space was needed for something else, so nothing is kept any more.
    is_broken: bool,
}

impl Pin {
    fn needs(&self, replaced: &Replaced) -> bool {
        let wants = |files: &BTreeSet<u64>| files.contains(&replaced.ino);
        !self.is_broken
            && replaced.version < self.end_version
            && self.files.as_ref().is_none_or(wants)
    }
}

/// The pins of one store.
#[derive(Default)]
pub(super) struct Pins(Mutex<State>);

#[derive(Default)]
struct State {
    pins: BTreeMap<u64, Pin>,
    next_id: u64,
}

impl State {
    /// Keep `replaced` for a pin that needs it, or return it to be deleted.
    fn keep(&mut self, replaced: Replaced) -> Option<Replaced> {
        match self.pins.values_mut().find(|pin| pin.needs(&replaced)) {
            Some(pin) => {
                pin.kept.push(replaced);
                None
            }
            None => Some(replaced),
        }
    }
}

impl Pins {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep those of `replaced` that a snapshot needs, and return the others.
    pub(super) fn keep(&self, replaced: Vec<Replaced>) -> Vec<Replaced> {
        let mut state = self.state();
        if state.pins.is_empty() {
            return replaced;
        }
        let rest = replaced.into_iter();
        rest.filter_map(|extent| state.keep(extent)).collect()
    }

    /// Change a pin, and return the extents that no pin needs any more.
    fn change(&self, id: u64, change: impl FnOnce(&mut Pin)) -> Vec<Replaced> {
        let mut state = self.state();
        let Some(pin) = state.pins.get_mut(&id) else {
            return Vec::new();
        };
        change(pin);
        let kept = std::mem::take(&mut pin.kept);
        // Another snapshot may need what this one has kept.
        let rest = kept.into_iter();
        rest.filter_map(|extent| state.keep(extent)).collect()
    }
}

/// Keeps the extents of files as they were when it was made, until each has been read.
pub struct ExtentPin {
    store: Arc<EncryptedLocalStore>,
    id: u64,
}

impl ExtentPin {
    /// Files whose extents are needed, now that they are known.
    pub fn narrow(&self, files: BTreeSet<u64>) {
        let released = self.store.pins.change(self.id, |pin| {
            pin.files = Some(files);
        });
        self.store.delete_extents(released);
    }

    /// Give up the extents of a file that has been read.
    pub fn release(&self, ino: u64) {
        let released = self.store.pins.change(self.id, |pin| {
            if let Some(files) = &mut pin.files {
                files.remove(&ino);
            }
        });
        self.store.delete_extents(released);
    }

    /// No extent that is written from now on belongs to the snapshot.
    pub(super) fn end_at(&self, version: u64) {
        let released = self.store.pins.change(self.id, |pin| {
            pin.end_version = version;
        });
        self.store.delete_extents(released);
    }
}

impl Drop for ExtentPin {
    fn drop(&mut self) {
        // As if every file had been read.
        self.narrow(BTreeSet::new());
        let removed = self.store.pins.state().pins.remove(&self.id);
        assert!(removed.is_none_or(|pin| pin.kept.is_empty()));
    }
}

impl EncryptedLocalStore {
    /// Keep every extent that exists now.
    pub(super) fn pin_extents(self: &Arc<Self>) -> ExtentPin {
        let mut state = self.pins.state();
        let id = state.next_id;
        state.next_id += 1;
        let pin = Pin {
            files: None,
            end_version: u64::MAX,
            kept: Vec::new(),
            is_broken: false,
        };
        state.pins.insert(id, pin);
        drop(state);
        ExtentPin {
            store: Arc::clone(self),
            id,
        }
    }

    /// Delete what is kept for snapshots, because the volume is full. The files that it belonged
    /// to are then read as they are, and no program can change them meanwhile. Returns whether
    /// there was anything.
    pub fn give_up_pinned(&self) -> bool {
        let mut released = Vec::new();
        for pin in self.pins.state().pins.values_mut() {
            if !pin.kept.is_empty() {
                pin.is_broken = true;
                released.append(&mut pin.kept);
            }
        }
        let has_any = !released.is_empty();
        self.delete_extents(released);
        has_any
    }

    /// Number of replaced extents that are kept for snapshots.
    #[must_use]
    pub fn pinned_extents(&self) -> usize {
        let state = self.pins.state();
        state.pins.values().map(|pin| pin.kept.len()).sum()
    }

    /// Delete extent files that no row names. A reader that has looked one up is waited for.
    pub(super) fn delete_extents(&self, extents: Vec<Replaced>) {
        if extents.is_empty() {
            return;
        }
        // A reader that has looked an extent up holds this lock until it has read the file.
        let _no_readers = self.extents_in_use.write();
        for extent in extents {
            match fs::remove_file(&extent.path) {
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    tracing::warn!(%error, "a replaced extent stays until the store opens again");
                }
                _ => {}
            }
            crate::crash_point();
        }
    }
}

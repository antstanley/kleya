//! When the edits were made that no snapshot has been begun for. They are kept in memory only, by
//! a clock that nobody can set, and decide when a workspace is flushed.

use super::SpaceVfs;
use crate::storage::EditMark;
use space_core::model::WorkspaceName;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{sync::Notify, time::Instant};

/// Times of the first and the last edit since the last snapshot of a workspace was begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditTimes {
    /// The oldest edit that waits.
    pub first: Instant,
    /// The newest one.
    pub last: Instant,
}

#[derive(Default)]
pub(super) struct EditClock {
    times: Mutex<BTreeMap<WorkspaceName, EditTimes>>,
    signal: Mutex<Option<Arc<Notify>>>,
}

impl EditClock {
    fn times(&self) -> MutexGuard<'_, BTreeMap<WorkspaceName, EditTimes>> {
        self.times.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a stored change with these marks.
    pub(super) fn note<'a>(&self, marks: impl IntoIterator<Item = &'a EditMark>) {
        let now = Instant::now();
        let mut begins = false;
        for mark in marks {
            let EditMark::Workspace(workspace) = mark else {
                continue;
            };
            let mut times = self.times();
            if let Some(edits) = times.get_mut(workspace) {
                edits.last = now;
            } else {
                let edits = EditTimes {
                    first: now,
                    last: now,
                };
                times.insert(workspace.clone(), edits);
                begins = true;
            }
        }
        if begins {
            let signal = self.signal.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(signal) = signal.as_ref() {
                signal.notify_one();
            }
        }
    }

    /// Forget the edits that a snapshot contains.
    pub(super) fn forget(&self, workspace: &WorkspaceName) {
        self.times().remove(workspace);
    }
}

impl SpaceVfs {
    /// Edits of `workspace` that this process has stored and no snapshot was begun for. `None`
    /// does not mean that there are none: an earlier process may have left some.
    pub fn edit_times(&self, workspace: &WorkspaceName) -> Option<EditTimes> {
        self.edit_clock.times().get(workspace).copied()
    }

    /// Notify `signal` of the first edit of a workspace after each snapshot.
    pub fn signal_edits(&self, signal: Arc<Notify>) {
        let current = self.edit_clock.signal.lock();
        *current.unwrap_or_else(PoisonError::into_inner) = Some(signal);
    }
}

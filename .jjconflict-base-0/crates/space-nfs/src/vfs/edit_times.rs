//! When the edits were made that no snapshot has been begun for. They are kept in memory only, by
//! a clock that nobody can set, and decide when a workspace is flushed.

use super::SpaceVfs;
use crate::storage::EditMark;
use space_core::model::{UnpublishedArea, WorkspaceName};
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

/// Whether a snapshot of a workspace can take up the changes of `area`. Those of the shared
/// slices take up every one.
fn is_contributed(area: UnpublishedArea) -> bool {
    matches!(area, UnpublishedArea::Repo | UnpublishedArea::Artifacts)
}

/// Whom to notify of the first edits after a snapshot.
struct Signals {
    edits: Arc<Notify>,
    /// Notified of changes of shared areas only.
    areas: Arc<Notify>,
}

#[derive(Default)]
pub(super) struct EditClock {
    times: Mutex<BTreeMap<EditMark, EditTimes>>,
    signals: Mutex<Option<Signals>>,
}

impl EditClock {
    fn times(&self) -> MutexGuard<'_, BTreeMap<EditMark, EditTimes>> {
        self.times.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a stored change with these marks.
    pub(super) fn note<'a>(&self, marks: impl IntoIterator<Item = &'a EditMark>) {
        let now = Instant::now();
        let (mut begins, mut has_area) = (false, false);
        for mark in marks {
            let mut times = self.times();
            if let Some(edits) = times.get_mut(mark) {
                edits.last = now;
            } else {
                let edits = EditTimes {
                    first: now,
                    last: now,
                };
                times.insert(mark.clone(), edits);
                begins = true;
                has_area |= matches!(mark, EditMark::Area(_));
            }
        }
        if begins {
            let signals = self.signals.lock();
            let signals = signals.unwrap_or_else(PoisonError::into_inner);
            if let Some(signals) = signals.as_ref() {
                signals.edits.notify_one();
                if has_area {
                    signals.areas.notify_one();
                }
            }
        }
    }

    /// Forget the edits that a snapshot of `workspace` contains, which may have the shared areas.
    pub(super) fn forget(&self, workspace: &WorkspaceName, has_areas: bool) {
        let mut times = self.times();
        times.retain(|mark, _| match mark {
            EditMark::Workspace(edited) => edited != workspace,
            EditMark::Area(area) => !(has_areas && is_contributed(*area)),
        });
    }

    /// Forget the changes that snapshots of the shared slices contain.
    pub(super) fn forget_areas(&self) {
        self.times()
            .retain(|mark, _| matches!(mark, EditMark::Workspace(_)));
    }

    /// Times of the edits whose marks `counts`.
    fn of(&self, counts: impl Fn(&EditMark) -> bool) -> Option<EditTimes> {
        let times = self.times();
        let counted = times.iter().filter(|(mark, _)| counts(mark));
        counted.map(|(_, edits)| *edits).reduce(|a, b| EditTimes {
            first: a.first.min(b.first),
            last: a.last.max(b.last),
        })
    }
}

impl SpaceVfs {
    /// Edits of `workspace` that this process has stored and no snapshot was begun for, together
    /// with those of the shared areas if `with_areas` says so. `None` does not mean that there are
    /// none: an earlier process may have left some.
    pub fn edit_times(&self, workspace: &WorkspaceName, with_areas: bool) -> Option<EditTimes> {
        self.edit_clock.of(|mark| match mark {
            EditMark::Workspace(edited) => edited == workspace,
            EditMark::Area(area) => with_areas && is_contributed(*area),
        })
    }

    /// Changes of the shared areas that this process has stored and no snapshot of the shared
    /// slices was begun for.
    pub fn area_edit_times(&self) -> Option<EditTimes> {
        self.edit_clock.of(|mark| matches!(mark, EditMark::Area(_)))
    }

    /// Notify `edits` of the first edit of a workspace or area after each snapshot, and `areas` of
    /// those of areas.
    pub fn signal_edits(&self, edits: Arc<Notify>, areas: Arc<Notify>) {
        let current = self.edit_clock.signals.lock();
        *current.unwrap_or_else(PoisonError::into_inner) = Some(Signals { edits, areas });
    }
}

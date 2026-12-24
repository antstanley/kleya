//! Marks in the local store that say what exists on this host only.

use serde::{Deserialize, Serialize};
use space_core::model::{UnpublishedArea, WorkspaceName};
use std::collections::{BTreeMap, BTreeSet};

/// Whether a workspace has edits that no confirmed snapshot contains.
///
/// | From \ Event | Edit | Capture | Confirm |
/// |---|---|---|---|
/// | `Clean` | `Edited` | `Clean` | `Clean` |
/// | `Edited` | `Edited` | `Captured` | `Edited` |
/// | `Captured` | `Edited` | `Captured` | `Clean` |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditState {
    /// Everything is in the last confirmed snapshot.
    Clean,
    /// There are edits that no snapshot was begun for.
    Edited,
    /// Every edit is in the snapshot that was begun last, and that is not confirmed yet.
    Captured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct WorkspaceEdits {
    state: EditState,
    /// Content changed after this time is in no confirmed snapshot.
    stored_until_ns: u64,
}

/// Which workspaces have unflushed edits, and which areas clients have written to that are never
/// uploaded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditLedger {
    workspaces: BTreeMap<WorkspaceName, WorkspaceEdits>,
    unpublished: BTreeSet<UnpublishedArea>,
}

/// What a change by a client has to mark.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum EditMark {
    /// An edit in the part of a workspace that its snapshots contain.
    Workspace(WorkspaceName),
    /// A change in an area that stays on this host.
    Area(UnpublishedArea),
}

impl EditLedger {
    /// Note a change by a client, and return whether that changes any mark.
    pub fn mark(&mut self, mark: &EditMark) -> bool {
        match mark {
            EditMark::Area(area) => self.unpublished.insert(*area),
            EditMark::Workspace(workspace) => {
                let never_flushed = WorkspaceEdits {
                    state: EditState::Clean,
                    stored_until_ns: 0,
                };
                let entry = self.workspaces.entry(workspace.clone());
                let edits = entry.or_insert(never_flushed);
                std::mem::replace(&mut edits.state, EditState::Edited) != EditState::Edited
            }
        }
    }

    /// Begin a snapshot that contains every edit so far, and return whether that changes a mark.
    pub fn capture(&mut self, workspace: &WorkspaceName) -> bool {
        match self.workspaces.get_mut(workspace) {
            Some(edits) if edits.state == EditState::Edited => {
                edits.state = EditState::Captured;
                true
            }
            _ => false,
        }
    }

    /// Note that the snapshot begun at `captured_ns` is stored for good. Edits made since stay
    /// unflushed.
    pub fn confirm(&mut self, workspace: &WorkspaceName, captured_ns: u64) {
        let state = match self.state(workspace) {
            EditState::Edited => EditState::Edited,
            EditState::Captured | EditState::Clean => EditState::Clean,
        };
        self.workspaces.insert(
            workspace.clone(),
            WorkspaceEdits {
                state,
                stored_until_ns: captured_ns,
            },
        );
    }

    /// Forget a workspace whose tree is no longer this host's own.
    pub fn forget(&mut self, workspace: &WorkspaceName) -> bool {
        self.workspaces.remove(workspace).is_some()
    }

    /// State of a workspace. One that was never marked is clean.
    #[must_use]
    pub fn state(&self, workspace: &WorkspaceName) -> EditState {
        self.workspaces
            .get(workspace)
            .map_or(EditState::Clean, |edits| edits.state)
    }

    /// Time until which content changes are in a confirmed snapshot.
    #[must_use]
    pub fn stored_until_ns(&self, workspace: &WorkspaceName) -> u64 {
        self.workspaces
            .get(workspace)
            .map_or(0, |edits| edits.stored_until_ns)
    }

    /// The newest time that a workspace has here.
    pub(super) fn newest_ns(&self) -> u64 {
        let workspaces = self.workspaces.values();
        workspaces
            .map(|edits| edits.stored_until_ns)
            .max()
            .unwrap_or(0)
    }

    /// Whether a workspace has edits that no confirmed snapshot contains.
    #[must_use]
    pub fn is_unflushed(&self, workspace: &WorkspaceName) -> bool {
        self.state(workspace) != EditState::Clean
    }

    /// Workspaces with edits that no confirmed snapshot contains.
    pub fn unflushed(&self) -> impl Iterator<Item = &WorkspaceName> {
        let marked = self.workspaces.iter();
        marked
            .filter(|(_, edits)| edits.state != EditState::Clean)
            .map(|(workspace, _)| workspace)
    }

    /// Areas with changes that stay on this host.
    #[must_use]
    pub const fn unpublished(&self) -> &BTreeSet<UnpublishedArea> {
        &self.unpublished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use EditState::{Captured, Clean, Edited};

    fn ws() -> WorkspaceName {
        WorkspaceName::new("main").unwrap()
    }

    /// Whether edits before the last capture, and since it, are in no confirmed snapshot.
    #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
    struct Truth {
        before: bool,
        since: bool,
    }

    /// Every order of eight events agrees with a model that keeps both kinds of edits apart.
    #[test]
    fn no_order_of_events_loses_an_edit() {
        const EVENTS: u32 = 8;
        for order in 0..3_u32.pow(EVENTS) {
            let (mut ledger, mut truth) = (EditLedger::default(), Truth::default());
            let mut rest = order;
            for at in 1..=EVENTS {
                match rest % 3 {
                    0 => {
                        let changed = ledger.mark(&EditMark::Workspace(ws()));
                        assert_eq!(changed, !truth.since);
                        truth.since = true;
                    }
                    1 => {
                        ledger.capture(&ws());
                        truth.before |= std::mem::take(&mut truth.since);
                    }
                    _ => {
                        ledger.confirm(&ws(), u64::from(at));
                        truth.before = false;
                        assert_eq!(ledger.stored_until_ns(&ws()), u64::from(at));
                    }
                }
                rest /= 3;
                assert_eq!(ledger.is_unflushed(&ws()), truth.before || truth.since);
                assert_eq!(
                    ledger.unflushed().count(),
                    usize::from(ledger.is_unflushed(&ws()))
                );
            }
        }
    }

    #[test]
    fn a_confirmed_capture_does_not_cover_later_edits() {
        let mut ledger = EditLedger::default();
        assert_eq!(ledger.state(&ws()), Clean);
        assert!(ledger.mark(&EditMark::Workspace(ws())));
        assert!(!ledger.mark(&EditMark::Workspace(ws())));
        assert!(ledger.capture(&ws()));
        assert_eq!(ledger.state(&ws()), Captured);
        assert!(ledger.mark(&EditMark::Workspace(ws())));
        ledger.confirm(&ws(), 7);
        assert_eq!(ledger.state(&ws()), Edited);
        assert!(ledger.capture(&ws()));
        ledger.confirm(&ws(), 9);
        assert_eq!(ledger.state(&ws()), Clean);
        assert!(!ledger.capture(&ws()));
        assert!(ledger.forget(&ws()) && !ledger.forget(&ws()));
    }

    #[test]
    fn an_area_is_marked_once() {
        let mut ledger = EditLedger::default();
        assert!(ledger.mark(&EditMark::Area(UnpublishedArea::Repo)));
        assert!(!ledger.mark(&EditMark::Area(UnpublishedArea::Repo)));
        assert!(ledger.mark(&EditMark::Area(UnpublishedArea::Shared)));
        assert_eq!(ledger.unpublished().len(), 2);
        assert_eq!(ledger.unflushed().count(), 0);
    }
}

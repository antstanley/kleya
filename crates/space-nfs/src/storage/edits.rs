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

/// What stores the shared areas of this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Keeper {
    /// Snapshots of a workspace, because the grant is limited to workspaces.
    Workspace(WorkspaceName),
    /// The roots that all hosts share.
    Roots,
}

/// A snapshot that was begun, which has every change of the shared areas made until then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AreaCapture {
    keeper: Keeper,
    captured_ns: u64,
}

/// Which workspaces and areas have changes that no confirmed snapshot contains.
///
/// A shared area is captured for the shared roots, or with one workspace. Its changes go the same
/// way as those of a workspace: `None` below is `Edited`, and `Some` is `Captured`. An area that
/// is not listed is `Clean`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditLedger {
    workspaces: BTreeMap<WorkspaceName, WorkspaceEdits>,
    areas: BTreeMap<UnpublishedArea, Option<AreaCapture>>,
    /// The workspace whose confirmed snapshot holds the shared areas, if there is one.
    contributor: Option<WorkspaceName>,
    /// What that snapshot leaves out of the shared areas, by name. Those in `artifacts/` are paths.
    left_out: BTreeSet<String>,
    /// Workspaces whose confirmed snapshot has not the contribution that it should have.
    behind: BTreeSet<WorkspaceName>,
    /// Workspaces whose confirmed snapshot still has branches that another one, or the shared
    /// roots, hold from now on.
    outdated: BTreeSet<WorkspaceName>,
    /// Workspaces that this host took over at some time together with branches that neither a
    /// snapshot of the contributor nor the shared roots have yet.
    taken_over: BTreeMap<WorkspaceName, u64>,
    /// Whether operations of `jj` wait that are not published before the workspaces are flushed.
    operations_wait: bool,
    /// Areas with changes that the shared roots get once this host is no longer outdated. Until
    /// then the snapshots of its workspaces hold what they can of them. `None` unless the host is
    /// outdated.
    #[serde(default)]
    held_back: Option<BTreeSet<UnpublishedArea>>,
}

/// Areas that a snapshot of a workspace holds.
const CONTRIBUTED: [UnpublishedArea; 2] = [UnpublishedArea::Repo, UnpublishedArea::Artifacts];

/// Areas that the shared roots hold.
const SHARED: [UnpublishedArea; 3] = [
    UnpublishedArea::Repo,
    UnpublishedArea::Artifacts,
    UnpublishedArea::Shared,
];

/// What a change by a client has to mark.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum EditMark {
    /// An edit in the part of a workspace that its snapshots contain.
    Workspace(WorkspaceName),
    /// A change in an area that is not part of a workspace.
    Area(UnpublishedArea),
}

impl EditLedger {
    /// Note a change by a client, and return whether that changes any mark.
    pub fn mark(&mut self, mark: &EditMark) -> bool {
        match mark {
            EditMark::Area(area) => {
                let held_back = self.held_back.as_mut().filter(|_| SHARED.contains(area));
                let is_held_back = held_back.is_some_and(|held| held.insert(*area));
                (self.areas.insert(*area, None) != Some(None)) | is_held_back
            }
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

    /// Note that nothing is in quarantine any more, and return whether that changes a mark.
    pub fn end_quarantine(&mut self) -> bool {
        self.areas.remove(&UnpublishedArea::Quarantine).is_some()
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
        let was_behind = self.behind.remove(workspace) | self.outdated.remove(workspace);
        self.taken_over.remove(workspace);
        self.give_areas_back(workspace) | self.workspaces.remove(workspace).is_some() | was_behind
    }

    /// Note that the snapshot of `workspace` begun at `captured_ns` has every change of the
    /// shared areas until then.
    pub fn capture_areas(&mut self, workspace: &WorkspaceName, captured_ns: u64) {
        let keeper = Keeper::Workspace(workspace.clone());
        self.capture_for(&keeper, &CONTRIBUTED, captured_ns);
    }

    /// Note that the snapshots of the shared slices begun at `captured_ns` have every change of
    /// the shared areas until then. Returns whether that changes a mark.
    pub fn capture_for_roots(&mut self, captured_ns: u64) -> bool {
        self.capture_for(&Keeper::Roots, &SHARED, captured_ns)
    }

    fn capture_for(
        &mut self,
        keeper: &Keeper,
        areas: &[UnpublishedArea],
        captured_ns: u64,
    ) -> bool {
        let mut has_changed = false;
        for area in areas {
            if let Some(captured) = self.areas.get_mut(area) {
                *captured = Some(AreaCapture {
                    keeper: keeper.clone(),
                    captured_ns,
                });
                has_changed = true;
            }
        }
        has_changed
    }

    /// Note that the last snapshot of `workspace` does not have the shared areas after all, and
    /// return whether that changes a mark.
    pub fn give_areas_back(&mut self, workspace: &WorkspaceName) -> bool {
        let mut has_changed = false;
        for captured in self.areas.values_mut() {
            let is_its = |captured: &mut AreaCapture| match &captured.keeper {
                Keeper::Workspace(keeper) => keeper == workspace,
                Keeper::Roots => false,
            };
            has_changed |= captured.take_if(is_its).is_some();
        }
        has_changed
    }

    /// Note that the snapshot of `workspace` begun at `captured_ns` is stored for good, and holds
    /// the shared areas except for what `left_out` names.
    pub fn confirm_areas(
        &mut self,
        workspace: &WorkspaceName,
        captured_ns: u64,
        left_out: BTreeSet<String>,
    ) {
        self.confirm_for(Keeper::Workspace(workspace.clone()), captured_ns, left_out);
        self.replace_contributor(Some(workspace), captured_ns);
    }

    /// Note that the shared roots hold every change of the shared areas until `captured_ns` for
    /// good, except for what `left_out` names. Returns whether that changes a mark.
    pub fn confirm_for_roots(&mut self, captured_ns: u64, left_out: BTreeSet<String>) -> bool {
        let before = self.clone();
        self.confirm_for(Keeper::Roots, captured_ns, left_out);
        // No workspace has to carry them any more.
        self.replace_contributor(None, captured_ns);
        *self != before
    }

    fn confirm_for(&mut self, keeper: Keeper, captured_ns: u64, left_out: BTreeSet<String>) {
        let stored = Some(AreaCapture {
            keeper,
            captured_ns,
        });
        self.areas.retain(|_, captured| *captured != stored);
        self.left_out = left_out;
    }

    /// Note that snapshots of `now`, or the shared roots, hold the shared areas as they were at
    /// `captured_ns`. What the snapshots of other workspaces still have is outdated from then on.
    fn replace_contributor(&mut self, now: Option<&WorkspaceName>, captured_ns: u64) {
        let before = std::mem::replace(&mut self.contributor, now.cloned());
        let taken_over = self.taken_over.iter();
        let stored = taken_over.filter(|(_, since_ns)| **since_ns < captured_ns);
        let stored: Vec<WorkspaceName> = stored.map(|(other, _)| other.clone()).collect();
        for other in &stored {
            self.taken_over.remove(other);
        }
        let outdated = before.into_iter().chain(stored);
        self.outdated
            .extend(outdated.filter(|before| Some(before) != now));
    }

    /// Note that this host has taken over the branches in the snapshot of `workspace` at `now_ns`.
    /// They are nowhere else until one of the contributor or a shared root is confirmed.
    pub fn take_over(&mut self, workspace: &WorkspaceName, now_ns: u64) {
        self.taken_over.insert(workspace.clone(), now_ns);
        self.behind.insert(workspace.clone());
    }

    /// Whether snapshots of `workspace` have to hold the shared areas, although it need not be the
    /// contributor, because nothing else is known to have all of what its last one has.
    #[must_use]
    pub fn holds_areas(&self, workspace: &WorkspaceName) -> bool {
        self.contributor.as_ref() == Some(workspace) || self.taken_over.contains_key(workspace)
    }

    /// Give the shared areas to the other kind of keeper, because the grant has become limited to
    /// workspaces, or `writes_shared` from now on.
    ///
    /// The shared roots may lack what a workspace has contributed, so all of it is looked at
    /// again. Until they have it, the snapshots of the last contributor go on holding it. What the
    /// roots have already needs no contribution.
    pub fn change_keeper(&mut self, writes_shared: bool) {
        for captured in self.areas.values_mut() {
            *captured = None;
        }
        for area in self.held_back.take().unwrap_or_default() {
            self.areas.insert(area, None);
        }
        let waited = std::mem::take(&mut self.operations_wait);
        for area in CONTRIBUTED {
            if writes_shared || waited && area == UnpublishedArea::Repo {
                self.areas.insert(area, None);
            }
        }
    }

    /// Have the snapshots of a workspace hold the shared areas as well, because this host may not
    /// write the shared roots until Kleya is updated here. Whatever these lack then, and all that
    /// changes meanwhile, goes on waiting for them. Returns whether that is new.
    ///
    /// [`EditLedger::change_keeper`] ends it.
    pub fn hold_back(&mut self) -> bool {
        if self.held_back.is_some() {
            return false;
        }
        let mut held: BTreeSet<UnpublishedArea> = self.areas.keys().copied().collect();
        held.retain(|area| SHARED.contains(area));
        if self.operations_wait {
            held.insert(UnpublishedArea::Repo);
        }
        self.change_keeper(false);
        self.held_back = Some(held);
        true
    }

    /// Whether the shared roots have to wait until Kleya is updated here.
    #[must_use]
    pub const fn holds_back(&self) -> bool {
        self.held_back.is_some()
    }

    /// Whether there is anything that waits for that.
    #[must_use]
    pub fn has_held_back(&self) -> bool {
        self.held_back.as_ref().is_some_and(|held| !held.is_empty())
    }

    /// Note whether operations of `jj` wait for the workspaces. Returns whether that is new.
    pub fn set_operations_wait(&mut self, waits: bool) -> bool {
        std::mem::replace(&mut self.operations_wait, waits) != waits
    }

    /// Whether operations of `jj` are not published yet because the workspaces are not flushed.
    #[must_use]
    pub const fn operations_wait(&self) -> bool {
        self.operations_wait
    }

    /// Whether the shared roots lack a change that this host has made.
    #[must_use]
    pub fn has_unpublished_changes(&self) -> bool {
        !self.areas.is_empty()
    }

    /// The workspace whose last confirmed snapshot holds the shared areas.
    #[must_use]
    pub const fn contributor(&self) -> Option<&WorkspaceName> {
        self.contributor.as_ref()
    }

    /// Note whether the confirmed snapshot of `workspace` lacks something that it should
    /// contribute.
    pub fn set_behind(&mut self, workspace: &WorkspaceName, is_behind: bool) {
        if is_behind {
            self.behind.insert(workspace.clone());
        } else {
            self.behind.remove(workspace);
            self.outdated.remove(workspace);
        }
    }

    /// Whether the confirmed snapshot of `workspace` is to be replaced for what it contributes.
    #[must_use]
    pub fn is_behind(&self, workspace: &WorkspaceName) -> bool {
        self.lacks_contribution(workspace) || self.outdated.contains(workspace)
    }

    /// Whether the confirmed snapshot of `workspace` lacks something that it should contribute.
    /// One that only has branches which another snapshot has newer lacks nothing.
    #[must_use]
    pub fn lacks_contribution(&self, workspace: &WorkspaceName) -> bool {
        self.behind.contains(workspace)
    }

    /// Whether a snapshot of `workspace` would contribute more than its last one, or if it carries
    /// the shared areas from now on, because it `is_contributor`.
    #[must_use]
    pub fn wants_contribution(&self, workspace: &WorkspaceName, is_contributor: bool) -> bool {
        let is_new = self.contributor.as_ref().is_some_and(|it| it != workspace);
        self.is_behind(workspace) || is_contributor && (is_new || self.has_uncontributed())
    }

    /// Whether a snapshot can take up changes of the shared areas.
    #[must_use]
    pub fn has_uncontributed(&self) -> bool {
        CONTRIBUTED.iter().any(|area| self.areas.contains_key(area))
    }

    /// Names of what stays on this host although its area is contributed.
    #[must_use]
    pub const fn left_out(&self) -> &BTreeSet<String> {
        &self.left_out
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

    /// Areas with something that is on this host only.
    #[must_use]
    pub fn unpublished(&self) -> BTreeSet<UnpublishedArea> {
        let mut areas: BTreeSet<UnpublishedArea> = self.areas.keys().copied().collect();
        areas.extend(self.left_out.iter().map(|name| {
            if name.starts_with("artifacts/") {
                UnpublishedArea::Artifacts
            } else if name.starts_with("shared/") {
                UnpublishedArea::Shared
            } else {
                UnpublishedArea::Repo
            }
        }));
        if self.operations_wait {
            areas.insert(UnpublishedArea::Repo);
        }
        areas.extend(self.held_back.iter().flatten());
        areas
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
    fn a_new_contributor_takes_over_the_areas() {
        let [one, two] = ["one", "two"].map(|name| WorkspaceName::new(name).unwrap());
        let mut ledger = EditLedger::default();
        assert!(
            !ledger.wants_contribution(&one, true),
            "there is nothing yet"
        );
        ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
        assert!(ledger.wants_contribution(&two, true) && !ledger.wants_contribution(&two, false));
        ledger.capture_areas(&two, 1);
        ledger.confirm_areas(&two, 1, BTreeSet::new());
        assert!(!ledger.wants_contribution(&two, true));
        // Nothing has changed, but the branches have to be in the snapshot of the first workspace.
        assert!(ledger.wants_contribution(&one, true));
        ledger.confirm_areas(&one, 2, BTreeSet::new());
        assert!(!ledger.wants_contribution(&one, true));
        assert!(
            ledger.wants_contribution(&two, false),
            "it has outdated ones"
        );
        assert!(!ledger.lacks_contribution(&two));
        ledger.set_behind(&two, false);
        assert!(!ledger.wants_contribution(&two, false));
        ledger.set_behind(&two, true);
        assert!(ledger.lacks_contribution(&two) && ledger.is_behind(&two));
        assert!(ledger.forget(&two) && !ledger.wants_contribution(&two, false));
    }

    /// Whoever cannot store a workspace any more has to know whether something of it is missing.
    #[test]
    fn a_new_contributor_does_not_hide_what_the_last_one_lacks() {
        let [one, two] = ["one", "two"].map(|name| WorkspaceName::new(name).unwrap());
        let mut ledger = EditLedger::default();
        ledger.confirm_areas(&two, 1, BTreeSet::new());
        ledger.set_behind(&two, true);
        ledger.confirm_areas(&one, 2, BTreeSet::new());
        assert!(ledger.lacks_contribution(&two));
        ledger.confirm_areas(&two, 3, BTreeSet::new());
        ledger.set_behind(&two, false);
        assert!(!ledger.is_behind(&two));
        assert!(ledger.is_behind(&one) && !ledger.lacks_contribution(&one));
        assert!(ledger.forget(&one) && !ledger.is_behind(&one) && !ledger.forget(&one));
    }

    #[test]
    fn branches_that_were_taken_over_stay_until_the_contributor_has_them() {
        let [one, two] = ["one", "two"].map(|name| WorkspaceName::new(name).unwrap());
        let mut ledger = EditLedger::default();
        ledger.take_over(&two, 5);
        assert!(ledger.holds_areas(&two) && !ledger.holds_areas(&one));
        assert!(ledger.wants_contribution(&two, false));
        ledger.set_behind(&two, false);
        // A snapshot from before, or from the same moment, need not have them.
        for captured_ns in [4, 5] {
            ledger.confirm_areas(&one, captured_ns, BTreeSet::new());
            assert!(ledger.holds_areas(&two) && !ledger.is_behind(&two));
        }
        ledger.confirm_areas(&one, 6, BTreeSet::new());
        assert!(!ledger.holds_areas(&two) && ledger.holds_areas(&one));
        assert!(ledger.is_behind(&two), "its branches are outdated");
        // The contributor can be the one that was taken over.
        ledger.take_over(&one, 7);
        ledger.set_behind(&one, false);
        ledger.confirm_areas(&one, 8, BTreeSet::new());
        assert!(ledger.taken_over.is_empty() && !ledger.is_behind(&one));
        ledger.take_over(&two, 9);
        ledger.forget(&two);
        assert!(!ledger.holds_areas(&two) && !ledger.is_behind(&two));
    }

    #[test]
    fn whatever_is_forgotten_changes_the_ledger() {
        for kinds in 0..16_u8 {
            let mut ledger = EditLedger::default();
            if kinds & 1 != 0 {
                ledger.behind.insert(ws());
            }
            if kinds & 2 != 0 {
                ledger.outdated.insert(ws());
            }
            if kinds & 4 != 0 {
                ledger.mark(&EditMark::Workspace(ws()));
            }
            if kinds & 8 != 0 {
                ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
                ledger.capture_areas(&ws(), 1);
            }
            let before = ledger.clone();
            let is_changed = ledger.forget(&ws());
            assert_eq!(is_changed, ledger != before, "{kinds:04b}");
            assert_eq!(is_changed, kinds != 0, "{kinds:04b}");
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

    /// Every order of eight events on an area that two workspaces take turns to store.
    #[test]
    fn no_order_of_events_loses_a_change_of_an_area() {
        const EVENTS: u32 = 7;
        let names = ["one", "two"].map(|name| WorkspaceName::new(name).unwrap());
        for order in 0..7_u32.pow(EVENTS) {
            let mut ledger = EditLedger::default();
            // Number of the last change, of the last one stored, and of the last one that each
            // workspace has captured, with the time of that.
            let (mut changed, mut stored, mut captured) = (0, 0, [(0, 0); 2]);
            let mut rest = order;
            for at in 1..=EVENTS {
                let (event, which) = (rest % 7, (rest % 7 % 2) as usize);
                let name = &names[which];
                match event {
                    0 => {
                        ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
                        changed = at;
                    }
                    1 | 2 => {
                        ledger.capture_areas(name, u64::from(at));
                        captured[which] = (changed, u64::from(at));
                    }
                    3 | 4 => {
                        let (has, captured_ns) = captured[which];
                        ledger.confirm_areas(name, captured_ns, BTreeSet::new());
                        stored = stored.max(has);
                        assert_eq!(ledger.contributor(), Some(name));
                    }
                    _ => {
                        ledger.forget(name);
                    }
                }
                rest /= 7;
                let is_clean = ledger.unpublished().is_empty();
                assert!(!is_clean || changed == stored, "{order}");
                assert_eq!(ledger.has_uncontributed(), !is_clean);
            }
        }
    }

    #[test]
    fn what_is_left_out_and_what_is_never_contributed_stays_unpublished() {
        let (repo, shared) = (UnpublishedArea::Repo, UnpublishedArea::Shared);
        let mut ledger = EditLedger::default();
        for area in [repo, shared, UnpublishedArea::Artifacts] {
            assert!(ledger.mark(&EditMark::Area(area)));
        }
        ledger.capture_areas(&ws(), 5);
        let left_out = BTreeSet::from(["refs/stash".to_owned()]);
        ledger.confirm_areas(&ws(), 5, left_out.clone());
        assert_eq!(ledger.unpublished(), BTreeSet::from([repo, shared]));
        assert_eq!(ledger.left_out(), &left_out);
        assert!(!ledger.has_uncontributed());
        let artifact = BTreeSet::from(["artifacts/half".to_owned()]);
        ledger.confirm_areas(&ws(), 5, artifact);
        let artifacts = UnpublishedArea::Artifacts;
        assert_eq!(ledger.unpublished(), BTreeSet::from([artifacts, shared]));
        ledger.confirm_areas(&ws(), 5, BTreeSet::new());
        assert_eq!(ledger.unpublished(), BTreeSet::from([shared]));

        // A snapshot that turned out to lack the areas leaves them as they were.
        assert!(ledger.mark(&EditMark::Area(repo)));
        ledger.capture_areas(&ws(), 7);
        assert!(ledger.give_areas_back(&ws()) && !ledger.give_areas_back(&ws()));
        ledger.confirm_areas(&ws(), 7, BTreeSet::new());
        assert!(ledger.has_uncontributed());
    }

    #[test]
    fn operations_wait_until_they_need_not_or_the_keeper_changes() {
        let mut ledger = EditLedger::default();
        assert!(!ledger.set_operations_wait(false) && !ledger.operations_wait());
        assert!(ledger.set_operations_wait(true) && ledger.operations_wait());
        assert!(!ledger.set_operations_wait(true) && ledger.operations_wait());
        assert!(ledger.set_operations_wait(false) && !ledger.operations_wait());
        assert!(ledger.set_operations_wait(true) && !ledger.has_uncontributed());
        ledger.change_keeper(false);
        assert!(!ledger.operations_wait() && ledger.has_uncontributed());
        assert_eq!(ledger.unpublished(), [UnpublishedArea::Repo].into());
    }

    #[test]
    fn a_workspace_contributes_nothing_that_the_shared_roots_have() {
        let mut ledger = EditLedger::default();
        let artifacts = EditMark::Area(UnpublishedArea::Artifacts);
        ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
        ledger.capture_for_roots(1);
        ledger.confirm_for_roots(1, BTreeSet::new());
        let mut stored = ledger.clone();
        stored.change_keeper(false);
        assert!(!stored.has_unpublished_changes() && !stored.wants_contribution(&ws(), true));
        ledger.mark(&artifacts);
        ledger.capture_for_roots(2);
        ledger.change_keeper(false);
        ledger.confirm_for_roots(2, BTreeSet::new());
        assert_eq!(ledger.unpublished(), [UnpublishedArea::Artifacts].into());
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

    /// Every order of seven events around an outdated host. What it has stored with a workspace does
    /// not count for the roots, also after the daemon was started again.
    #[test]
    fn what_an_outdated_host_changes_waits_for_the_roots() {
        const EVENTS: u32 = 7;
        const AREAS: [UnpublishedArea; 2] = [UnpublishedArea::Repo, UnpublishedArea::Shared];
        let name = ws();
        for order in 0..6_u32.pow(EVENTS) {
            let mut ledger = EditLedger::default();
            let (mut changed, mut stored, mut captured) = ([0; 2], [0; 2], (0, [0; 2]));
            let mut rest = order;
            for at in 1..=EVENTS {
                let ns = u64::from(at);
                match rest % 6 {
                    area @ 0..=1 => {
                        ledger.mark(&EditMark::Area(AREAS[area as usize]));
                        changed[area as usize] = at;
                    }
                    2 if !ledger.holds_back() => {
                        ledger.capture_for_roots(ns);
                        captured = (ns, changed);
                    }
                    // A pass that began before the host knew may still end afterwards.
                    3 => {
                        ledger.confirm_for_roots(captured.0, BTreeSet::new());
                        stored = [0, 1].map(|area| captured.1[area].max(stored[area]));
                    }
                    4 if ledger.holds_back() => {
                        ledger.capture_areas(&name, ns);
                        ledger.confirm_areas(&name, ns, BTreeSet::new());
                    }
                    5 if ledger.holds_back() => {
                        ledger.change_keeper(true);
                        assert!(!ledger.holds_back() && !ledger.has_held_back());
                    }
                    5 => {
                        assert!(ledger.hold_back() && !ledger.hold_back());
                        let mut saved = Vec::new();
                        ciborium::into_writer(&ledger, &mut saved).unwrap();
                        ledger = ciborium::from_reader(saved.as_slice()).unwrap();
                    }
                    _ => {}
                }
                rest /= 6;
                let waiting = ledger.unpublished();
                for (area, (changed, stored)) in AREAS.iter().zip(changed.iter().zip(stored)) {
                    let is_safe = waiting.contains(area) || *changed == stored;
                    assert!(is_safe, "{order}: {area:?}");
                }
            }
        }
    }

    /// Local data is never published, so it does not wait for anything.
    #[test]
    fn a_host_without_shared_changes_holds_nothing_back() {
        let mut ledger = EditLedger::default();
        ledger.mark(&EditMark::Area(UnpublishedArea::Quarantine));
        assert!(ledger.hold_back());
        assert!(ledger.holds_back() && !ledger.has_held_back());
        ledger.mark(&EditMark::Area(UnpublishedArea::Quarantine));
        assert!(!ledger.has_held_back());
        assert!(ledger.mark(&EditMark::Area(UnpublishedArea::Artifacts)));
        assert!(ledger.has_held_back());
        ledger.change_keeper(true);
        assert!(ledger.unpublished().contains(&UnpublishedArea::Artifacts));

        // Operations of `jj` that waited for a flush go on waiting.
        let mut ledger = EditLedger::default();
        ledger.set_operations_wait(true);
        ledger.hold_back();
        assert_eq!(ledger.unpublished(), [UnpublishedArea::Repo].into());
        // The ledger of an earlier version has no such field.
        let mut earlier = ciborium::Value::serialized(&EditLedger::default()).unwrap();
        let fields = earlier.as_map_mut().unwrap();
        let before = fields.len();
        fields.retain(|(name, _)| name.as_text() != Some("held_back"));
        assert_eq!(fields.len() + 1, before);
        let read: EditLedger = earlier.deserialized().unwrap();
        assert!(!read.holds_back());
    }

    /// Every order of seven events on an area that the shared roots and a workspace take turns to
    /// store, because the grant changes.
    #[test]
    fn no_change_of_the_keeper_loses_a_change_of_an_area() {
        const EVENTS: u32 = 7;
        let name = ws();
        for order in 0..6_u32.pow(EVENTS) {
            let mut ledger = EditLedger::default();
            let (mut changed, mut stored, mut captured) = (0, [0; 2], [(0, 0); 2]);
            let mut writes_shared = false;
            let mut rest = order;
            for at in 1..=EVENTS {
                let ns = u64::from(at);
                match rest % 6 {
                    0 => {
                        ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
                        changed = at;
                    }
                    1 if writes_shared => {
                        ledger.capture_for_roots(ns);
                        captured[0] = (changed, ns);
                    }
                    2 if !writes_shared => {
                        ledger.capture_areas(&name, ns);
                        captured[1] = (changed, ns);
                    }
                    1 | 2 => {}
                    3 => {
                        ledger.confirm_for_roots(captured[0].1, BTreeSet::new());
                        stored[0] = stored[0].max(captured[0].0);
                        assert_eq!(ledger.contributor(), None);
                    }
                    4 => {
                        ledger.confirm_areas(&name, captured[1].1, BTreeSet::new());
                        stored[1] = stored[1].max(captured[1].0);
                    }
                    _ => {
                        writes_shared = !writes_shared;
                        ledger.change_keeper(writes_shared);
                    }
                }
                rest /= 6;
                // What a workspace holds is not enough for the roots.
                let kept = if writes_shared {
                    stored[0]
                } else {
                    stored[0].max(stored[1])
                };
                let is_marked = ledger.has_unpublished_changes();
                assert!(is_marked || changed == kept, "{order}");
            }
        }
    }

    #[test]
    fn the_shared_roots_relieve_the_contributor() {
        let shared = EditMark::Area(UnpublishedArea::Shared);
        let mut ledger = EditLedger::default();
        ledger.mark(&EditMark::Area(UnpublishedArea::Repo));
        ledger.capture_areas(&ws(), 1);
        ledger.confirm_areas(&ws(), 1, BTreeSet::new());
        assert!(!ledger.wants_contribution(&ws(), false));

        // The grant is no longer limited: everything is looked at again.
        ledger.change_keeper(true);
        assert!(ledger.has_unpublished_changes());
        assert!(
            ledger.holds_areas(&ws()) && !ledger.wants_contribution(&ws(), false),
            "the store has them nowhere else"
        );
        let taken_over = WorkspaceName::new("taken-over").unwrap();
        ledger.take_over(&taken_over, 1);
        ledger.mark(&shared);
        assert!(ledger.capture_for_roots(2) && ledger.mark(&shared));
        assert!(ledger.holds_areas(&ws()) && ledger.holds_areas(&taken_over));
        assert!(ledger.confirm_for_roots(2, BTreeSet::new()));
        assert_eq!(ledger.contributor(), None);
        for workspace in [ws(), taken_over] {
            assert!(!ledger.holds_areas(&workspace));
            assert!(
                ledger.wants_contribution(&workspace, false),
                "it has to drop them"
            );
        }
        assert_eq!(
            ledger.unpublished(),
            BTreeSet::from([UnpublishedArea::Shared])
        );
        assert!(ledger.capture_for_roots(3) && ledger.confirm_for_roots(3, BTreeSet::new()));
        assert!(!ledger.has_unpublished_changes());
        assert!(
            !ledger.confirm_for_roots(3, BTreeSet::new()),
            "nothing is left to note"
        );
    }
}

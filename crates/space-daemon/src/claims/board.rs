//! What this host knows of the claims in the store.

use crate::access::Followed;
use crate::limits::CLAIMS_SHOWN_MAX;
use space_core::{
    access::Revocations,
    claims::StoredClaim,
    model::{ClaimName, ClaimRecord, ClaimState, IrohEndpointId, WorkspaceName},
    ports::Moment,
};
use space_nfs::{ClaimFile, DirChange};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Weak},
    time::Duration,
};

/// Verifier of an exclusive `CREATE`.
pub(super) type Verifier = [u8; 8];

/// How this host learned of an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// It was read without the lock of the name, after [`Board::version`] was this.
    Listed(u64),
    /// It was read or stored by whoever has the lock of the name.
    Known,
    /// This host has just changed the claim to it.
    Changed,
    /// This host has just claimed the name with it.
    Created(Option<Verifier>),
}

/// What an object is to this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// A claim that counts, and has a file.
    Shown,
    /// A record that says that nobody has the name. It is dropped, like one that has lapsed, to
    /// keep little of the many that wait for garbage collection.
    Released,
    /// A record that was a claim until this second of the store's time, or 0 if its grant was
    /// revoked. The store is asked again before it is replaced, because the time was estimated.
    Lapsed(u64),
    /// A claim that counts and is not shown, because there were `CLAIMS_SHOWN_MAX` others.
    Unshown,
    /// An object that was not accepted as a record.
    Unread,
}

struct Entry {
    /// Without the record, unless the entry is shown.
    stored: StoredClaim,
    content: Arc<[u8]>,
    /// Number of the file. It changes when the name is claimed anew.
    number: u64,
    /// Number of the last change to the file.
    change: u64,
    standing: Standing,
    verifier: Option<Verifier>,
    /// [`Board::version`] when an operation of this host has set it.
    version: u64,
}

/// A claim that counts.
pub(super) struct Shown<'a> {
    pub(super) stored: &'a StoredClaim,
    pub(super) record: &'a ClaimRecord,
    pub(super) content: &'a Arc<[u8]>,
    pub(super) number: u64,
    pub(super) verifier: Option<Verifier>,
    pub(super) change: u64,
}

impl Shown<'_> {
    pub(super) fn to_file(&self, is_changeable: bool) -> ClaimFile {
        ClaimFile {
            number: self.number,
            name: self.record.name.clone(),
            content: Arc::clone(self.content),
            claimed_at: self.record.claimed_at,
            change: self.change,
            is_changeable,
        }
    }
}

/// The name may be claimed.
pub(super) struct MayBeClaimed;

/// How an operation on a name ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finished {
    /// It created the file with this number.
    Created(u64),
    /// It released the claim.
    Released,
}

/// Whoever waits for an operation. It has gone once nothing refers to it any more.
pub(super) type Caller = Weak<()>;

/// How an operation ended that nobody has been told of yet.
struct Outcome {
    finished: Finished,
    at: Moment,
    /// Those who are about to be told.
    callers: Vec<Caller>,
}

impl Outcome {
    fn is_awaited(&self) -> bool {
        self.callers.iter().any(|caller| caller.strong_count() > 0)
    }
}

/// A claim of this host that another has replaced while it counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Replaced {
    pub(super) name: ClaimName,
    pub(super) author: IrohEndpointId,
    pub(super) workspace: Option<WorkspaceName>,
}

/// The objects below `refs/claims/` as this host has seen them last.
#[derive(Default)]
pub(super) struct Board {
    entries: BTreeMap<String, Entry>,
    keys_by_number: HashMap<u64, String>,
    /// Number of the last file, and of the last change.
    last_number: u64,
    /// Goes up when an operation of this host has set an entry.
    version: u64,
    /// When the set of files changed last, in nanoseconds since the epoch, and later each time.
    changed_at: u64,
    /// First second at which one of the claims lapses.
    next_lapse_at: u64,
    /// The access record by which the entries were judged last.
    judged_by: Option<Arc<Followed>>,
    judged_at: u64,
    /// Operations whose outcome has not been taken yet.
    outcomes: BTreeMap<ClaimName, Outcome>,
    /// Names that are being created, with the workspace that they are for.
    creating: BTreeMap<ClaimName, Option<WorkspaceName>>,
}

/// Whether `new` is still the claim that `old` is, with other content or another grant.
fn is_same_claim(old: &ClaimRecord, new: &ClaimRecord) -> bool {
    old.name == new.name
        && old.author_endpoint == new.author_endpoint
        && old.workspace == new.workspace
}

/// Whether `stored` counts as a claim at `now`.
fn is_live(stored: &StoredClaim, access: Option<&Arc<Followed>>, now: u64) -> bool {
    let live = |revocations: &Revocations| stored.live(revocations, now).is_some();
    access.is_some_and(|access| live(access.state().revocations()))
}

/// The standing of `record`, which is held and does not count at `now`.
const fn lapsed(record: &ClaimRecord, now: u64) -> Standing {
    let expires_at = record.grant.expires_at;
    // Before that second its grant was revoked, which is for good.
    Standing::Lapsed(if now >= expires_at { expires_at } else { 0 })
}

impl Entry {
    const fn is_shown(&self) -> bool {
        matches!(self.standing, Standing::Shown)
    }

    fn lapse(&mut self, now: u64) {
        if let Some(record) = self.stored.record.take() {
            self.standing = lapsed(&record, now);
        }
        self.content = Arc::from([]);
    }

    fn shown(&self) -> Option<Shown<'_>> {
        let record = self.stored.record.as_ref().filter(|_| self.is_shown())?;
        Some(Shown {
            stored: &self.stored,
            record,
            content: &self.content,
            number: self.number,
            verifier: self.verifier,
            change: self.change,
        })
    }
}

impl Board {
    /// Forget everything. Times go on, so that a client sees that the directory has changed.
    pub(super) fn clear(&mut self, now_ns: u64) {
        self.entries.clear();
        self.keys_by_number.clear();
        self.outcomes.clear();
        self.judged_by = None;
        self.next_lapse_at = u64::MAX;
        self.note_dir_change(now_ns);
    }

    /// Have every object read again that did not pass as a record.
    pub(super) fn forget_unread(&mut self) {
        self.entries
            .retain(|_, entry| entry.standing != Standing::Unread);
    }

    fn note_dir_change(&mut self, now_ns: u64) {
        let before = self.changed_at;
        self.changed_at = now_ns.max(before.saturating_add(1));
        assert!(self.changed_at > before);
    }

    const fn next_number(&mut self) -> u64 {
        self.last_number += 1;
        self.last_number
    }

    /// Find out which records count at the store's time `now`.
    pub(super) fn settle(&mut self, now: u64, followed: Option<&Arc<Followed>>, now_ns: u64) {
        let is_same_access = match (&self.judged_by, followed) {
            (Some(before), Some(followed)) => Arc::ptr_eq(before, followed),
            (None, None) => true,
            _ => false,
        };
        self.judged_at = now;
        if is_same_access && now < self.next_lapse_at {
            return;
        }
        self.judged_by = followed.map(Arc::clone);
        let mut has_changed = false;
        for entry in self.entries.values_mut() {
            if entry.is_shown() && !is_live(&entry.stored, followed, now) {
                self.keys_by_number.remove(&entry.number);
                entry.lapse(now);
                has_changed = true;
            }
        }
        if has_changed {
            self.note_dir_change(now_ns);
        }
        self.set_next_lapse();
    }

    fn set_next_lapse(&mut self) {
        let shown = self.entries.values().filter(|entry| entry.is_shown());
        let ends = shown.filter_map(|entry| entry.stored.record.as_ref());
        let first = ends.map(|record| record.grant.expires_at).min();
        self.next_lapse_at = first.unwrap_or(u64::MAX);
        assert!(self.next_lapse_at > self.judged_at);
    }

    /// Note that the store has `stored` at `key`, or nothing. Returns a claim of `own` that
    /// counted until another took its place. What was listed is ignored if an operation of this
    /// host has set the entry since.
    ///
    /// The board has to be settled.
    pub(super) fn set(
        &mut self,
        key: &str,
        stored: Option<StoredClaim>,
        origin: Origin,
        own: &IrohEndpointId,
        now_ns: u64,
    ) -> Option<Replaced> {
        if let Origin::Listed(version) = origin {
            let entry = self.entries.get(key);
            if entry.is_some_and(|entry| entry.version > version) {
                return None;
            }
        } else {
            self.version += 1;
        }
        let old = self.entries.remove(key);
        let old_shown = old.as_ref().filter(|entry| entry.is_shown());
        let old_shown = old_shown.map(|entry| (entry.number, entry.stored.clone()));
        if let Some((number, _)) = &old_shown {
            self.keys_by_number.remove(number);
        }
        let new_number = stored.map(|stored| self.insert(key, stored, origin, old, own));
        if old_shown.as_ref().map(|(number, _)| *number) != new_number.flatten() {
            self.note_dir_change(now_ns);
        }
        self.set_next_lapse();
        self.replaced(key, old_shown?.1.record?, own)
    }

    /// Returns the number of the new entry if it counts.
    fn insert(
        &mut self,
        key: &str,
        stored: StoredClaim,
        origin: Origin,
        old: Option<Entry>,
        own: &IrohEndpointId,
    ) -> Option<u64> {
        let standing = self.standing(&stored, origin, own);
        let goes_on = old.filter(|old| {
            let (before, after) = (old.stored.record.as_ref(), stored.record.as_ref());
            let records = before.filter(|_| old.is_shown()).zip(after);
            records.is_some_and(|(before, after)| {
                origin == Origin::Changed || is_same_claim(before, after)
            })
        });
        let content = stored.record.as_ref().and_then(|it| it.content().ok());
        let mut entry = Entry {
            content: content.unwrap_or_default().into(),
            stored,
            number: self.next_number(),
            change: self.next_number(),
            standing,
            verifier: None,
            version: self.version,
        };
        match (origin, goes_on) {
            (Origin::Created(verifier), _) => entry.verifier = verifier,
            (_, Some(old)) => {
                entry.number = old.number;
                entry.verifier = old.verifier;
                if old.stored.etag == entry.stored.etag {
                    entry.change = old.change;
                }
            }
            (_, None) => {}
        }
        let number = entry.is_shown().then_some(entry.number);
        if let Some(number) = number {
            self.keys_by_number.insert(number, key.to_owned());
        } else {
            entry.stored.record = None;
            entry.content = Arc::from([]);
        }
        self.entries.insert(key.to_owned(), entry);
        number
    }

    fn standing(&self, stored: &StoredClaim, origin: Origin, own: &IrohEndpointId) -> Standing {
        let Some(record) = &stored.record else {
            return Standing::Unread;
        };
        if record.state == ClaimState::Released {
            return Standing::Released;
        }
        if !is_live(stored, self.judged_by.as_ref(), self.judged_at) {
            return lapsed(record, self.judged_at);
        }
        // This host has to be able to release and renew each claim of its own.
        let is_extra = matches!(origin, Origin::Listed(_)) && record.author_endpoint != *own;
        if is_extra && self.keys_by_number.len() >= CLAIMS_SHOWN_MAX {
            return Standing::Unshown;
        }
        Standing::Shown
    }

    fn replaced(&self, key: &str, old: ClaimRecord, own: &IrohEndpointId) -> Option<Replaced> {
        let new = self.by_key(key)?.record;
        let is_lost = old.author_endpoint == *own && new.author_endpoint != *own;
        is_lost.then(|| Replaced {
            name: old.name,
            author: new.author_endpoint,
            workspace: new.workspace.clone(),
        })
    }

    /// Goes up with each entry that an operation of this host sets.
    pub(super) const fn version(&self) -> u64 {
        self.version
    }

    /// Keys of all entries.
    pub(super) fn keys(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// Whether there is a file for the object at `key`.
    pub(super) fn is_shown(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(Entry::is_shown)
    }

    /// Whether reading the object `etag` at `key` would tell nothing new.
    pub(super) fn is_known(&self, key: &str, etag: &str) -> bool {
        let entry = self.entries.get(key);
        entry.is_some_and(|entry| {
            // It was given up too early if its time has not come after all.
            let is_early =
                matches!(entry.standing, Standing::Lapsed(until) if self.judged_at < until);
            entry.stored.etag == etag && !is_early
        })
    }

    /// Keys of claims that are not shown although there is room for them by now.
    pub(super) fn waiting_for_room(&self) -> BTreeSet<String> {
        let room = CLAIMS_SHOWN_MAX.saturating_sub(self.keys_by_number.len());
        let unshown = self.entries.iter();
        let unshown = unshown.filter(|(_, entry)| entry.standing == Standing::Unshown);
        unshown.map(|(key, _)| key.clone()).take(room).collect()
    }

    /// The object that a new claim at `key` would replace, or `None` if there is none.
    ///
    /// Fails if the store has to be asked first, because the name may be claimed.
    pub(super) fn free(&self, key: &str) -> Result<Option<StoredClaim>, MayBeClaimed> {
        match self.entries.get(key) {
            None => Ok(None),
            Some(entry) if entry.standing == Standing::Released => Ok(Some(entry.stored.clone())),
            Some(_) => Err(MayBeClaimed),
        }
    }

    pub(super) const fn changed_at(&self) -> u64 {
        self.changed_at
    }

    /// The change of the directory since it was `before`.
    pub(super) const fn change_since(&self, before: u64) -> DirChange {
        assert!(before <= self.changed_at);
        DirChange {
            before,
            after: self.changed_at,
        }
    }

    /// Every claim.
    pub(super) fn shown(&self) -> impl Iterator<Item = Shown<'_>> {
        self.entries.values().filter_map(Entry::shown)
    }

    pub(super) fn by_number(&self, number: u64) -> Option<Shown<'_>> {
        let entry = self.entries.get(self.keys_by_number.get(&number)?)?;
        assert_eq!(entry.number, number);
        entry.shown()
    }

    pub(super) fn by_key(&self, key: &str) -> Option<Shown<'_>> {
        self.entries.get(key)?.shown()
    }

    pub(super) fn by_name(&self, name: &ClaimName) -> Option<Shown<'_>> {
        self.shown().find(|shown| shown.record.name == *name)
    }

    /// Claims that `own` holds for `workspace` or is about to, without `name`.
    pub(super) fn held_for(
        &self,
        own: &IrohEndpointId,
        workspace: Option<&WorkspaceName>,
        name: &ClaimName,
    ) -> usize {
        let creating = self.creating.iter();
        let creating = creating
            .filter(|(it, for_workspace)| *it != name && for_workspace.as_ref() == workspace);
        let held = self.shown().filter(|shown| {
            let record = shown.record;
            let is_counted_above = self.creating.contains_key(&record.name);
            record.author_endpoint == *own
                && record.workspace.as_ref() == workspace
                && record.name != *name
                && !is_counted_above
        });
        creating.count() + held.count()
    }

    pub(super) fn begin_creation(&mut self, name: &ClaimName, workspace: Option<WorkspaceName>) {
        self.creating.insert(name.clone(), workspace);
    }

    pub(super) fn end_creation(&mut self, name: &ClaimName) {
        self.creating.remove(name);
    }

    /// Keep how an operation ended at `at` until `caller` has been told, or asks again.
    pub(super) fn note_outcome(
        &mut self,
        name: &ClaimName,
        finished: Finished,
        at: Moment,
        caller: &Caller,
    ) {
        let callers = vec![Weak::clone(caller)];
        let outcome = Outcome {
            finished,
            at,
            callers,
        };
        self.outcomes.insert(name.clone(), outcome);
    }

    /// Tell `caller` as well how the last operation on `name` ended, if somebody still is to be
    /// told.
    pub(super) fn join_outcome(&mut self, name: &ClaimName, caller: &Caller) {
        if let Some(outcome) = self.outcomes.get_mut(name) {
            outcome.callers.retain(|it| it.strong_count() > 0);
            outcome.callers.push(Weak::clone(caller));
        }
    }

    /// Note that `caller` has been told how the last operation on `name` ended.
    pub(super) fn note_told(&mut self, name: &ClaimName, caller: &Caller) {
        let outcome = self.outcomes.get(name);
        let is_its = |outcome: &Outcome| outcome.callers.iter().any(|it| it.ptr_eq(caller));
        if outcome.is_some_and(is_its) {
            self.outcomes.remove(name);
        }
    }

    pub(super) fn forget_outcome(&mut self, name: &ClaimName) {
        self.outcomes.remove(name);
    }

    /// How the last operation on `name` ended, if whoever asked for it has gone untold.
    pub(super) fn untold(&self, name: &ClaimName) -> Option<Finished> {
        let outcome = self.outcomes.get(name);
        let outcome = outcome.filter(|outcome| !outcome.is_awaited());
        outcome.map(|outcome| outcome.finished)
    }

    /// Whether the last operation on `name` ended at least `limit` ago, and nobody was told or
    /// has asked since.
    pub(super) fn is_abandoned(&self, name: &ClaimName, limit: Duration, now: Moment) -> bool {
        let outcome = self.outcomes.get(name);
        outcome.is_some_and(|it| !it.is_awaited() && now.since(it.at) >= limit)
    }

    /// Names with an outcome that nobody has been told.
    pub(super) fn abandoned(&self, limit: Duration, now: Moment) -> Vec<ClaimName> {
        let names = self.outcomes.keys();
        let names = names.filter(|name| self.is_abandoned(name, limit, now));
        names.cloned().collect()
    }
}

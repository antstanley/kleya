//! The stored value that a host last had for each shared name.

use crate::{
    error::{Result, SpaceError},
    limits::{ROOT_HISTORY_MAX, SLICE_CAS_ATTEMPTS_MAX},
    model::Blake3Digest,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Names for which a merge leaves this host and the store with one value, or with none.
///
/// The flag says whether the store had that value already before the merge.
pub type Agreed<K, V> = BTreeMap<K, (Option<V>, bool)>;

/// For each name, the stored value that this host last applied to it or published from it.
///
/// A stored value that this host saw and did not apply is not a base. The local value would then
/// look like a newer change, and the next publication would undo the stored one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bases<K: Ord, V> {
    known: BTreeMap<K, V>,
    /// Values that a publication may have stored although its outcome is not known, each with the
    /// snapshot of that publication.
    sent: BTreeMap<K, Vec<(Blake3Digest, Option<V>)>>,
}

impl<K: Ord, V> Default for Bases<K, V> {
    fn default() -> Self {
        Self {
            known: BTreeMap::new(),
            sent: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Clone, V: Clone + PartialEq> Bases<K, V> {
    /// The base of `name` while the store holds `stored`.
    ///
    /// If this host has sent just that value, the publication did take effect, or another host had
    /// the same idea. Either way the local value has been `stored` since, so it is the base.
    #[must_use]
    pub fn get<'a>(&'a self, name: &K, stored: Option<&'a V>) -> Option<&'a V> {
        let sent = self.sent.get(name);
        if sent.is_some_and(|sent| sent.iter().any(|(_, value)| value.as_ref() == stored)) {
            return stored;
        }
        self.known.get(name)
    }

    /// Whether `value` is the base of `name` and no publication is undecided.
    pub(super) fn is_settled(&self, name: &K, value: Option<&V>) -> bool {
        self.known.get(name) == value && !self.sent.contains_key(name)
    }

    /// The values that this host last applied or published.
    pub(super) const fn known(&self) -> &BTreeMap<K, V> {
        &self.known
    }

    /// Whether the store holds just `value` for `name`, as far as this host knows.
    #[must_use]
    pub fn holds(&self, name: &K, value: &V) -> bool {
        self.is_settled(name, Some(value))
    }

    /// Names that have a base or may have one.
    pub fn names(&self) -> impl Iterator<Item = &K> {
        self.known.keys().chain(self.sent.keys())
    }

    /// Note what the publication of `root_snapshot` is about to store. Save this before the write
    /// is sent, so that a host that stops before it learns the outcome does not take its own
    /// values for another's.
    pub fn sending(&mut self, root_snapshot: Blake3Digest, agreed: &Agreed<K, V>) {
        // What the store has already is a base whether or not the publication succeeds.
        self.record(agreed, false);
        for (name, (value, is_stored)) in agreed {
            if *is_stored {
                continue;
            }
            let sent = self.sent.entry(name.clone()).or_default();
            if sent.len() == SLICE_CAS_ATTEMPTS_MAX {
                sent.remove(0);
            }
            sent.push((root_snapshot, value.clone()));
            assert!(sent.len() <= SLICE_CAS_ATTEMPTS_MAX);
        }
    }

    /// Note the names on which this host and the store agree. `published` says that the store now
    /// holds the result of the merge; otherwise only what it held before counts.
    pub fn record(&mut self, agreed: &Agreed<K, V>, published: bool) {
        for (name, (value, is_stored)) in agreed {
            if published || *is_stored {
                self.sent.remove(name);
                self.set(name, value.as_ref());
            }
        }
        if published {
            self.sent.clear();
        }
    }

    /// Note that this host has given `name` the value that the store holds.
    pub fn applied(&mut self, name: &K, value: Option<&V>) {
        self.sent.remove(name);
        self.set(name, value);
    }

    fn set(&mut self, name: &K, value: Option<&V>) {
        match value {
            Some(value) => self.known.insert(name.clone(), value.clone()),
            None => self.known.remove(name),
        };
    }
}

/// Bases of one kind of name, or of all kinds in a slice.
pub trait SharedBases: Default + PartialEq {
    /// Act on the outcomes of earlier publications. `outcome` tells whether the root with a given
    /// snapshot was stored, or `None` if that is still not known.
    fn settle(&mut self, outcome: &dyn Fn(&Blake3Digest) -> Option<bool>);
}

impl<K: Ord + Clone, V: Clone + PartialEq> SharedBases for Bases<K, V> {
    fn settle(&mut self, outcome: &dyn Fn(&Blake3Digest) -> Option<bool>) {
        for (name, mut sent) in std::mem::take(&mut self.sent) {
            sent.retain(|(snapshot, value)| {
                let outcome = outcome(snapshot);
                if outcome == Some(true) {
                    self.set(&name, value.as_ref());
                }
                outcome.is_none()
            });
            if !sent.is_empty() {
                self.sent.insert(name, sent);
            }
        }
    }
}

/// Place of one `SliceRoot` in the history of its slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPosition {
    /// Sequence number of the root (`>= 1`).
    pub seq: u64,
    /// Snapshot that the root names.
    pub root_snapshot: Blake3Digest,
    /// Sequence number of the newest root in this history that replaced a missing or refused one.
    pub repaired_seq: Option<u64>,
    /// Snapshots of the roots directly before this one, the latest first: at most
    /// [`ROOT_HISTORY_MAX`], and none from before `repaired_seq`.
    pub previous: Vec<Blake3Digest>,
}

impl RootPosition {
    /// Position of root `seq` in a history of which nothing else is known.
    #[must_use]
    pub const fn new(seq: u64, root_snapshot: Blake3Digest) -> Self {
        Self {
            seq,
            root_snapshot,
            repaired_seq: None,
            previous: Vec::new(),
        }
    }

    /// Check that `repaired_seq` and `previous` agree with `seq`.
    pub fn check(&self) -> Result<()> {
        let first = self.repaired_seq.unwrap_or(1);
        let is_valid = (1..=self.seq).contains(&first)
            && self.previous.len() <= ROOT_HISTORY_MAX
            && self.previous.len() as u64 <= self.seq - first;
        if is_valid {
            return Ok(());
        }
        Err(SpaceError::Validation {
            reason: "SliceRoot.repaired_seq must be between 1 and its seq, and previous must list \
                     only roots since then"
                .into(),
        })
    }

    /// Whether this is the root that was sent as `(seq, snapshot)`, or a later one.
    fn follows(&self, (seq, snapshot): &(u64, Blake3Digest)) -> bool {
        self.snapshot_of(*seq) == Some(snapshot)
    }

    /// Snapshot of the root `seq` in this history, if it is recent enough.
    fn snapshot_of(&self, seq: u64) -> Option<&Blake3Digest> {
        let back = usize::try_from(self.seq.checked_sub(seq)?).ok()?;
        back.checked_sub(1)
            .map_or(Some(&self.root_snapshot), |at| self.previous.get(at))
    }
}

/// The bases of one slice with the root to which they belong.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SliceBases<T> {
    root: Option<RootPosition>,
    /// Sequence number and snapshot of each publication whose outcome is not known.
    sent: Vec<(u64, Blake3Digest)>,
    /// Bases of everything that the slice holds.
    pub bases: T,
}

impl<T: SharedBases> SliceBases<T> {
    /// The root that was admitted last.
    #[must_use]
    pub const fn root(&self) -> Option<&RootPosition> {
        self.root.as_ref()
    }

    /// Accept a verified root before merging with it, and discard the bases if they belong to
    /// another history of the slice. Returns `true` if it did. Save the result either way.
    ///
    /// A root that replaced a missing or refused one can hold older values than the bases. They
    /// would look like deliberate changes and undo this host's data. Without bases, what the root
    /// lacks is published again, and values that differ are merged as if both sides had changed
    /// them. A host that was away for longer than [`RootPosition::previous`] goes back notices this
    /// by `repaired_seq`, which every later root repeats.
    pub fn admit(&mut self, root: RootPosition) -> Result<bool> {
        root.check()?;
        let is_other_history = self.root.as_ref().map_or_else(
            // The bases come from a root that this host was about to replace. They count only if it
            // did.
            || self.bases != T::default() && !self.sent.iter().any(|sent| root.follows(sent)),
            |last| {
                root.snapshot_of(last.seq).map_or_else(
                    || root.seq < last.seq || root.repaired_seq != last.repaired_seq,
                    |snapshot| *snapshot != last.root_snapshot,
                )
            },
        );
        if is_other_history {
            self.bases = T::default();
            self.sent.clear();
        }
        let sent = std::mem::take(&mut self.sent);
        self.bases.settle(&|snapshot| {
            let (seq, _) = sent.iter().find(|(_, sent)| sent == snapshot)?;
            root.snapshot_of(*seq).map(|stored| stored == snapshot)
        });
        self.sent
            .extend(sent.into_iter().filter(|(seq, _)| *seq > root.seq));
        self.root = Some(root);
        Ok(is_other_history)
    }

    /// Note that `root` is about to be written, so that a later root can tell whether it was. Save
    /// this, with what each part of the bases notes about the same publication, before the write.
    pub fn sending(&mut self, root: &RootPosition) {
        if self.sent.len() == SLICE_CAS_ATTEMPTS_MAX {
            self.sent.remove(0);
        }
        self.sent.push((root.seq, root.root_snapshot));
        assert!(self.sent.len() <= SLICE_CAS_ATTEMPTS_MAX);
    }

    /// Discard the bases before this host merges its copy into a root that replaces a missing or
    /// refused one. Write that root even if the merge finds nothing to publish. An empty store
    /// would otherwise look as if everything had been deleted there.
    pub fn repair(&mut self) {
        *self = Self::default();
    }

    /// Position of the root that follows the one admitted last, with `root_snapshot`.
    /// `replaced_seq` is given only when it replaces a missing or refused one: the highest `seq`
    /// among the refused root and this host's mark, or 0 if there is neither.
    pub fn next(
        &self,
        root_snapshot: Blake3Digest,
        replaced_seq: Option<u64>,
    ) -> Result<RootPosition> {
        let last = self.root.as_ref();
        let last_seq = last.map_or(0, |root| root.seq);
        let highest = last_seq.max(replaced_seq.unwrap_or(0));
        let seq = highest.checked_add(1);
        let seq = seq.ok_or_else(|| SpaceError::Validation {
            reason: "SliceRoot.seq overflow".into(),
        })?;
        let (repaired_seq, previous) = match (last, replaced_seq) {
            (_, Some(_)) => (Some(seq), Vec::new()),
            (None, None) => (None, Vec::new()),
            (Some(last), None) => {
                let previous = std::iter::once(&last.root_snapshot).chain(&last.previous);
                (
                    last.repaired_seq,
                    previous.take(ROOT_HISTORY_MAX).copied().collect(),
                )
            }
        };
        let root = RootPosition {
            seq,
            root_snapshot,
            repaired_seq,
            previous,
        };
        assert!(seq > last_seq);
        assert!(root.check().is_ok());
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Slice = SliceBases<Bases<String, u8>>;

    fn digest(name: &str) -> Blake3Digest {
        Blake3Digest::hash(name.as_bytes())
    }

    fn root(seq: u64, name: &str, repaired_seq: Option<u64>, previous: &[&str]) -> RootPosition {
        RootPosition {
            seq,
            root_snapshot: digest(name),
            repaired_seq,
            previous: previous.iter().map(|name| digest(name)).collect(),
        }
    }

    fn slice() -> Slice {
        let mut slice = Slice::default();
        assert!(!slice.admit(root(5, "five", Some(2), &["four"])).unwrap());
        slice.bases.applied(&"a".into(), Some(&1));
        slice
    }

    fn agreed(value: Option<u8>) -> Agreed<String, u8> {
        [("a".to_owned(), (value, false))].into()
    }

    #[test]
    fn bases_end_with_the_history_they_belong_to() {
        for (next, is_other) in [
            (root(5, "five", Some(2), &["four"]), false),
            (root(6, "six", Some(2), &["five", "four"]), false),
            // Too far away to tell, but nothing was repaired.
            (root(9, "nine", Some(2), &["eight"]), false),
            // Repaired at 6, or at 7 and seen only at 9.
            (root(6, "six", Some(6), &[]), true),
            (root(9, "nine", Some(7), &["eight", "seven"]), true),
            // Repaired by a host that did not know root 5.
            (root(9, "nine", Some(4), &["eight"]), true),
            // The store went back, and hosts that did not notice went on.
            (root(6, "six", Some(2), &["other", "four"]), true),
            (root(5, "other", Some(2), &["four"]), true),
            (root(4, "four", Some(2), &[]), true),
            (root(6, "six", None, &[]), true),
        ] {
            let mut slice = slice();
            assert_eq!(slice.admit(next.clone()).unwrap(), is_other, "{next:?}");
            assert_eq!(slice.bases == Bases::default(), is_other, "{next:?}");
            assert_eq!(slice.root(), Some(&next));
            assert!(!slice.admit(next).unwrap(), "only once");
        }
    }

    #[test]
    fn positions_that_no_writer_makes_are_refused() {
        let many: Vec<String> = (0..=ROOT_HISTORY_MAX).map(|at| at.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        for refused in [
            root(0, "zero", None, &[]),
            root(5, "five", Some(0), &[]),
            root(5, "five", Some(6), &[]),
            root(5, "five", Some(4), &["four", "three"]),
            root(1, "one", None, &["zero"]),
            root(500, "last", None, &many),
        ] {
            let mut slice = slice();
            let before = slice.clone();
            assert!(slice.admit(refused.clone()).is_err(), "{refused:?}");
            assert_eq!(slice, before);
        }
        assert!(slice().admit(root(5, "five", Some(5), &[])).is_ok());
        assert!(slice().admit(root(500, "last", None, &many[1..])).is_ok());
        assert!(slice().admit(root(500, "last", None, &many[2..])).is_ok());
    }

    #[test]
    fn a_new_root_continues_a_history_or_begins_one() {
        let mut slice = slice();
        let next = slice.next(digest("six"), None).unwrap();
        assert_eq!(next, root(6, "six", Some(2), &["five", "four"]));
        slice.sending(&next);
        assert!(!slice.admit(next).unwrap());
        assert!(slice.sent.is_empty(), "it did arrive");
        slice.repair();
        assert_eq!(slice, Slice::default());
        assert_eq!(
            slice.next(digest("six"), Some(5)).unwrap(),
            root(6, "six", Some(6), &[])
        );
        assert_eq!(
            slice.next(digest("one"), None).unwrap(),
            root(1, "one", None, &[])
        );
        for seq in 1..=ROOT_HISTORY_MAX + 2 {
            let next = slice.next(digest(&seq.to_string()), None).unwrap();
            assert_eq!(next.previous.len(), (seq - 1).min(ROOT_HISTORY_MAX));
            assert!(!slice.admit(next).unwrap());
        }
    }

    #[test]
    fn a_later_root_tells_whether_a_publication_took_effect() {
        for (stored, base) in [("mine", Some(2)), ("other", Some(1))] {
            let mut slice = slice();
            let mine = slice.next(digest("mine"), None).unwrap();
            slice.sending(&mine);
            slice.bases.sending(mine.root_snapshot, &agreed(Some(2)));
            slice.admit(root(5, "five", Some(2), &["four"])).unwrap();
            assert_eq!(slice.sent.len(), 1, "it can still arrive");
            // Whatever became of the name since.
            slice
                .admit(root(7, "seven", Some(2), &[stored, "five"]))
                .unwrap();
            assert_eq!(
                slice.bases.get(&"a".into(), None),
                base.as_ref(),
                "{stored}"
            );
            assert!(slice.sent.is_empty() && slice.bases.sent.is_empty());
        }
    }

    #[test]
    fn a_repair_that_another_host_made_first_leaves_no_bases() {
        for (stored, is_mine) in [("mine", true), ("other", false)] {
            let mut slice = slice();
            slice.repair();
            let mine = slice.next(digest("mine"), Some(5)).unwrap();
            slice.sending(&mine);
            // The refused root had this value.
            let agreed = [("a".to_owned(), (Some(1), true))].into();
            slice.bases.sending(mine.root_snapshot, &agreed);
            let is_other = slice.admit(root(6, stored, Some(6), &[])).unwrap();
            assert_eq!(is_other, !is_mine, "{stored}");
            assert_eq!(
                slice.bases.get(&"a".into(), None).is_some(),
                is_mine,
                "{stored}"
            );
        }
    }

    #[test]
    fn a_publication_with_an_unknown_outcome_counts_only_if_its_value_is_stored() {
        let mut bases = Bases::<String, u8>::default();
        let name = "a".to_owned();
        bases.applied(&name, Some(&1));
        bases.sending(digest("first"), &agreed(Some(2)));
        assert_eq!(
            bases.get(&name, Some(&1)),
            Some(&1),
            "it did not take effect"
        );
        assert_eq!(bases.get(&name, Some(&2)), Some(&2), "it did");
        assert_eq!(
            bases.get(&name, Some(&3)),
            Some(&1),
            "another host was first"
        );
        bases.sending(digest("second"), &agreed(None));
        assert_eq!(bases.get(&name, None), None);
        assert_eq!(bases.get(&name, Some(&2)), Some(&2), "an earlier attempt");

        bases.record(&agreed(None), false);
        assert_eq!(bases.get(&name, Some(&2)), Some(&2), "nothing is known yet");
        bases.record(&agreed(None), true);
        assert_eq!(bases, Bases::default());
    }

    #[test]
    fn a_name_is_settled_while_its_value_is_its_base_and_nothing_is_undecided() {
        let (a, b) = ("a".to_owned(), "b".to_owned());
        let mut bases = Bases::<String, u8>::default();
        assert!(bases.is_settled(&a, None) && bases.names().next().is_none());
        bases.applied(&a, Some(&1));
        let settled = [None, Some(&1), Some(&2)].map(|value| bases.is_settled(&a, value));
        assert_eq!(settled, [false, true, false]);
        assert_eq!([&1, &2].map(|value| bases.holds(&a, value)), [true, false]);
        let undecided = [(b.clone(), (Some(1), false))].into();
        bases.sending(digest("first"), &undecided);
        assert!(!bases.is_settled(&b, None) && bases.is_settled(&a, Some(&1)));
        let names: Vec<_> = bases.names().collect();
        assert_eq!(names, [&a, &b]);
    }

    #[test]
    fn a_value_that_the_store_had_before_a_publication_is_a_base_at_once() {
        let mut bases = Bases::default();
        let agreed = [("a", (Some(1), true)), ("b", (Some(1), false))].into();
        bases.sending(digest("first"), &agreed);
        assert_eq!(
            bases.get(&"a", None),
            Some(&1),
            "it was deleted there later"
        );
        assert_eq!(bases.get(&"b", None), None, "it may never have been there");
    }

    #[test]
    fn only_the_latest_attempts_are_remembered() {
        for (attempts, first_is_known) in [
            (SLICE_CAS_ATTEMPTS_MAX - 1, true),
            (SLICE_CAS_ATTEMPTS_MAX, true),
            (SLICE_CAS_ATTEMPTS_MAX + 1, false),
        ] {
            let mut slice = SliceBases::<Bases<String, usize>>::default();
            for value in 0..attempts {
                let next = slice.next(digest(&value.to_string()), None).unwrap();
                let agreed = [("a".into(), (Some(value), false))].into();
                slice.sending(&next);
                slice.bases.sending(next.root_snapshot, &agreed);
            }
            assert_eq!(slice.sent.len(), attempts.min(SLICE_CAS_ATTEMPTS_MAX));
            let first = slice.bases.get(&"a".into(), Some(&0));
            assert_eq!(first.is_some(), first_is_known, "{attempts}");
            assert!(slice
                .bases
                .get(&"a".into(), Some(&(attempts - 1)))
                .is_some());
        }
    }
}

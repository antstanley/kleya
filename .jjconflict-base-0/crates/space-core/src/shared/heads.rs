//! Sets of heads that `jj` keeps as one empty file each: operations and commit tables.
//!
//! `jj` adds a head and removes those that it replaces. Heads of different hosts stand side by
//! side until the next `jj` command merges them. A host's own removals show as names that have a
//! base and are gone locally, so no list of everything that was ever removed is necessary.

use super::{since, Agreed, Bases, Since};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The value of a head, which is there or not. It has a name of its own, because a stored `()`
/// cannot be told from no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Head {
    /// The head is there.
    Here,
}

/// Result of [`merge_heads`].
///
/// Add before you remove, here and in the store: `jj` cannot open a repository without a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadMerge<K: Ord> {
    /// Every host's additions without the heads that a host replaced.
    pub merged: BTreeSet<K>,
    /// Heads that the store lacks.
    pub publish: BTreeSet<K>,
    /// Heads in the store that this host replaced.
    pub retract: BTreeSet<K>,
    /// Heads that this host lacks.
    pub add: BTreeSet<K>,
    /// Local heads that another host replaced.
    pub remove: BTreeSet<K>,
    /// What to pass to [`Bases::sending`] and [`Bases::record`].
    pub agreed: Agreed<K, Head>,
}

impl<K: Ord> HeadMerge<K> {
    /// Whether the store differs from the result.
    #[must_use]
    pub fn publishes(&self) -> bool {
        !self.publish.is_empty() || !self.retract.is_empty()
    }
}

/// Merge the heads of this host with the stored ones.
///
/// If each side has removed what the other one kept, both sets are kept: a head too many costs
/// `jj` a merge, and none at all leaves a repository that it cannot open. For the same reason a
/// side without any head has lost them, and has not replaced those of the other.
#[must_use]
pub fn merge_heads<K: Ord + Clone>(
    bases: &Bases<K, Head>,
    local: &BTreeSet<K>,
    stored: &BTreeSet<K>,
) -> HeadMerge<K> {
    let present = |set: &BTreeSet<K>, name: &K| set.contains(name).then_some(Head::Here);
    let mut merged = BTreeSet::new();
    let has_both = !local.is_empty() && !stored.is_empty();
    for name in local.union(stored) {
        let (here, there) = (present(local, name), present(stored, name));
        let base = bases.get(name, there.as_ref()).filter(|_| has_both);
        let kept = match since(base, here.as_ref(), there.as_ref()) {
            Since::Same | Since::Here => here.is_some(),
            Since::There => there.is_some(),
            // A name is there or not, so one of two different sides always has the base.
            Since::Both => true,
        };
        if kept {
            merged.insert(name.clone());
        }
    }
    if merged.is_empty() {
        // Each has replaced those of the other.
        merged = local.union(stored).cloned().collect();
    }
    let minus = |a: &BTreeSet<K>, b: &BTreeSet<K>| a.difference(b).cloned().collect();
    let result = HeadMerge {
        publish: minus(&merged, stored),
        retract: minus(stored, &merged),
        add: minus(&merged, local),
        remove: minus(local, &merged),
        agreed: agreed(bases, local, stored, &merged),
        merged,
    };
    assert!(result.add.is_disjoint(&result.publish));
    assert_eq!(
        result.merged.is_empty(),
        local.is_empty() && stored.is_empty()
    );
    result
}

fn agreed<K: Ord + Clone>(
    bases: &Bases<K, Head>,
    local: &BTreeSet<K>,
    stored: &BTreeSet<K>,
    merged: &BTreeSet<K>,
) -> Agreed<K, Head> {
    let known = bases.names().chain(local).chain(stored);
    let names: BTreeSet<&K> = known.collect();
    let same = names
        .into_iter()
        .filter(|name| local.contains(name) == merged.contains(name));
    same.map(|name| {
        let is_stored = stored.contains(name) == merged.contains(name);
        (
            name.clone(),
            (merged.contains(name).then_some(Head::Here), is_stored),
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Blake3Digest;

    type Heads = BTreeSet<u8>;

    fn known(heads: &[u8]) -> Bases<u8, Head> {
        let mut bases = Bases::default();
        for head in heads {
            bases.applied(head, Some(&Head::Here));
        }
        bases
    }

    fn merge(base: &[u8], local: &[u8], stored: &[u8]) -> HeadMerge<u8> {
        let set = |heads: &[u8]| heads.iter().copied().collect::<Heads>();
        merge_heads(&known(base), &set(local), &set(stored))
    }

    #[test]
    fn a_side_without_heads_has_replaced_none() {
        // The repository was deleted here, and another host has added head 2 meanwhile.
        let merged = merge(&[1], &[], &[1, 2]);
        assert!(!merged.publishes(), "{merged:?}");
        assert_eq!(merged.add, [1, 2].into());
        // All records are gone, and this host has added head 2.
        let merged = merge(&[1], &[1, 2], &[]);
        assert_eq!(merged.publish, [1, 2].into());
        assert_eq!((merged.add, merged.remove), ([].into(), [].into()));
    }

    #[test]
    fn heads_of_all_hosts_stay_until_one_of_them_replaces_them() {
        // Two hosts replaced head 1 at the same time.
        let merged = merge(&[1], &[2], &[3]);
        assert!(merged.publishes(), "one head is new");
        assert_eq!(merged.merged, [2, 3].into());
        assert_eq!((merged.publish, merged.retract), ([2].into(), [].into()));
        assert_eq!((merged.add, merged.remove), ([3].into(), [].into()));
        // `jj` merged both here.
        let merged = merge(&[2, 3], &[4], &[2, 3]);
        assert_eq!(merged.merged, [4].into());
        assert_eq!(
            (merged.publish, merged.retract),
            ([4].into(), [2, 3].into())
        );
        // Another host did so.
        assert!(merge(&[2, 3], &[2], &[2, 3]).publishes(), "one is gone");
        let merged = merge(&[2, 3], &[2, 3], &[4]);
        assert!(!merged.publishes());
        assert_eq!((merged.add, merged.remove), ([4].into(), [2, 3].into()));
        assert!(merged.publish.is_empty() && merged.retract.is_empty());
    }

    #[test]
    fn a_head_that_was_removed_once_can_come_back() {
        assert_eq!(merge(&[2], &[1, 2], &[2]).publish, [1].into());
        assert_eq!(merge(&[2], &[2], &[1, 2]).add, [1].into());
    }

    #[test]
    fn a_set_of_heads_never_becomes_empty() {
        assert_eq!(merge(&[1, 2], &[1], &[2]).merged, [1, 2].into());
        assert_eq!(merge(&[1], &[], &[1]).merged, [1].into());
        assert_eq!(merge(&[1], &[1], &[]).merged, [1].into());
        assert!(merge(&[1], &[], &[]).merged.is_empty());
    }

    #[test]
    fn a_foreign_head_that_was_only_seen_is_not_a_base() {
        let mut bases = known(&[1]);
        let merged = merge_heads(&bases, &[2].into(), &[1, 3].into());
        assert_eq!(merged.merged, [2, 3].into());
        let agreed = [(1, (None, false)), (2, (Some(Head::Here), false))];
        assert_eq!(merged.agreed, agreed.into());
        bases.sending(Blake3Digest::hash(b"root"), &merged.agreed);
        bases.record(&merged.agreed, true);
        // The host stops before it applies head 3. It is still added, and not retracted.
        let again = merge_heads(&bases, &[2].into(), &merged.merged);
        assert!(!again.publishes());
        assert_eq!(again.add, [3].into());
    }

    #[test]
    fn a_publication_without_an_answer_does_not_bring_a_replaced_head_back() {
        let mut bases = known(&[1]);
        let sent = merge_heads(&bases, &[2].into(), &[1].into());
        bases.sending(Blake3Digest::hash(b"root"), &sent.agreed);
        // It took effect, and `jj` replaced head 2 since.
        let next = merge_heads(&bases, &[4].into(), &sent.merged);
        assert_eq!(next.merged, [4].into());
        assert!(next.add.is_empty());
    }

    #[test]
    fn a_stored_removal_is_no_stored_head() {
        let mut bases = known(&[1]);
        let sent = merge_heads(&bases, &[2].into(), &[1].into());
        bases.sending(Blake3Digest::hash(b"sent"), &sent.agreed);
        let mut stored = Vec::new();
        ciborium::into_writer(&bases, &mut stored).unwrap();
        let read: Bases<u8, Head> = ciborium::from_reader(stored.as_slice()).unwrap();
        assert_eq!(read, bases);
    }
}

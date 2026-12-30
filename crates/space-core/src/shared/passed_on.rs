//! What becomes of the tags and remote-tracking refs in a contribution when its workspace moves to
//! another holder.
//!
//! A ref that the next holder lacks is written, and none is deleted. Nobody else sees them.

use super::{
    contribution::is_tag,
    folding::{Folding, Spellings},
    ref_merge::copy_place,
    refs::{clashes, resolve},
    take_over::copy_name,
    Ancestry, AncestryQuestion, Branches, Oid, RefFiles, RefName,
};
use std::collections::{BTreeMap, BTreeSet};

/// The refs of both hosts, and what is known beside them.
#[derive(Debug, Clone, Copy)]
pub struct PassedOnInput<'a> {
    /// Short name of the host that made the contribution. It ends the names of copies.
    pub author_short: &'a str,
    /// What this host has contributed through the workspace last, or has taken over with it. Empty
    /// if it never held the workspace, or only repeated what the last holder had.
    pub bases: &'a Branches,
    /// All refs of this host.
    pub local: &'a RefFiles,
    /// Tags and remote-tracking refs in the contribution whose objects are here.
    pub contributed: &'a Branches,
    /// What is known about commits.
    pub ancestry: &'a Ancestry,
    /// What the disk ignores on which Git keeps the refs of this host.
    pub folding: Folding,
}

/// What a new holder has to write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassedOn {
    /// New value of each ref that changes.
    pub changes: Branches,
    /// Tags that this host cannot have as they are contributed, with the name of the copy.
    pub diverged: BTreeMap<RefName, RefName>,
    /// Remote-tracking refs that this host cannot have beside its other refs.
    pub left_out: BTreeSet<RefName>,
    /// Questions that would change the result if they were answered.
    pub open: BTreeSet<AncestryQuestion>,
}

/// Add the tags and remote-tracking refs of a contribution to those of its new holder.
///
/// One that is as this host had it last stays what it is here, also if it was deleted here since.
/// A tag of this host stays. Of two values of a remote-tracking ref, the commit that contains the
/// other counts, or else the contributed one: the next fetch corrects it. A missing answer about
/// two commits counts as "neither contains the other".
#[must_use]
pub fn take_passed_on(input: PassedOnInput<'_>) -> PassedOn {
    // A ref without an object is a link, or a file that cannot be read. Both stay.
    let mut refs: BTreeMap<RefName, Option<Oid>> = BTreeMap::new();
    let skipped = input.local.skipped.iter();
    refs.extend(skipped.map(|name| (name.clone(), None)));
    let local = input.local.refs.iter();
    refs.extend(local.map(|(name, value)| (name.clone(), value.oid())));
    let mut spellings = Spellings::new(input.folding, refs.keys());
    let mut done = PassedOn::default();
    let mut copies = Vec::new();
    for (name, theirs) in input.contributed {
        if input.bases.get(name) == Some(theirs) {
            continue;
        }
        let is_written = match refs.get(name) {
            Some(Some(mine)) if mine == theirs => continue,
            Some(None) if leads_to(input.local, name) == Some(*theirs) => continue,
            Some(_) if is_tag(name) => false,
            Some(None) => continue,
            Some(Some(mine)) => {
                let question = AncestryQuestion {
                    ancestor: *theirs,
                    descendant: *mine,
                };
                let is_older = input.ancestry.get(question).unwrap_or_else(|| {
                    done.open.insert(question);
                    false
                });
                if is_older {
                    continue;
                }
                true
            }
            None => !clashes(&refs, name.as_str()),
        };
        if is_written && spellings.add(name.as_str()) {
            refs.insert(name.clone(), Some(*theirs));
            done.changes.insert(name.clone(), *theirs);
        } else if is_tag(name) {
            copies.push((name, *theirs));
        } else {
            done.left_out.insert(name.clone());
        }
    }
    let none = BTreeSet::new();
    for (name, oid) in copies {
        let place = (copy_place(name), input.author_short);
        let copy = copy_name((&refs, &none, &spellings), place, &Some(oid));
        spellings.add(copy.as_str());
        if refs.insert(copy.clone(), Some(oid)).is_none() {
            done.changes.insert(copy.clone(), oid);
        }
        done.diverged.insert(name.clone(), copy);
    }
    assert!(done.diverged.keys().all(is_tag));
    done
}

/// The object that a link among the refs of this host leads to.
fn leads_to(local: &RefFiles, name: &RefName) -> Option<Oid> {
    resolve(&local.refs, local.refs.get(name)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{RefClass, RefValue};

    const AUTHOR: &str = "0a0b0c0d";
    const TAG: &str = "refs/tags/v1";
    const REMOTE: &str = "refs/remotes/origin/main";
    const COPY: &str = "refs/space-diverged/tags/v1-0a0b0c0d";

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    fn oid(first: u8) -> Oid {
        Oid::from_bytes([first; 20]).unwrap()
    }

    fn branches(entries: &[(&str, u8)]) -> Branches {
        let entries = entries.iter();
        entries.map(|(at, of)| (name(at), oid(*of))).collect()
    }

    fn files(entries: &[(&str, u8)]) -> RefFiles {
        let refs = branches(entries).into_iter();
        RefFiles {
            refs: refs.map(|(name, oid)| (name, RefValue::Oid(oid))).collect(),
            ..RefFiles::default()
        }
    }

    fn take(local: &RefFiles, contributed: &[(&str, u8)], ancestry: &Ancestry) -> PassedOn {
        take_since(&[], local, contributed, ancestry)
    }

    fn take_since(
        bases: &[(&str, u8)],
        local: &RefFiles,
        contributed: &[(&str, u8)],
        ancestry: &Ancestry,
    ) -> PassedOn {
        take_on(Folding::default(), bases, local, contributed, ancestry)
    }

    fn take_on(
        folding: Folding,
        bases: &[(&str, u8)],
        local: &RefFiles,
        contributed: &[(&str, u8)],
        ancestry: &Ancestry,
    ) -> PassedOn {
        take_passed_on(PassedOnInput {
            author_short: AUTHOR,
            bases: &branches(bases),
            local,
            contributed: &branches(contributed),
            ancestry,
            folding,
        })
    }

    /// Commit 2 contains commit 1, and 3 is another one.
    fn ancestry() -> Ancestry {
        let mut ancestry = Ancestry::default();
        for ancestor in 1..=3 {
            for descendant in 1..=3 {
                let question = AncestryQuestion {
                    ancestor: oid(ancestor),
                    descendant: oid(descendant),
                };
                let is_ancestor = ancestor == descendant || (ancestor, descendant) == (1, 2);
                ancestry.insert(question, is_ancestor);
            }
        }
        ancestry
    }

    #[test]
    fn a_ref_that_is_missing_is_written_and_none_is_deleted() {
        let local = files(&[("refs/tags/mine", 3), ("refs/remotes/origin/mine", 3)]);
        let both = [(TAG, 1), (REMOTE, 2)];
        let done = take(&local, &both, &ancestry());
        assert_eq!(done.changes, branches(&both));
        assert!(done.diverged.is_empty() && done.open.is_empty(), "{done:?}");
        let same = take(&files(&both), &both, &Ancestry::default());
        assert_eq!(same, PassedOn::default());
        assert_eq!(take(&local, &[], &ancestry()), PassedOn::default());
    }

    #[test]
    fn what_this_host_has_deleted_or_moved_since_stays_so() {
        let both = [(TAG, 1), (REMOTE, 1)];
        for local in [files(&[]), files(&[(TAG, 3), (REMOTE, 3)])] {
            let done = take_since(&both, &local, &both, &Ancestry::default());
            assert_eq!(done, PassedOn::default());
        }
        // The last holder has moved them too, or this host had another value.
        let done = take_since(&both, &files(&[]), &[(TAG, 2), (REMOTE, 2)], &ancestry());
        assert_eq!(done.changes, branches(&[(TAG, 2), (REMOTE, 2)]));
        let done = take_since(&both, &files(&[(TAG, 3)]), &[(TAG, 2)], &ancestry());
        assert_eq!(done.changes, branches(&[(COPY, 2)]));
    }

    #[test]
    fn a_tag_with_another_value_stays_and_the_other_one_is_kept() {
        // It makes no difference that one contains the other.
        let local = files(&[(TAG, 1)]);
        let done = take(&local, &[(TAG, 2)], &ancestry());
        assert_eq!(done.changes, branches(&[(COPY, 2)]));
        assert_eq!(done.diverged, [(name(TAG), name(COPY))].into());
        assert_eq!(done.open, BTreeSet::new());
        // The second time, the copy is there already, unless another one has its name.
        let with_copy = |value| files(&[(TAG, 1), (COPY, value)]);
        let again = take(&with_copy(2), &[(TAG, 2)], &ancestry());
        assert_eq!(again.changes, Branches::new());
        assert_eq!(again.diverged, done.diverged);
        let second = take(&with_copy(3), &[(TAG, 2)], &ancestry());
        let copy = format!("{COPY}-2");
        assert_eq!(second.changes, branches(&[(&copy, 2)]));
    }

    #[test]
    fn of_two_remote_tracking_refs_the_newer_or_the_contributed_one_counts() {
        for (mine, theirs, is_written) in [(1, 2, true), (2, 1, false), (3, 1, true), (1, 3, true)]
        {
            let done = take(&files(&[(REMOTE, mine)]), &[(REMOTE, theirs)], &ancestry());
            let expected = [(REMOTE, theirs)];
            let expected: &[_] = if is_written { &expected } else { &[] };
            assert_eq!(done.changes, branches(expected), "{mine} {theirs}");
            assert!(done.diverged.is_empty() && done.open.is_empty(), "{done:?}");
        }
        let asked = take(&files(&[(REMOTE, 2)]), &[(REMOTE, 1)], &Ancestry::default());
        let question = AncestryQuestion {
            ancestor: oid(1),
            descendant: oid(2),
        };
        assert_eq!(asked.open, [question].into());
    }

    #[test]
    fn a_ref_that_git_cannot_keep_beside_others_is_a_copy_or_is_left_out() {
        let below = [("refs/tags/v1/x", 1), ("refs/remotes/origin/main/x", 1)];
        let done = take(&files(&[(TAG, 3), (REMOTE, 3)]), &below, &ancestry());
        assert_eq!(done.left_out, [name(below[1].0)].into());
        let copy = "refs/space-diverged/tags/v1/x-0a0b0c0d";
        assert_eq!(done.changes, branches(&[(copy, 1)]));
        // Another copy can have the name of the directory.
        let beside = [(TAG, 3), ("refs/space-diverged/tags/v1", 3)];
        let done = take(&files(&beside), &below[..1], &ancestry());
        let copy = "refs/space-diverged/tags-v1-x-0a0b0c0d";
        assert_eq!(done.changes, branches(&[(copy, 1)]));
    }

    #[test]
    fn a_ref_that_a_disk_takes_for_another_one_is_a_copy_or_is_left_out() {
        let folding = Folding {
            ignores_case: true,
            ignores_form: true,
        };
        let theirs = [
            ("refs/remotes/Space/main", 1),
            ("refs/remotes/origin/Foo", 1),
            ("refs/remotes/origin/foo", 2),
            ("refs/tags/V1", 1),
            ("refs/tags/v1", 2),
        ];
        let take = |local: &RefFiles| take_on(folding, &[], local, &theirs, &ancestry());
        let copy = |tag: &str| format!("refs/space-diverged/tags/{tag}-{AUTHOR}");
        // On a disk that tells them apart, all are written.
        let exact = take_since(&[], &files(&[]), &theirs, &ancestry());
        assert_eq!(exact.changes, branches(&theirs));
        assert!(exact.left_out.is_empty() && exact.diverged.is_empty());

        let done = take(&files(&[]));
        let small = copy("v1");
        let written = [theirs[1], theirs[3], (small.as_str(), 2)];
        assert_eq!(done.changes, branches(&written));
        assert_eq!(done.left_out, [name(theirs[0].0), name(theirs[2].0)].into());
        assert_eq!(done.diverged, [(name("refs/tags/v1"), name(&small))].into());
        assert_eq!(take(&files(&written)).changes, Branches::new());

        // This host has the other one, perhaps with a directory of that name.
        let local = files(&[("refs/tags/v1/x", 3), ("refs/remotes/origin/foo", 3)]);
        let done = take(&local);
        let (large, second) = (copy("V1"), format!("{small}-2"));
        let written = [
            ("refs/remotes/origin/foo", 2),
            (large.as_str(), 1),
            (second.as_str(), 2),
        ];
        assert_eq!(done.changes, branches(&written));
        assert_eq!((done.left_out.len(), done.diverged.len()), (2, 2));
    }

    #[test]
    fn links_and_files_that_cannot_be_read_stay() {
        let mut local = files(&[]);
        let link = RefValue::Symbolic(name("refs/remotes/origin/other"));
        local.refs.insert(name(REMOTE), link);
        local.skipped.insert(name(TAG));
        let done = take(&local, &[(TAG, 1), (REMOTE, 1)], &ancestry());
        assert_eq!(done.changes, branches(&[(COPY, 1)]));
        // The contribution has the object that a tag leads to. That is the same tag.
        let mut linked = files(&[("refs/tags/v0", 1)]);
        let link = RefValue::Symbolic(name("refs/tags/v0"));
        linked.refs.insert(name(TAG), link);
        let same = take(&linked, &[(TAG, 1)], &ancestry());
        assert_eq!(same, PassedOn::default());
        let done = take(&linked, &[(TAG, 2)], &ancestry());
        assert_eq!(done.changes, branches(&[(COPY, 2)]));
        // Git finds no ref below one in the place of the directory for copies.
        let dir = name("refs/space-diverged");
        assert_eq!(dir.class(), RefClass::HostLocal);
        local.skipped.insert(dir);
        let done = take(&local, &[(TAG, 1)], &ancestry());
        let beside = "refs/space-diverged-tags-v1-0a0b0c0d";
        assert_eq!(done.changes, branches(&[(beside, 1)]));
    }
}

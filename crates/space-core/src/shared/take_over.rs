//! What becomes of the branches in a contribution when its workspace moves to another holder.
//!
//! The next holder has branches of its own, perhaps from an earlier time at which it held the
//! same workspace. No commit may get lost, and what somebody has done on purpose must stay done.

use super::{
    copy_suffix,
    folding::{Folding, Spellings},
    ref_merge::{copy_place, copy_ref},
    refs::{clashes, has_parent, COPIES_OF_BRANCHES},
    since, Ancestry, AncestryQuestion, HeldRefs, Oid, RefName, Since,
};
use crate::model::WorkspaceName;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

/// Branches by their full name.
pub type Branches = BTreeMap<RefName, Oid>;

/// The three states, and what is known beside them.
#[derive(Debug, Clone, Copy)]
pub struct TakeOverInput<'a> {
    /// Short name of the host that made the contribution. It ends the names of copies.
    pub author_short: &'a str,
    /// Branches that this host has contributed through the workspace last, or has taken over with
    /// it. Empty if it never held the workspace.
    pub bases: &'a Branches,
    /// Branches of this host.
    pub local: &'a Branches,
    /// Names of other refs and unreadable files that no branch may replace.
    pub blocked: &'a BTreeSet<RefName>,
    /// Branches in the contribution whose commits are here.
    pub contributed: &'a Branches,
    /// Names of its branches whose commits are missing. They stay as they are here, because they
    /// were not deleted.
    pub missing: &'a BTreeSet<RefName>,
    /// The current commit of the workspace with that name, if nothing on this host leads to it.
    pub unnamed: Option<(&'a WorkspaceName, Oid)>,
    /// Branches that must not move here.
    pub held: &'a HeldRefs,
    /// What is known about commits.
    pub ancestry: &'a Ancestry,
    /// What the disk ignores on which Git keeps the branches of this host.
    pub folding: Folding,
}

/// What a new holder has to change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakeOver {
    /// New value of each branch that changes, or `None` for one that is deleted.
    pub changes: BTreeMap<RefName, Option<Oid>>,
    /// Branches of which this host has another value, with the name under which it keeps the
    /// contributed one.
    pub diverged: BTreeMap<RefName, RefName>,
    /// The branch that leads to [`TakeOverInput::unnamed`], if it had to be made.
    pub named: Option<RefName>,
    /// Questions that would change the result if they were answered.
    pub open: BTreeSet<AncestryQuestion>,
}

/// Merge the branches of a contribution into those of its new holder.
///
/// A missing answer about two commits counts as "neither contains the other", which only leads to
/// a copy that was not necessary.
#[must_use]
pub fn take_over(input: TakeOverInput<'_>) -> TakeOver {
    let open = RefCell::new(BTreeSet::new());
    let contains = |descendant: Oid, ancestor: Oid| {
        let question = AncestryQuestion {
            ancestor,
            descendant,
        };
        input.ancestry.get(question).unwrap_or_else(|| {
            open.borrow_mut().insert(question);
            false
        })
    };
    let mut result = input.local.clone();
    let mut done = TakeOver::default();
    let mut copies = Vec::new();
    let is_free = |name| !input.held.0.contains(name) && !input.blocked.contains(name);
    // Deletions come first, because `a` can only become a branch once `a/b` is gone.
    for (name, base) in input.bases {
        let is_deleted = !input.contributed.contains_key(name) && !input.missing.contains(name);
        if is_deleted && input.local.get(name) == Some(base) && is_free(name) {
            result.remove(name);
        }
    }
    let there = result.keys().chain(input.blocked);
    let mut spellings = Spellings::new(input.folding, there);
    for (name, theirs) in input.contributed {
        let mine = input.local.get(name);
        let wins = match (since(input.bases.get(name), mine, Some(theirs)), mine) {
            (Since::Same | Since::Here, _) => continue,
            (Since::There, _) | (Since::Both, None) => true,
            (Since::Both, Some(mine)) if contains(*mine, *theirs) => continue,
            (Since::Both, Some(mine)) => contains(*theirs, *mine),
        };
        // A branch that is here already has no name in its way.
        let has_room = mine.is_some() || !clashes(&result, name.as_str());
        if wins && has_room && is_free(name) && spellings.add(name.as_str()) {
            result.insert(name.clone(), *theirs);
        } else {
            copies.push((name, *theirs));
        }
    }
    for (name, oid) in copies {
        let copy = keep_copy((&mut result, &mut spellings), input, copy_place(name), oid);
        done.diverged.insert(name.clone(), copy);
    }
    if let Some((workspace, oid)) = input.unnamed {
        if !result.values().any(|named| *named == oid) {
            let place = (COPIES_OF_BRANCHES, workspace.as_str());
            done.named = Some(keep_copy((&mut result, &mut spellings), input, place, oid));
        }
    }
    for name in input.local.keys().chain(result.keys()) {
        if input.local.get(name) != result.get(name) {
            done.changes.insert(name.clone(), result.get(name).copied());
        }
    }
    done.open = open.into_inner();
    done
}

/// Keep `oid` in `dir` under a name that says from which host and branch, or workspace, it comes.
fn keep_copy(
    (result, spellings): (&mut Branches, &mut Spellings),
    input: TakeOverInput<'_>,
    place: (&str, &str),
    oid: Oid,
) -> RefName {
    let refs = (&*result, input.blocked, &*spellings);
    let copy = copy_name(refs, (place, input.author_short), &oid);
    spellings.add(copy.as_str());
    result.insert(copy.clone(), oid);
    copy
}

/// A name in `dir` for the copy of `tail` of the host `author`, at which `value` is already or
/// that is free.
pub(super) fn copy_name<V: PartialEq>(
    (refs, blocked, spellings): (&BTreeMap<RefName, V>, &BTreeSet<RefName>, &Spellings),
    ((dir, tail), author): ((&str, &str), &str),
    value: &V,
) -> RefName {
    // No number helps if a ref has the name of a directory of the copy. Without directories of its
    // own, the copy has none that a ref can have the name of. If one has the name of `dir` itself,
    // the copy is beside it.
    let (above, last) = dir.rsplit_once('/').unwrap_or(("refs", dir));
    let is_taken = refs.contains_key(dir) || blocked.contains(dir) || !spellings.has_room(dir);
    let dir = if is_taken { above } else { dir };
    let path = format!("{dir}/{tail}");
    let below = path.rsplit_once('/').map_or("", |(below, _)| below);
    let tail = if is_taken {
        format!("{last}-{}", tail.replace('/', "-"))
    } else if has_parent(refs, &path) || !spellings.has_room(below) {
        tail.replace('/', "-")
    } else {
        tail.to_owned()
    };
    let mut number = 1;
    loop {
        let copy = copy_ref(dir, &tail, &copy_suffix(author, number));
        if refs.get(&copy) == Some(value) {
            return copy;
        }
        let is_new = !refs.contains_key(&copy) && !blocked.contains(&copy);
        if is_new && !clashes(refs, copy.as_str()) && spellings.has_room(copy.as_str()) {
            return copy;
        }
        // There are more numbers than refs.
        number += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTHOR: &str = "0a0b0c0d";
    const FOLDING: Folding = Folding {
        ignores_case: true,
        ignores_form: true,
    };

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    /// The commit that contains the changes whose bits are set in `changes`.
    fn commit(changes: u8) -> Oid {
        let mut bytes = [0xc0; 20];
        bytes[19] = changes;
        Oid::from_bytes(bytes).unwrap()
    }

    fn changes(oid: Oid) -> u8 {
        (0..=u8::MAX).find(|bits| commit(*bits) == oid).unwrap()
    }

    fn ancestry() -> Ancestry {
        let mut ancestry = Ancestry::default();
        for (ancestor, descendant) in (0..16).flat_map(|a| (0..16).map(move |b| (a, b))) {
            let question = AncestryQuestion {
                ancestor: commit(ancestor),
                descendant: commit(descendant),
            };
            ancestry.insert(question, ancestor & descendant == ancestor);
        }
        ancestry
    }

    fn branches(entries: &[(&str, u8)]) -> Branches {
        let entries = entries.iter();
        entries
            .map(|(branch, bits)| (name(&format!("refs/heads/{branch}")), commit(*bits)))
            .collect()
    }

    struct Case {
        bases: Branches,
        local: Branches,
        contributed: Branches,
        held: HeldRefs,
        blocked: BTreeSet<RefName>,
        missing: BTreeSet<RefName>,
        unnamed: Option<Oid>,
        folding: Folding,
    }

    impl Case {
        fn new(bases: &[(&str, u8)], local: &[(&str, u8)], contributed: &[(&str, u8)]) -> Self {
            Self {
                bases: branches(bases),
                local: branches(local),
                contributed: branches(contributed),
                held: HeldRefs::default(),
                blocked: BTreeSet::new(),
                missing: BTreeSet::new(),
                unnamed: None,
                folding: Folding::default(),
            }
        }

        fn run(&self, ancestry: &Ancestry) -> (Branches, TakeOver) {
            let workspace = WorkspaceName::new("agent-1").unwrap();
            let done = take_over(TakeOverInput {
                author_short: AUTHOR,
                bases: &self.bases,
                local: &self.local,
                blocked: &self.blocked,
                contributed: &self.contributed,
                missing: &self.missing,
                unnamed: self.unnamed.map(|oid| (&workspace, oid)),
                held: &self.held,
                ancestry,
                folding: self.folding,
            });
            let mut result = self.local.clone();
            for (name, value) in &done.changes {
                result.remove(name);
                result.extend(value.map(|oid| (name.clone(), oid)));
            }
            (result, done)
        }
    }

    #[test]
    fn the_newer_side_wins_and_deletions_stand() {
        let cases = [
            // Only there: new, moved, rewritten, deleted.
            Case::new(&[], &[], &[("main", 1)]),
            Case::new(&[("main", 1)], &[("main", 1)], &[("main", 3)]),
            Case::new(&[("main", 1)], &[("main", 1)], &[("main", 2)]),
            Case::new(
                &[("main", 1), ("old", 1)],
                &[("main", 1), ("old", 1)],
                &[("main", 1)],
            ),
            // `a/b` made room for `a`, and the other way round.
            Case::new(&[("a/b", 1)], &[("a/b", 1)], &[("a", 1)]),
            Case::new(&[("a", 1)], &[("a", 1)], &[("a/b", 1)]),
            // On both sides, but one contains the other.
            Case::new(&[], &[("main", 1)], &[("main", 3)]),
        ];
        for case in cases {
            let (result, done) = case.run(&ancestry());
            assert_eq!(result, case.contributed);
            assert!(done.diverged.is_empty() && done.open.is_empty(), "{done:?}");
        }
        let kept = [
            Case::new(&[("main", 1)], &[], &[("main", 1)]),
            Case::new(&[("main", 1)], &[("main", 2)], &[("main", 1)]),
            Case::new(&[("main", 1)], &[("main", 2)], &[]),
            Case::new(&[], &[("main", 3)], &[("main", 1)]),
            Case::new(&[], &[("main", 1), ("mine", 2)], &[("main", 1)]),
        ];
        for case in kept {
            let (result, done) = case.run(&ancestry());
            assert_eq!(result, case.local);
            assert_eq!(done, TakeOver::default());
        }
    }

    #[test]
    fn a_copy_finds_a_name_below_one_that_is_taken() {
        // Copies of `x` have the name of the directory that a copy of `x-<author>/y` would need.
        let taken = format!("space-diverged/x-{AUTHOR}");
        let below = format!("x-{AUTHOR}/y");
        let case = Case::new(&[], &[(&taken, 4), (&below, 1)], &[(&below, 2)]);
        let (result, done) = case.run(&ancestry());
        let copy = name(&format!("refs/heads/space-diverged/x-{AUTHOR}-y-{AUTHOR}"));
        assert_eq!(result.get(&copy), Some(&commit(2)));
        assert_eq!(done.diverged.len(), 1);
    }

    #[test]
    fn a_copy_is_beside_a_branch_that_has_the_name_of_their_directory() {
        let copy = format!("space-diverged-x-y-{AUTHOR}");
        let mut case = Case::new(&[], &[("x/y", 1)], &[("x/y", 2)]);
        case.blocked.insert(name(COPIES_OF_BRANCHES));
        let (result, done) = case.run(&ancestry());
        assert_eq!(result, branches(&[("x/y", 1), (&copy, 2)]));
        assert_eq!(done.diverged.len(), 1);
        case.local = result;
        assert_eq!(case.run(&ancestry()).1.changes, BTreeMap::new());
    }

    #[test]
    fn a_commit_that_cannot_have_its_branch_gets_a_name_of_its_own() {
        let copy = format!("space-diverged/main-{AUTHOR}");
        let diverged = Case::new(&[], &[("main", 1)], &[("main", 2)]);
        let mut held = Case::new(&[("main", 1)], &[("main", 1)], &[("main", 3)]);
        held.held.0.insert(name("refs/heads/main"));
        let mut blocked = Case::new(&[], &[], &[("main", 3)]);
        blocked.blocked.insert(name("refs/heads/main"));
        let in_the_way = Case::new(&[], &[("main/x", 1)], &[("main", 3)]);
        for case in [diverged, held, blocked, in_the_way] {
            let (result, done) = case.run(&ancestry());
            let mut expected = case.local.clone();
            let main = name("refs/heads/main");
            expected.extend(branches(&[(&copy, changes(case.contributed[&main]))]));
            assert_eq!(result, expected);
            assert_eq!(done.diverged.len(), 1);
        }
        // A copy that is there already is used, and one with another commit is kept.
        let again = Case::new(&[], &[("main", 1), (&copy, 2)], &[("main", 2)]);
        assert_eq!(again.run(&ancestry()).0, again.local);
        let second = Case::new(&[], &[("main", 1), (&copy, 4)], &[("main", 2)]);
        let (result, done) = second.run(&ancestry());
        assert_eq!(done.changes.len(), 1);
        assert_eq!(result.len(), 3);
    }

    /// Git would refuse the second one, or read one in place of the other.
    #[test]
    fn a_branch_that_a_disk_takes_for_another_one_is_a_copy() {
        let copy_of = |tail: &str| format!("space-diverged/{tail}-{AUTHOR}");
        for (local, theirs, copy) in [
            (Some("foo"), "Foo", copy_of("Foo")),
            (Some("foo"), "Foo/bar", copy_of("Foo/bar")),
            (Some("Foo/bar"), "foo", copy_of("foo")),
            (Some("dir/a"), "Dir/b", copy_of("Dir/b")),
            (Some("caf\u{e9}"), "cafe\u{301}", copy_of("cafe\u{301}")),
            // Their directory is there with another spelling.
            (Some("Space-Diverged/x"), "SPACE-diverged/x", {
                format!("space-diverged-SPACE-diverged-x-{AUTHOR}")
            }),
        ] {
            let local: Vec<_> = local.into_iter().map(|name| (name, 1)).collect();
            let mut case = Case::new(&[], &local, &[(theirs, 2)]);
            let (exact, done) = case.run(&ancestry());
            let is_free = !clashes(&case.local, &format!("refs/heads/{theirs}"));
            assert_eq!(done.diverged.is_empty(), is_free, "{theirs}");
            assert_eq!(exact.len(), 2);
            case.folding = FOLDING;
            let (result, done) = case.run(&ancestry());
            let expected = [local, vec![(copy.as_str(), 2)]].concat();
            assert_eq!(result, branches(&expected), "{theirs}");
            assert_eq!(done.diverged.len(), 1);
            // A second time finds the copy.
            case.local = result;
            let (_, done) = case.run(&ancestry());
            assert_eq!((done.changes.len(), done.diverged.len()), (0, 1));
        }
        // Of two in the contribution, one stays. Copies of both need two names as well.
        for (local, expected) in [
            (vec![], vec![("Foo".to_owned(), 1), (copy_of("foo"), 2)]),
            (
                vec![("Foo", 4)],
                vec![
                    ("Foo".to_owned(), 4),
                    (copy_of("Foo"), 1),
                    (copy_of("foo") + "-2", 2),
                ],
            ),
        ] {
            let mut case = Case::new(&[], &local, &[("Foo", 1), ("foo", 2)]);
            case.folding = FOLDING;
            let expected: Vec<_> = expected.iter().map(|(at, of)| (at.as_str(), *of)).collect();
            assert_eq!(case.run(&ancestry()).0, branches(&expected));
        }
        // The last holder has only changed the spelling.
        let mut case = Case::new(&[("foo", 1)], &[("foo", 1)], &[("Foo", 1)]);
        case.folding = FOLDING;
        assert_eq!(case.run(&ancestry()).0, case.contributed);
    }

    #[test]
    fn a_branch_whose_commits_are_missing_is_not_a_deleted_one() {
        let mut case = Case::new(
            &[("main", 1), ("old", 1)],
            &[("main", 1), ("old", 1)],
            &[("new", 3)],
        );
        case.missing.insert(name("refs/heads/main"));
        let (result, done) = case.run(&ancestry());
        assert_eq!(result, branches(&[("main", 1), ("new", 3)]));
        assert_eq!(done.diverged, BTreeMap::new());
    }

    #[test]
    fn a_current_commit_without_a_name_gets_one() {
        let copy = format!("space-diverged/agent-1-{AUTHOR}");
        let mut case = Case::new(&[], &[("main", 1)], &[("topic", 2)]);
        case.unnamed = Some(commit(4));
        let (result, done) = case.run(&ancestry());
        let expected = [("main", 1), ("topic", 2), (&copy, 4)];
        assert_eq!(result, branches(&expected));
        assert_eq!(done.named, Some(name(&format!("refs/heads/{copy}"))));
        // A second time changes nothing.
        case.local = result;
        let (_, done) = case.run(&ancestry());
        assert_eq!((done.named, done.changes), (None, BTreeMap::new()));
        // A branch that is taken over is a name, and so is one of this host.
        for named in [1, 2] {
            case.local = branches(&[("main", 1)]);
            case.unnamed = Some(commit(named));
            let (result, done) = case.run(&ancestry());
            assert_eq!(result, branches(&[("main", 1), ("topic", 2)]));
            assert_eq!(done.named, None);
        }
    }

    #[test]
    fn a_missing_answer_leads_to_a_copy_and_a_question() {
        let case = Case::new(&[], &[("main", 1)], &[("main", 3)]);
        let (result, done) = case.run(&Ancestry::default());
        assert_eq!(done.open.len(), 2);
        assert_eq!(result[&name("refs/heads/main")], commit(1));
        assert_eq!(done.diverged.len(), 1);
    }

    /// Every combination of three branches, of which two are in each other's way.
    #[test]
    fn no_commit_gets_lost_and_a_second_time_changes_nothing() {
        check_every_combination(["a", "a/b", "c"], Folding::default());
        // The same on a disk that ignores case.
        check_every_combination(["a", "a/b", "c"], FOLDING);
        check_every_combination(["a", "A/b", "c"], FOLDING);
        check_every_combination(["a", "A", "c"], FOLDING);
        check_every_combination(["d/a", "D/b", "c"], FOLDING);
    }

    fn check_every_combination(names: [&str; 3], folding: Folding) {
        let ancestry = ancestry();
        let values = [0_u8, 1, 2, 3];
        let state = |number: usize| {
            let picks = [number % 4, number / 4 % 4, number / 16 % 4].map(|at| values[at]);
            let entries: Vec<_> = names
                .into_iter()
                .zip(picks)
                .filter(|(_, v)| *v > 0)
                .collect();
            (picks[0] == 0 || picks[1] == 0).then(|| branches(&entries))
        };
        let states: Vec<Branches> = (0..64).filter_map(state).collect();
        assert_eq!(states.len(), 28);
        for (bases, local) in states
            .iter()
            .flat_map(|b| states.iter().map(move |l| (b, l)))
        {
            for contributed in &states {
                let mut case = Case::new(&[], &[], &[]);
                (case.bases, case.local) = (bases.clone(), local.clone());
                case.folding = folding;
                case.contributed.clone_from(contributed);
                let (result, _) = case.run(&ancestry);
                let is_kept = |oid: &Oid| {
                    let has = |other: &Oid| changes(*other) & changes(*oid) == changes(*oid);
                    result.values().any(has)
                };
                for (name, oid) in contributed {
                    let is_replaced = bases.get(name) == Some(oid);
                    assert!(
                        is_replaced || is_kept(oid),
                        "{bases:?} {local:?} {contributed:?}"
                    );
                }
                for (name, oid) in local {
                    let is_replaced = bases.get(name) == Some(oid);
                    assert!(
                        is_replaced || is_kept(oid),
                        "{bases:?} {local:?} {contributed:?}"
                    );
                }
                assert!(result.keys().all(|name| !clashes(&result, name.as_str())));
                let spellings = Spellings::new(folding, result.keys());
                let mut names = result.keys();
                assert!(names.all(|name| spellings.has_room(name.as_str())));
                case.bases.clone_from(contributed);
                case.local = result;
                assert_eq!(case.run(&ancestry).1.changes, BTreeMap::new());
            }
        }
    }
}

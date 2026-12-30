//! Refs of a workspace that the disk of its holder has no room for under their names.
//!
//! Such a host has a copy with another name, or none of a remote-tracking ref. The next holder can
//! have a disk with room. Without their names there, it would take these refs for deleted, and so
//! would `jj`, whose operations name them. So the host contributes them under their own names.

use super::{
    folding::{Folding, Spellings},
    refs::clashes,
    Branches, ContributedBranches, Oid, PassedOn, RefFiles, RefName, TakeOver,
};
use crate::{Result, SpaceError};
use std::collections::{BTreeMap, BTreeSet};

/// What a host has in place of a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Instead {
    /// This ref, whose value is that of the other one. If it is gone, so is the other one.
    Copy(RefName),
    /// Nothing. The other one is still at this object.
    Nothing(Oid),
}

/// The refs that a workspace has brought to this host and that the disk has no room for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WithoutRoom(BTreeMap<RefName, Instead>);

/// How a workspace was taken over.
#[derive(Debug, Clone, Copy)]
pub struct Placed<'a> {
    /// All refs of this host after that.
    pub refs: &'a RefFiles,
    /// Branches, tags and remote-tracking refs in the contribution whose objects are here.
    pub contributed: &'a Branches,
    /// Names of those whose objects are missing.
    pub missing: &'a BTreeSet<RefName>,
    /// What has become of the branches.
    pub taken: &'a TakeOver,
    /// What has become of the tags and remote-tracking refs.
    pub passed_on: &'a PassedOn,
    /// What the disk ignores on which Git keeps the refs of this host.
    pub folding: Folding,
}

fn has(refs: &RefFiles, name: &RefName) -> bool {
    refs.refs.contains_key(name) || refs.skipped.contains(name)
}

fn value_of(refs: &RefFiles, name: &RefName) -> Option<Oid> {
    refs.refs.get(name)?.oid()
}

impl WithoutRoom {
    /// Whether there are none, as on every disk that tells all names apart.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Read what [`Self::encode`] has written.
    pub fn read(stored: &[u8]) -> Result<Self> {
        let damaged = || SpaceError::Serialization {
            reason: "the list of refs without room is damaged".into(),
        };
        let mut read = Self::default();
        for line in std::str::from_utf8(stored).map_err(|_| damaged())?.lines() {
            let mut parts = line.split(' ');
            let (Some(name), Some(instead), None) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(damaged());
            };
            let instead = match Oid::new(instead) {
                Ok(oid) => Instead::Nothing(oid),
                Err(_) => Instead::Copy(RefName::new(instead)?),
            };
            read.0.insert(RefName::new(name)?, instead);
        }
        Ok(read)
    }

    /// One line for each: its name, and that of the copy or the object.
    #[must_use]
    pub fn encode(&self) -> String {
        let lines = self.0.iter().map(|(name, instead)| match instead {
            Instead::Copy(copy) => format!("{name} {copy}\n"),
            Instead::Nothing(oid) => format!("{name} {oid}\n"),
        });
        lines.collect()
    }

    /// Those after the workspace has come back with another contribution. The ones from before are
    /// `self`.
    #[must_use]
    pub fn after(&self, placed: Placed<'_>) -> Self {
        let mut after = Self::default();
        for (name, instead) in &self.0 {
            let offered = placed.contributed.get(name).copied();
            let is_kept = match instead {
                Instead::Copy(copy) => {
                    let there = value_of(placed.refs, copy);
                    there.is_some() && (there == offered || placed.missing.contains(name))
                }
                Instead::Nothing(oid) => offered == Some(*oid),
            };
            if is_kept && !has(placed.refs, name) {
                after.0.insert(name.clone(), instead.clone());
            }
        }
        let spellings = Spellings::new(placed.folding, placed.refs.refs.keys());
        let is_without =
            |name: &RefName| !has(placed.refs, name) && !spellings.has_room(name.as_str());
        let copies = placed
            .taken
            .diverged
            .iter()
            .chain(&placed.passed_on.diverged);
        let copies = copies.map(|(name, copy)| (name, Instead::Copy(copy.clone())));
        let left_out = placed.passed_on.left_out.iter().filter_map(|name| {
            let oid = placed.contributed.get(name)?;
            Some((name, Instead::Nothing(*oid)))
        });
        let new = copies.chain(left_out).filter(|(name, _)| is_without(name));
        after
            .0
            .extend(new.map(|(name, instead)| (name.clone(), instead)));
        assert!(after.0.keys().all(|name| !has(placed.refs, name)));
        after
    }

    /// The copies of branches that the next takeover replaces, because the last holder has changed
    /// the branch, with the value that this host had them at. `bases` has what it contributed last.
    #[must_use]
    pub fn outdated(
        &self,
        bases: &Branches,
        contributed: &Branches,
        missing: &BTreeSet<RefName>,
    ) -> Branches {
        let copies = self.0.iter().filter_map(|(name, instead)| match instead {
            // One that was contributed under its own name has a base already.
            Instead::Copy(copy) if copy.branch().is_some() && !bases.contains_key(copy) => {
                Some((name, copy))
            }
            _ => None,
        });
        let outdated = copies.filter_map(|(name, copy)| {
            let base = bases.get(name)?;
            let is_same = contributed.get(name) == Some(base) || missing.contains(name);
            (!is_same).then(|| (copy.clone(), *base))
        });
        outdated.collect()
    }

    /// Contribute them from the `refs` of this host under their own names, in place of the copies.
    /// `is_shared` says of which refs all hosts have the value.
    pub fn add_to(
        &self,
        found: &mut ContributedBranches,
        refs: &RefFiles,
        is_shared: impl Fn(&RefName, Oid) -> bool,
    ) {
        for (name, instead) in &self.0 {
            let value = match instead {
                Instead::Copy(copy) => value_of(refs, copy),
                Instead::Nothing(oid) => Some(*oid),
            };
            // The name may be in use for something else by now.
            let Some(oid) = value.filter(|_| !has(refs, name)) else {
                continue;
            };
            let into = if name.branch().is_some() {
                &mut found.branches
            } else {
                &mut found.passed_on
            };
            if clashes(into, name.as_str()) {
                continue;
            }
            if !is_shared(name, oid) {
                into.insert(name.clone(), oid);
            }
            if let Instead::Copy(copy) = instead {
                found.branches.remove(copy);
                found.left_out.remove(copy.as_str());
            }
        }
        assert!(found.branches.keys().all(|name| name.branch().is_some()));
        assert!(found.passed_on.keys().all(|name| name.branch().is_none()));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            contributed_branches, take_over, take_passed_on, Ancestry, HeldRefs, PassedOnInput,
            RefValue, TakeOverInput,
        },
        *,
    };

    const CASE: Folding = Folding {
        ignores_case: true,
        ignores_form: false,
    };
    const A: &str = "0a0a0a0a";
    const C: &str = "0c0c0c0c";

    fn oid(digit: char) -> Oid {
        Oid::new(&digit.to_string().repeat(40)).unwrap()
    }

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    fn refs(list: &[(&str, char)]) -> Branches {
        let refs = list.iter();
        refs.map(|(ref_name, digit)| (name(ref_name), oid(*digit)))
            .collect()
    }

    /// A host with its refs, and what it remembers of the workspace.
    #[derive(Debug, Clone, Default)]
    struct Host {
        folding: Folding,
        refs: Branches,
        bases: Branches,
        without: WithoutRoom,
    }

    impl Host {
        fn new(folding: Folding, list: &[(&str, char)]) -> Self {
            Self {
                folding,
                refs: refs(list),
                ..Self::default()
            }
        }

        fn files(&self) -> RefFiles {
            let refs = self.refs.iter();
            RefFiles {
                refs: refs
                    .map(|(name, oid)| (name.clone(), RefValue::Oid(*oid)))
                    .collect(),
                ..RefFiles::default()
            }
        }

        fn set(&mut self, ref_name: &str, digit: Option<char>) {
            self.refs.remove(ref_name);
            self.refs
                .extend(digit.map(|digit| (name(ref_name), oid(digit))));
        }

        /// Release the workspace.
        fn contribute(&mut self) -> Branches {
            let files = self.files();
            let mut found = contributed_branches(&files);
            self.without.add_to(&mut found, &files, |_, _| false);
            self.bases = found.branches.into_iter().chain(found.passed_on).collect();
            self.bases.clone()
        }

        /// Attach the workspace that `author` had, as the daemon does.
        fn take(&mut self, author: &str, contributed: &Branches) {
            let (branches, others): (Branches, Branches) = contributed
                .clone()
                .into_iter()
                .partition(|(name, _)| name.branch().is_some());
            let none = BTreeSet::new();
            let mut bases = self.bases.clone();
            bases.extend(self.without.outdated(&bases, &branches, &none));
            // The last round finds everything done, and so must decide the same again.
            for _ in 0..2 {
                let local = contributed_branches(&self.files()).branches;
                let blocked = self.refs.keys().filter(|name| !local.contains_key(*name));
                let taken = take_over(TakeOverInput {
                    author_short: author,
                    bases: &bases,
                    local: &local,
                    blocked: &blocked.cloned().collect(),
                    contributed: &branches,
                    missing: &none,
                    unnamed: None,
                    held: &HeldRefs::default(),
                    ancestry: &Ancestry::default(),
                    folding: self.folding,
                });
                let passed_on = take_passed_on(PassedOnInput {
                    author_short: author,
                    bases: &self.bases,
                    local: &self.files(),
                    contributed: &others,
                    ancestry: &Ancestry::default(),
                    folding: self.folding,
                });
                if taken.changes.is_empty() && passed_on.changes.is_empty() {
                    self.without = self.without.after(Placed {
                        refs: &self.files(),
                        contributed,
                        missing: &none,
                        taken: &taken,
                        passed_on: &passed_on,
                        folding: self.folding,
                    });
                    let stored = self.without.encode();
                    assert_eq!(WithoutRoom::read(stored.as_bytes()).unwrap(), self.without);
                    self.bases.clone_from(contributed);
                    return;
                }
                for (name, value) in &taken.changes {
                    self.refs.remove(name);
                    self.refs.extend(value.map(|value| (name.clone(), value)));
                }
                self.refs.extend(passed_on.changes);
            }
            panic!("the second round has changed something");
        }
    }

    const ALL: [(&str, char); 7] = [
        ("refs/heads/Foo", '1'),
        ("refs/heads/foo", '2'),
        ("refs/heads/main", '3'),
        ("refs/remotes/origin/A", '4'),
        ("refs/remotes/origin/a", '5'),
        ("refs/tags/V1", '6'),
        ("refs/tags/v1", '7'),
    ];
    const FOO_COPY: &str = "refs/heads/space-diverged/foo-0a0a0a0a";
    const TAG_COPY: &str = "refs/space-diverged/tags/v1-0a0a0a0a";

    /// The first host with all refs, and one that has taken them over without room for some.
    fn moved() -> (Host, Host) {
        let mut a = Host::new(Folding::default(), &ALL);
        let mut b = Host::new(CASE, &[]);
        b.take(A, &a.contribute());
        let mut expected = refs(&ALL);
        for gone in ["refs/heads/foo", "refs/remotes/origin/a", "refs/tags/v1"] {
            expected.remove(gone);
        }
        expected.extend(refs(&[(FOO_COPY, '2'), (TAG_COPY, '7')]));
        assert_eq!(b.refs, expected);
        assert_eq!(b.without.0.len(), 3);
        (a, b)
    }

    #[test]
    fn names_come_back_from_a_disk_without_room_for_them() {
        let (mut a, mut b) = moved();
        assert_eq!(b.contribute(), refs(&ALL));
        a.take("0b0b0b0b", &b.contribute());
        assert_eq!(a.refs, refs(&ALL));
        let mut c = Host::new(Folding::default(), &[]);
        c.take("0b0b0b0b", &b.contribute());
        assert_eq!((c.refs.clone(), c.without.is_empty()), (refs(&ALL), true));

        // Nothing changes there if the workspace comes back as it was, however often.
        for _ in 0..2 {
            let before = b.clone();
            b.take(C, &c.contribute());
            assert_eq!((&b.refs, &b.without), (&before.refs, &before.without));
            assert_eq!(b.contribute(), refs(&ALL));
        }
    }

    #[test]
    fn work_on_a_copy_is_work_on_the_branch() {
        let (mut a, mut b) = moved();
        b.set(FOO_COPY, Some('8'));
        a.take("0b0b0b0b", &b.contribute());
        let mut expected = refs(&ALL);
        expected.insert(name("refs/heads/foo"), oid('8'));
        assert_eq!(a.refs, expected);

        // A copy that is deleted is a branch that is deleted. A tag stays where it is.
        b.set(FOO_COPY, None);
        b.set(TAG_COPY, None);
        b.bases = a.contribute();
        a.take("0b0b0b0b", &b.contribute());
        expected.remove("refs/heads/foo");
        assert_eq!(a.refs, expected);
    }

    #[test]
    fn a_copy_follows_the_branch_of_the_next_holder() {
        let (mut a, mut b) = moved();
        a.take("0b0b0b0b", &b.contribute());
        a.set("refs/heads/foo", Some('9'));
        a.set("refs/remotes/origin/a", Some('8'));
        b.take(C, &a.contribute());
        assert_eq!(b.refs.get(FOO_COPY), None);
        let copy = "refs/heads/space-diverged/foo-0c0c0c0c";
        assert_eq!(b.refs.get(copy), Some(&oid('9')));
        assert_eq!(b.contribute(), a.contribute());

        // Deleted there, and so here.
        a.set("refs/heads/foo", None);
        b.take(C, &a.contribute());
        assert_eq!(b.refs.get(copy), None);
        assert_eq!(b.contribute(), a.contribute());
    }

    #[test]
    fn a_name_that_is_in_use_again_is_not_that_of_the_copy() {
        let (_, mut b) = moved();
        b.set("refs/heads/Foo", None);
        b.set("refs/heads/foo", Some('9'));
        let found = b.contribute();
        assert_eq!(found.get("refs/heads/foo"), Some(&oid('9')));
        assert_eq!(found.get(FOO_COPY), Some(&oid('2')));
        let none = BTreeSet::new();
        assert!(b.without.outdated(&b.bases, &refs(&[]), &none).is_empty());
        // Git cannot have both.
        b.set("refs/heads/foo", None);
        b.set("refs/heads/foo/bar", Some('9'));
        let found = b.contribute();
        assert_eq!(found.get("refs/heads/foo"), None);
        assert_eq!(found.get(FOO_COPY), Some(&oid('2')));
    }

    #[test]
    fn what_all_hosts_have_is_not_contributed() {
        let (_, b) = moved();
        let files = b.files();
        let mut found = contributed_branches(&files);
        assert!(found.left_out.contains(TAG_COPY));
        let foo = name("refs/heads/foo");
        b.without.add_to(&mut found, &files, |name, value| {
            (name, value) == (&foo, oid('2'))
        });
        assert!(!found.branches.contains_key(&foo));
        assert!(!found.branches.contains_key(FOO_COPY));
        assert_eq!(found.passed_on.get("refs/tags/v1"), Some(&oid('7')));
        assert_eq!(found.left_out, BTreeSet::new());
    }

    /// A copy because of another value has a name for itself on every host.
    #[test]
    fn a_copy_of_another_value_is_none_without_room() {
        for folding in [Folding::default(), CASE] {
            let mut b = Host::new(folding, &[("refs/heads/foo", '1'), ("refs/tags/v1", '2')]);
            b.take(A, &refs(&[("refs/heads/foo", '3'), ("refs/tags/v1", '4')]));
            assert!(b.without.is_empty() && b.refs.len() == 4, "{b:?}");
            let found = b.contribute();
            assert_eq!(found.get(FOO_COPY), Some(&oid('3')));
        }
    }

    #[test]
    fn a_branch_whose_commits_are_missing_keeps_its_copy() {
        let (_, mut b) = moved();
        let offered = b.contribute();
        let missing = BTreeSet::from([name("refs/heads/foo")]);
        let mut others = offered.clone();
        others.remove("refs/heads/foo");
        assert!(b.without.outdated(&b.bases, &others, &missing).is_empty());
        let after = b.without.after(Placed {
            refs: &b.files(),
            contributed: &others,
            missing: &missing,
            taken: &TakeOver::default(),
            passed_on: &PassedOn::default(),
            folding: CASE,
        });
        assert_eq!(after, b.without);
    }

    #[test]
    fn a_damaged_list_is_refused() {
        assert!(WithoutRoom::read(b"").unwrap().is_empty());
        for damaged in [
            "refs/heads/a",
            "refs/heads/a b c",
            "refs/heads/a nowhere",
            "nothing refs/heads/a",
            "\n",
        ] {
            assert!(WithoutRoom::read(damaged.as_bytes()).is_err(), "{damaged}");
        }
        assert!(WithoutRoom::read(&[0xff]).is_err());
    }
}

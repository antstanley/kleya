//! A model of several hosts that change the refs of one repository and publish them.
//!
//! The merges and bases are the real ones. Commits, the store and Git are models. Hosts stop at
//! any point of a publication, lose answers, find refs locked, lose the root and repair it.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod shared_support;

use shared_support::{endpoint, for_seeds, Random};
use space_core::{
    limits::SLICE_CAS_ATTEMPTS_MAX,
    model::Blake3Digest,
    shared::{
        merge_refs, merge_refs_of_limited_writer, Ancestry, HeldRefs, Oid, RefBases, RefMap,
        RefMerge, RefMergeInput, RefName, RefValue, RootPosition, SliceBases,
    },
};
use std::collections::{BTreeMap, BTreeSet};

type Commits = BTreeSet<Oid>;

const NAMES: [&str; 9] = [
    "refs/heads/main",
    "refs/heads/feat",
    "refs/heads/feat/x",
    "refs/heads/feat/x/y",
    "refs/heads/fix",
    "refs/tags/v1",
    "refs/notes/a",
    "refs/remotes/origin/main",
    "refs/remotes/origin/main/x",
];

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn is_remote(name: &RefName) -> bool {
    name.as_str().starts_with("refs/remotes/")
}

#[derive(Debug, Clone)]
struct Root {
    at: RootPosition,
    refs: RefMap,
}

/// The root that a repair replaces, if there is one.
#[derive(Clone)]
struct Replaced(Option<RootPosition>);

struct Host {
    number: usize,
    is_limited: bool,
    local: RefMap,
    held: HeldRefs,
    shown: BTreeMap<RefName, Oid>,
    /// Kept on disk, like the mark.
    slice: SliceBases<RefBases>,
    mark: Option<RootPosition>,
    /// Every value that a ref has had here since it last discarded its bases.
    had: BTreeSet<(RefName, Oid)>,
    /// When its refs were last read for a merge, and what they are since without its user.
    read_at: usize,
    synced: RefMap,
    /// The last value of each ref that was the same here and in the store.
    settled: RefMap,
    /// Commits that its user has given a name again since then.
    revived: BTreeSet<(RefName, Oid)>,
    /// Refs that its user has made and that it has not published yet.
    created: BTreeSet<RefName>,
    /// When it last discarded its bases. It cannot know what was deleted before.
    forgot_at: usize,
    /// When its user last changed a ref.
    changed_at: BTreeMap<RefName, usize>,
}

struct World {
    random: Random,
    now: usize,
    /// Each commit with all that it contains, itself included.
    commits: BTreeMap<Oid, Commits>,
    /// Commits of remote-tracking refs, which a remote has as well.
    fetched: Commits,
    /// Commits that were in the store only when it lost its root.
    dropped: Commits,
    /// Every ref that has ever contained a commit, anywhere.
    named: BTreeMap<Oid, BTreeSet<RefName>>,
    /// Refs from which a user has removed a commit, or a merge that left it under another name.
    released: BTreeSet<(Oid, RefName)>,
    hosts: Vec<Host>,
    root: Option<Root>,
    history: Vec<Root>,
    /// When a ref was deleted in the store, and what it was then.
    deleted_at: BTreeMap<RefName, (usize, Option<Oid>)>,
    trace: Vec<String>,
}

/// How a synchronization can go wrong.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Luck {
    Good,
    Bad,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let count = 2 + random.below(3);
        let limited = random.below(3);
        let hosts = (0..count).map(|number| Host {
            number,
            is_limited: number > 0 && limited == 0 && number + 1 == count,
            local: RefMap::from([(name("HEAD"), RefValue::Symbolic(name(NAMES[0])))]),
            held: HeldRefs::default(),
            shown: BTreeMap::new(),
            slice: SliceBases::default(),
            mark: None,
            had: BTreeSet::new(),
            changed_at: BTreeMap::new(),
            read_at: 0,
            synced: RefMap::new(),
            settled: RefMap::new(),
            forgot_at: 0,
            created: BTreeSet::new(),
            revived: BTreeSet::new(),
        });
        Self {
            hosts: hosts.collect(),
            random,
            now: 0,
            commits: BTreeMap::new(),
            fetched: Commits::new(),
            dropped: Commits::new(),
            named: BTreeMap::new(),
            released: BTreeSet::new(),
            root: None,
            history: Vec::new(),
            deleted_at: BTreeMap::new(),
            trace: Vec::new(),
        }
    }

    fn commit(&mut self, parents: &[Oid]) -> Oid {
        let oid = Oid::new(&format!("{:040x}", self.commits.len() + 1)).unwrap();
        let mut contained: Commits = [oid].into();
        for parent in parents {
            contained.extend(&self.commits[parent]);
        }
        self.commits.insert(oid, contained);
        oid
    }

    fn reach<'a>(&self, refs: impl IntoIterator<Item = &'a RefMap>) -> Commits {
        let oids = refs
            .into_iter()
            .flat_map(RefMap::values)
            .filter_map(RefValue::oid);
        oids.flat_map(|oid| self.commits[&oid].iter().copied())
            .collect()
    }

    fn all_refs(&self) -> Vec<&RefMap> {
        let hosts = self.hosts.iter().map(|host| &host.local);
        hosts
            .chain(self.root.iter().map(|root| &root.refs))
            .collect()
    }

    /// One command of a user.
    fn edit(&mut self, at: usize) {
        let local = self.hosts[at].local.clone();
        let mut names: Vec<RefName> = NAMES.iter().copied().map(name).collect();
        names.extend(local.keys().filter(|name| name.as_str() != "HEAD").cloned());
        let target = self.random.pick(&names);
        let old = local.get(&target).and_then(RefValue::oid);
        let mut oids: Vec<Oid> = local.values().filter_map(RefValue::oid).collect();
        oids.extend(self.hosts[at].shown.values());
        let action = self.random.below(12);
        let new = match (action, old) {
            (0..=3, Some(old)) => Some(self.commit(&[old])),
            (4, Some(old)) => {
                // Amend: another commit on top of a part of what this one contains.
                let below: Vec<Oid> = self.commits[&old].iter().copied().collect();
                let parent = self.random.pick(&below);
                Some(if parent == old {
                    self.commit(&[])
                } else {
                    self.commit(&[parent])
                })
            }
            (5, Some(old)) => {
                let below: Vec<Oid> = self.commits[&old].iter().copied().collect();
                Some(self.random.pick(&below))
            }
            (6 | 7, Some(old)) => {
                let other = self.random.pick(&oids);
                Some(self.commit(&[old, other]))
            }
            (8 | 9, Some(_)) => None,
            (10, _) if !oids.is_empty() => Some(self.random.pick(&oids)),
            (_, None) if action < 6 => Some(self.commit(&[])),
            _ => return self.hold(at, &target),
        };
        if new == old || (new.is_none() && self.hosts[at].held.0.contains(&target)) {
            return;
        }
        if new.is_some() && clashes(&local, &target) {
            return self.rename(at, &target);
        }
        if is_remote(&target) {
            let fetched = new.map_or_default(|new| self.commits[&new].clone());
            self.fetched.extend(fetched);
        }
        self.set(at, &target, new);
    }

    /// `git switch`, and `git switch --detach`.
    fn hold(&mut self, at: usize, target: &RefName) {
        let is_branch = target.branch().is_some();
        let is_unborn = !self.hosts[at].local.contains_key(target);
        let held = &mut self.hosts[at].held.0;
        held.clear();
        if is_branch && !(is_unborn && clashes(&self.hosts[at].local, target)) {
            self.hosts[at].held.0.insert(target.clone());
        }
        self.note(format!("{at} holds {:?}", self.hosts[at].held.0));
    }

    /// Move the branch that is in the way of `target` there: `git branch -m feat feat/x`.
    fn rename(&mut self, at: usize, target: &RefName) {
        let local = &self.hosts[at].local;
        let in_the_way: Vec<RefName> = local
            .keys()
            .filter(|other| {
                clashes(
                    &RefMap::from([((*other).clone(), local[*other].clone())]),
                    target,
                )
            })
            .cloned()
            .collect();
        let [other] = in_the_way.as_slice() else {
            return;
        };
        if self.hosts[at].held.0.contains(other) || is_remote(other) {
            return;
        }
        let oid = local[other].oid();
        self.set(at, other, None);
        self.set(at, target, oid);
    }

    fn set(&mut self, at: usize, name: &RefName, oid: Option<Oid>) {
        self.now += 1;
        let host = &mut self.hosts[at];
        host.changed_at.insert(name.clone(), self.now);
        let old = host.local.get(name).and_then(RefValue::oid);
        host.put(name, oid.map(RefValue::Oid));
        let (value, old, new) = (oid, self.contained(old), self.contained(oid));
        for oid in old.difference(&new) {
            self.released.insert((*oid, name.clone()));
        }
        if oid.is_some() && !self.hosts[at].settled.contains_key(name) {
            self.hosts[at].created.insert(name.clone());
        }
        // Whoever changes a ref and changes it back has done nothing that others could see.
        let settled = self.hosts[at].settled.get(name).and_then(RefValue::oid);
        if settled == value {
            let revived = self.hosts[at].take_revived(name);
            self.released
                .extend(revived.into_iter().map(|(name, oid)| (oid, name)));
        }
        for oid in new {
            self.named.entry(oid).or_default().insert(name.clone());
            if settled != value && self.released.remove(&(oid, name.clone())) {
                self.hosts[at].revived.insert((name.clone(), oid));
            }
        }
        self.note(format!("{at} sets {name} to {}", short(oid)));
    }

    fn contained(&self, value: Option<Oid>) -> Commits {
        value.map_or_default(|oid| self.commits[&oid].clone())
    }

    /// A merge has moved a ref on a host or in the store.
    fn moved_by_merge(&mut self, name: &RefName, old: Option<Oid>, new: Option<Oid>) {
        let (old, new) = (self.contained(old), self.contained(new));
        for oid in &new {
            self.named.entry(*oid).or_default().insert(name.clone());
        }
        let others = self
            .all_refs()
            .into_iter()
            .flatten()
            .filter(|(other, _)| *other != name);
        let others: BTreeSet<Oid> = others.filter_map(|(_, value)| value.oid()).collect();
        for oid in old.difference(&new) {
            // A copy follows its ref when the user rewrites the commit.
            let mut names = self.named[oid]
                .iter()
                .filter(|source| is_copy_of(name, source));
            let is_rewritten = names.any(|source| self.released.contains(&(*oid, source.clone())));
            if is_rewritten || others.iter().any(|other| self.commits[other].contains(oid)) {
                self.released.insert((*oid, name.clone()));
            }
        }
    }

    fn note(&mut self, line: String) {
        self.trace.push(line);
    }

    /// Merge, publish and apply, or a part of that.
    fn sync(&mut self, at: usize, luck: Luck) {
        for _ in 0..SLICE_CAS_ATTEMPTS_MAX {
            let Some((stored, replaced)) = self.read_root(at) else {
                return;
            };
            let merge = self.merge(at, &stored, luck);
            if !merge.publishes() && replaced.is_none() {
                self.hosts[at].slice.bases.record(&merge, true);
                return self.apply(at, &merge, true, luck);
            }
            let next = self.next_root(at, replaced.as_ref());
            self.hosts[at].slice.sending(&next);
            self.hosts[at].note_tried(&merge.stored);
            self.hosts[at]
                .slice
                .bases
                .sending(next.root_snapshot, &merge);
            // Others go on while this host uploads, and so does its own user.
            if luck == Luck::Bad && self.random.one_in(4) {
                let other = self.random.below(self.hosts.len());
                if other == at {
                    self.edit(at);
                } else {
                    self.sync(other, Luck::Good);
                }
            }
            if luck == Luck::Bad && self.random.one_in(8) {
                self.note(format!("{at} cannot reach the store"));
                self.hosts[at].slice.bases.record(&merge, false);
                return self.apply(at, &merge, false, luck);
            }
            if self.root.as_ref().map(|root| root.at.clone()) != self.seen(at, replaced.clone()) {
                self.note(format!("{at} is too late"));
                continue;
            }
            self.write_root(at, &merge, next, replaced.is_some());
            if luck == Luck::Bad && self.random.one_in(5) {
                return self.note(format!("{at} stops before it knows that it has published"));
            }
            let root = self.root.clone().unwrap();
            self.hosts[at].mark = Some(root.at.clone());
            self.hosts[at].slice.admit(root.at).unwrap();
            self.hosts[at].slice.bases.record(&merge, true);
            return self.apply(at, &merge, true, luck);
        }
    }

    /// Position of the root that this host has read, whether it accepted it or not.
    fn seen(&self, at: usize, replaced: Option<Replaced>) -> Option<RootPosition> {
        let last = || self.hosts[at].slice.root().cloned();
        replaced.map_or_else(last, |root| root.0)
    }

    /// The stored refs, and the position of a root that has to be replaced.
    fn read_root(&mut self, at: usize) -> Option<(RefMap, Option<Replaced>)> {
        let host = &mut self.hosts[at];
        let found = self.root.as_ref();
        let is_older = match (&host.mark, found) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(mark), Some(root)) => {
                let is_other = root.at.seq == mark.seq && root.at != *mark;
                root.at.seq < mark.seq || is_other
            }
        };
        if !is_older {
            let Some(root) = found else {
                return Some((RefMap::new(), None));
            };
            host.mark = Some(root.at.clone());
            if host.slice.admit(root.at.clone()).unwrap() {
                host.forgot_at = self.now;
                host.had.clear();
            }
            return Some((root.refs.clone(), None));
        }
        if host.is_limited {
            return None;
        }
        host.slice.repair();
        host.had.clear();
        let refs = found.map_or_default(|root| root.refs.clone());
        Some((refs, Some(Replaced(found.map(|root| root.at.clone())))))
    }

    fn merge(&mut self, at: usize, stored: &RefMap, luck: Luck) -> RefMerge {
        self.hosts[at].read_at = self.now;
        self.hosts[at].synced = self.hosts[at].local.clone();
        self.hosts[at].note_shared(stored);
        let is_silent = luck == Luck::Bad && self.random.one_in(10);
        let host = &self.hosts[at];
        let mut ancestry = Ancestry::default();
        for round in 0.. {
            let input = RefMergeInput {
                endpoint: &endpoint(host.number),
                bases: &host.slice.bases,
                local: &host.local,
                stored,
                skipped: &BTreeSet::new(),
                held: &host.held,
                ancestry: &ancestry,
            };
            let merge = if host.is_limited {
                merge_refs_of_limited_writer(&input)
            } else {
                merge_refs(&input)
            };
            if merge.open.is_empty() || is_silent {
                return merge;
            }
            assert!(round < 10, "the questions end");
            for question in merge.open {
                let contained = self.commits[&question.descendant].contains(&question.ancestor);
                ancestry.insert(question, contained);
            }
        }
        unreachable!()
    }

    fn next_root(&mut self, at: usize, replaced: Option<&Replaced>) -> RootPosition {
        self.now += 1;
        let host = &self.hosts[at];
        let mark = host.mark.as_ref().map_or(0, |mark| mark.seq);
        let replaced_seq =
            replaced.map(|root| root.0.as_ref().map_or(0, |root| root.seq).max(mark));
        let snapshot = Blake3Digest::hash(format!("{}", self.now).as_bytes());
        host.slice.next(snapshot, replaced_seq).unwrap()
    }

    fn write_root(&mut self, at: usize, merge: &RefMerge, next: RootPosition, is_repair: bool) {
        self.now += 1;
        assert!(
            !self.hosts[at].is_limited,
            "a limited writer publishes nothing"
        );
        assert_no_clash(&merge.stored);
        if is_repair {
            self.hosts[at].forgot_at = self.now;
        }
        let before = self.root.take().map_or_default(|root| root.refs);
        self.note(format!(
            "{at} publishes root {} {}",
            next.seq,
            print(&merge.stored)
        ));
        self.check_deliberate(at, &before, &merge.stored);
        let host = &mut self.hosts[at];
        host.created.retain(|name| {
            let synced = host.synced.get(name);
            synced.is_none() || synced != merge.stored.get(name)
        });
        host.note_shared(&merge.stored);
        for name in before
            .keys()
            .filter(|name| !merge.stored.contains_key(*name))
        {
            let was = before[name].oid();
            self.deleted_at
                .insert(name.clone(), (self.hosts[at].read_at, was));
        }
        let root = Root {
            at: next,
            refs: merge.stored.clone(),
        };
        self.history.push(root.clone());
        self.root = Some(root);
        let names: BTreeSet<&RefName> = before.keys().chain(merge.stored.keys()).collect();
        for name in names {
            let value = |refs: &RefMap| refs.get(name).and_then(RefValue::oid);
            let (old, new) = (value(&before), value(&merge.stored));
            self.moved_by_merge(name, old, new);
            // This host has had just this value and its user has changed it, maybe before another
            // host went back to it.
            let host = &self.hosts[at];
            let is_seen = old.is_some_and(|old| host.had.contains(&(name.clone(), old)));
            if is_seen && value(&host.synced) == new {
                let gone = &self.contained(old) - &self.contained(new);
                self.released
                    .extend(gone.into_iter().map(|oid| (oid, name.clone())));
            }
        }
    }

    /// Every change to the store is one that a user made with the old value at hand, or keeps all
    /// commits of the old value.
    fn check_deliberate(&self, at: usize, before: &RefMap, after: &RefMap) {
        let host = &self.hosts[at];
        let short_name = endpoint(host.number).short_hex();
        let names: BTreeSet<&RefName> = before.keys().chain(after.keys()).collect();
        for name in names {
            let (old, new) = (before.get(name), after.get(name));
            if old == new || name.as_str() == "HEAD" {
                continue;
            }
            let (old, new) = (old.and_then(RefValue::oid), new.and_then(RefValue::oid));
            if let Some(old) = old {
                let is_kept = new.is_some_and(|new| self.commits[&new].contains(&old));
                let is_seen = host.had.contains(&(name.clone(), old));
                let is_own_copy = name.as_str().contains(&short_name);
                assert!(
                    is_kept || is_seen || is_own_copy,
                    "{name} was not {at}'s to change"
                );
            } else if let Some((deleted_at, was)) = self.deleted_at.get(name) {
                // A host that never had the deleted ref has made one of its own.
                let is_other = was.is_some_and(|was| !host.had.contains(&(name.clone(), was)));
                if is_other || host.created.contains(name) {
                    continue;
                }
                let changed_at = host.changed_at.get(name).copied().unwrap_or(0);
                let is_undone = *deleted_at > changed_at.max(host.forgot_at);
                let is_copy = name.as_str().contains("space-diverged");
                assert!(!is_undone || is_copy, "{at} brings {name} back");
            }
        }
    }

    fn apply(&mut self, at: usize, merge: &RefMerge, published: bool, luck: Luck) {
        let mut done = Vec::new();
        self.hosts[at].shown.clone_from(&merge.shown);
        for change in &merge.changes {
            if luck == Luck::Bad && self.random.one_in(12) {
                done.push(format!("{} is locked", change.name));
                continue;
            }
            if luck == Luck::Bad && self.random.one_in(20) {
                done.push("stops".to_owned());
                break;
            }
            let host = &mut self.hosts[at];
            // The user may have checked it out during the upload.
            let is_held = host.held.0.contains(&change.name);
            let is_free = change.to.is_none() || !clashes(&host.local, &change.name);
            if (change.after_publish && !published)
                || host.local.get(&change.name) != change.from.as_ref()
                || !is_free
                || is_held
            {
                continue;
            }
            host.put(&change.name, change.to.clone());
            host.slice.bases.applied(change);
            host.created.remove(&change.name);
            put(&mut host.synced, &change.name, change.to.as_ref());
            put(&mut host.settled, &change.name, change.to.as_ref());
            host.take_revived(&change.name);
            let oid = |value: &Option<RefValue>| value.as_ref().and_then(RefValue::oid);
            self.moved_by_merge(&change.name, oid(&change.from), oid(&change.to));
            let to = short(oid(&change.to));
            done.push(format!("{} becomes {to}", change.name));
        }
        self.note(format!("{at} applies: {}", done.join(", ")));
        assert_no_clash(&self.hosts[at].local);
    }

    /// The store loses its root, or goes back to an older one. No host is told.
    fn lose_root(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let before = self.reach(self.all_refs());
        let older = self
            .random
            .one_in(2)
            .then(|| self.random.pick(&self.history));
        let lost = std::mem::replace(&mut self.root, older);
        // Deletions since then are lost like everything else.
        self.deleted_at.clear();
        self.note(format!(
            "the root is now {:?}",
            self.root.as_ref().map(|root| root.at.seq)
        ));
        let after = self.reach(self.all_refs());
        self.dropped.extend(before.difference(&after));
        for (name, value) in lost.map_or_default(|root| root.refs) {
            let now = self
                .root
                .as_ref()
                .and_then(|root| root.refs.get(&name)?.oid());
            self.moved_by_merge(&name, value.oid(), now);
        }
    }

    /// A commit that no ref contains any more was removed on purpose from each that did.
    fn check_no_loss(&self) {
        let reached = self.reach(self.all_refs());
        for (oid, names) in &self.named {
            let is_exempt = self.dropped.contains(oid) || self.fetched.contains(oid);
            if is_exempt || reached.contains(oid) {
                continue;
            }
            for name in names {
                let is_released = self.released.contains(&(*oid, name.clone()));
                assert!(is_released, "{} of {name} is lost", short(Some(*oid)));
            }
        }
    }

    /// Without further edits, all hosts come to the same refs and stay there.
    fn settle(&mut self) {
        for host in &mut self.hosts {
            host.held.0.clear();
        }
        let mut quiet = 0;
        for round in 0.. {
            assert!(round < 12, "the hosts do not agree");
            let before = self.root.as_ref().map(|root| root.at.clone());
            let locals: Vec<RefMap> = self.hosts.iter().map(|host| host.local.clone()).collect();
            for at in 0..self.hosts.len() {
                self.sync(at, Luck::Good);
            }
            let is_same = self.root.as_ref().map(|root| root.at.clone()) == before
                && self
                    .hosts
                    .iter()
                    .zip(&locals)
                    .all(|(host, local)| host.local == *local);
            quiet = if is_same { quiet + 1 } else { 0 };
            if quiet == 2 {
                break;
            }
        }
        self.check_no_loss();
        let stored = self.root.as_ref().map_or_default(|root| root.refs.clone());
        for at in 0..self.hosts.len() {
            if self.hosts[at].is_limited {
                self.check_limited(at, &stored);
            } else {
                assert_eq!(self.hosts[at].local, stored, "host {at}");
                assert!(self.hosts[at].shown.is_empty());
            }
        }
        for name in stored.keys().filter_map(RefName::branch) {
            let Some(copied) = name.strip_prefix("space-diverged/") else {
                continue;
            };
            // Copies of copies, which users have moved, belong to the copy.
            let Some((copied, "a1a1a1a1" | "a2a2a2a2" | "a3a3a3a3" | "a4a4a4a4")) =
                copied.split_once('-')
            else {
                continue;
            };
            let oid = |branch: &str| {
                stored
                    .get(format!("refs/heads/{branch}").as_str())
                    .and_then(RefValue::oid)
            };
            if let (Some(copy), Some(now)) = (oid(name), oid(copied)) {
                assert!(
                    !self.commits[&now].contains(&copy),
                    "{name} is not needed any more"
                );
            }
        }
    }

    fn check_limited(&mut self, at: usize, stored: &RefMap) {
        // It waits if it knows a newer root than the hosts that could repair the slice.
        if self.hosts[at].slice.root() != self.root.as_ref().map(|root| &root.at) {
            return;
        }
        let merge = self.merge(at, stored, Luck::Good);
        let host = &self.hosts[at];
        let names: BTreeSet<&RefName> = host.local.keys().chain(stored.keys()).collect();
        for name in names {
            let is_shared = host.local.get(name) == stored.get(name);
            let is_known = merge.kept.contains(name) || merge.withheld.contains(name);
            assert_eq!(is_shared, !is_known, "{name}");
        }
    }
}

fn put(refs: &mut RefMap, name: &RefName, value: Option<&RefValue>) {
    match value {
        Some(value) => refs.insert(name.clone(), value.clone()),
        None => refs.remove(name),
    };
}

impl Host {
    fn take_revived(&mut self, name: &RefName) -> BTreeSet<(RefName, Oid)> {
        let of_name = |entry: &(RefName, Oid)| entry.0 == *name;
        let taken = self
            .revived
            .iter()
            .filter(|entry| of_name(entry))
            .cloned()
            .collect();
        self.revived.retain(|entry| !of_name(entry));
        taken
    }

    /// Remember every value that is about to be stored. It may turn up there later.
    fn note_tried(&mut self, stored: &RefMap) {
        let own = stored
            .iter()
            .filter(|(name, value)| self.synced.get(*name) == Some(*value));
        let own: Vec<_> = own
            .filter_map(|(name, value)| Some((name.clone(), value.oid()?)))
            .collect();
        self.had.extend(own);
    }

    /// Remember every ref that was the same in the store when the refs were read.
    fn note_shared(&mut self, stored: &RefMap) {
        let known: BTreeSet<RefName> = self.settled.keys().chain(stored.keys()).cloned().collect();
        for name in known {
            let value = stored.get(&name);
            if self.synced.get(&name) == value {
                put(&mut self.settled, &name, value);
                self.take_revived(&name);
                let oid = value.and_then(RefValue::oid);
                self.had.extend(oid.map(|oid| (name, oid)));
            }
        }
    }

    fn put(&mut self, name: &RefName, value: Option<RefValue>) {
        if let Some(oid) = value.as_ref().and_then(RefValue::oid) {
            self.had.insert((name.clone(), oid));
        }
        match value {
            Some(value) => self.local.insert(name.clone(), value),
            None => self.local.remove(name),
        };
    }
}

fn is_copy_of(copy: &RefName, source: &RefName) -> bool {
    let tail = |name: &RefName| {
        let name = name
            .as_str()
            .trim_start_matches("refs/")
            .trim_start_matches("heads/");
        name.trim_start_matches("space-diverged/").replace('/', "-")
    };
    copy.as_str().contains("space-diverged/") && tail(copy).starts_with(&(tail(source) + "-a"))
}

fn clashes(refs: &RefMap, name: &RefName) -> bool {
    let is_dir_of = |dir: &str, path: &str| path.starts_with(&format!("{dir}/"));
    refs.keys().any(|other| {
        is_dir_of(other.as_str(), name.as_str()) || is_dir_of(name.as_str(), other.as_str())
    })
}

fn assert_no_clash(refs: &RefMap) {
    for name in refs.keys() {
        assert!(
            !clashes(refs, name),
            "{name} cannot be kept in {}",
            print(refs)
        );
    }
}

fn short(oid: Option<Oid>) -> String {
    oid.map_or_else(
        || "nothing".into(),
        |oid| format!("c{}", oid.to_string().trim_start_matches('0')),
    )
}

fn print(refs: &RefMap) -> String {
    let one = |(name, value): (&RefName, &RefValue)| format!("{name}={}", short(value.oid()));
    refs.iter().map(one).collect::<Vec<_>>().join(" ")
}

fn run(seed: u64) {
    let mut world = World::new(seed);
    let steps = 20 + world.random.below(60);
    let has_losses = world.random.one_in(4);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for _ in 0..steps {
            let at = world.random.below(world.hosts.len());
            match world.random.below(20) {
                0..=11 => world.edit(at),
                12..=18 => {
                    let luck = if world.random.one_in(2) {
                        Luck::Good
                    } else {
                        Luck::Bad
                    };
                    world.sync(at, luck);
                }
                _ if has_losses => world.lose_root(),
                _ => {}
            }
            world.check_no_loss();
        }
        world.settle();
    }));
    if let Err(cause) = result {
        println!("{}", world.trace.join("\n"));
        std::panic::resume_unwind(cause);
    }
}

#[test]
fn no_commit_is_lost_and_no_deliberate_change_undone() {
    for_seeds(1_500, run);
}

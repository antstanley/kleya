//! Three-way merge of Git refs.
//!
//! Which of two commits contains the other is not known here. A merge counts a missing answer as
//! "neither" and lists the question in [`RefMerge::open`]. The caller asks Git, adds the answers to
//! [`Ancestry`] and merges again. When it cannot ask, the refs count as diverged, which loses
//! nothing.
//!
//! The marks of `jj` in `refs/jj/keep/` are only added, like objects: `jj util gc` deletes those that
//! the operations on its host do not need, and those on another host may. One that was deleted here
//! stays so, but neither the store nor another host loses it. [`RefMerge::deleted_marks`] lists it,
//! because operations of `jj` that come later can need its commit here after all.

use super::{
    copy_suffix, fit,
    refs::{clashes, has_parent, BRANCHES, COPIES_OF_BRANCHES, COPIES_OF_OTHERS},
    since, Agreed, Bases, HeldRefs, Oid, RefClass, RefMap, RefName, RefValue, SharedBases, Since,
    SHOWN_REMOTE,
};
use crate::{
    limits::{REF_COMPONENT_BYTES_MAX, REF_NAME_BYTES_MAX},
    model::{Blake3Digest, IrohEndpointId},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

/// Whether `ancestor` is `descendant` or one of the commits that lead to it, as answered by
/// `git merge-base --is-ancestor <ancestor> <descendant>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AncestryQuestion {
    /// The commit that may be contained.
    pub ancestor: Oid,
    /// The commit that may contain it.
    pub descendant: Oid,
}

/// Answers of Git about commits. They never change, so they can be kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ancestry(BTreeMap<AncestryQuestion, bool>);

impl Ancestry {
    /// Add an answer. If Git fails, for example because an object is missing, the answer is
    /// `false`.
    pub fn insert(&mut self, question: AncestryQuestion, is_ancestor: bool) {
        self.0.insert(question, is_ancestor);
    }

    /// The answer to a question, if it is known.
    pub(super) fn get(&self, question: AncestryQuestion) -> Option<bool> {
        self.0.get(&question).copied()
    }
}

/// A commit of a diverged ref that this host has published under another name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Copy {
    name: RefName,
    oid: Oid,
}

/// What this host remembers about shared refs between two merges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefBases {
    values: Bases<RefName, RefValue>,
    /// For each diverged ref that still has its local value here, the copy of that value. The copy
    /// follows the ref, also when the user rewrites the commit.
    copies: BTreeMap<RefName, Copy>,
}

impl RefBases {
    /// Whether the store holds just `value` for `name`, as far as this host knows.
    #[must_use]
    pub fn holds(&self, name: &RefName, value: &RefValue) -> bool {
        self.values.holds(name, value)
    }

    /// The commits of the shared branches.
    #[must_use]
    pub fn branch_tips(&self) -> BTreeSet<Oid> {
        let known = self.values.known().iter();
        let branches = known.filter(|(name, _)| name.branch().is_some());
        branches.filter_map(|(_, value)| value.oid()).collect()
    }

    /// Whether this host and the store have agreed on any ref but `HEAD`, which every repository
    /// has.
    #[must_use]
    pub fn has_refs(&self) -> bool {
        self.values.names().any(|name| name.as_str() != "HEAD")
    }

    /// Note what the publication of `root_snapshot` with the result of `merge` is about to store.
    /// Save this before the write is sent.
    pub fn sending(&mut self, root_snapshot: Blake3Digest, merge: &RefMerge) {
        self.values.sending(root_snapshot, &merge.agreed);
        self.copies.clone_from(&merge.copies);
    }

    /// Note the result of `merge`. `published` says that its [`RefMerge::stored`] is in the store
    /// now; it is also true if there was nothing to publish.
    pub fn record(&mut self, merge: &RefMerge, published: bool) {
        self.values.record(&merge.agreed, published);
        if published {
            self.copies.clone_from(&merge.copies);
        }
    }

    /// Note that a [`RefChange`] was made. Save this together with the change.
    pub fn applied(&mut self, change: &RefChange) {
        self.values.applied(&change.name, change.to.as_ref());
        self.copies.remove(&change.name);
    }
}

impl SharedBases for RefBases {
    fn settle(&mut self, outcome: &dyn Fn(&Blake3Digest) -> Option<bool>) {
        self.values.settle(outcome);
    }
}

/// The three states of a merge, and what is known beside them.
#[derive(Debug, Clone, Copy)]
pub struct RefMergeInput<'a> {
    /// This host, whose short name ends the names of its copies.
    pub endpoint: &'a IrohEndpointId,
    /// Bases of the refs. Empty after [`super::SliceBases::repair`].
    pub bases: &'a RefBases,
    /// Refs of this host, as [`super::read_refs`] returns them.
    pub local: &'a RefMap,
    /// Refs in the store.
    pub stored: &'a RefMap,
    /// Refs to leave alone on both sides: [`super::RefFiles::skipped`] of both.
    pub skipped: &'a BTreeSet<RefName>,
    /// Branches that must not move here.
    pub held: &'a HeldRefs,
    /// What is known about commits.
    pub ancestry: &'a Ancestry,
}

/// One change to a local ref. Make it only while the ref has the value `from`, no worktree has
/// come to hold it and Git has no lock on it. Otherwise leave it for the next merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefChange {
    /// The ref.
    pub name: RefName,
    /// Its value when the merge was made.
    pub from: Option<RefValue>,
    /// The value that the store has for it.
    pub to: Option<RefValue>,
    /// The store has `to`, or the copy of `from`, only once the merge is published.
    pub after_publish: bool,
}

/// Result of [`merge_refs`] and [`merge_refs_of_limited_writer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefMerge {
    /// What the store should hold.
    pub stored: RefMap,
    /// What this host has to change, in order.
    pub changes: Vec<RefChange>,
    /// Stored branches that this host does not apply, by their names after
    /// `refs/remotes/space-shared/`. These are all the refs there: others are removed.
    pub shown: BTreeMap<RefName, Oid>,
    /// Refs that both sides have changed so that the stored value stands, with the name under
    /// which the local commit is kept. A deletion that lost against a move has none.
    pub diverged: BTreeMap<RefName, Option<RefName>>,
    /// Refs that keep their local value because they are held, or because a held one is in the way.
    pub withheld: BTreeSet<RefName>,
    /// Refs that a limited writer has changed and keeps. Those among them that are branches with
    /// a commit are its contribution.
    pub kept: BTreeSet<RefName>,
    /// Marks of `jj` that this host has deleted and the store still has.
    pub deleted_marks: BTreeMap<RefName, Oid>,
    /// Questions whose answers can change the result.
    pub open: BTreeSet<AncestryQuestion>,
    agreed: Agreed<RefName, RefValue>,
    copies: BTreeMap<RefName, Copy>,
    publishes: bool,
}

impl RefMerge {
    /// Whether [`RefMerge::stored`] differs from what the store holds.
    #[must_use]
    pub const fn publishes(&self) -> bool {
        self.publishes
    }
}

/// Merge the refs of a host whose grant is not limited to workspaces.
#[must_use]
pub fn merge_refs(input: &RefMergeInput<'_>) -> RefMerge {
    let mut pass = Pass::new(input);
    pass.unite();
    pass.keep_copies();
    pass.drop_contained_copies();
    pass.finish(&BTreeSet::new())
}

/// Merge the shared refs into those of a host that cannot publish them. The store stays as it is.
///
/// The host keeps its own value of a ref that it has changed until the shared ref moves to a commit
/// that contains it.
#[must_use]
pub fn merge_refs_of_limited_writer(input: &RefMergeInput<'_>) -> RefMerge {
    let mut pass = Pass::new(input);
    let kept = pass.own_values();
    let result = pass.finish(&kept);
    assert!(!result.publishes, "a limited writer moves no shared ref");
    result
}

/// How to settle a ref that both sides have changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Local,
    Stored,
    Diverged,
}

struct Pass<'a> {
    input: &'a RefMergeInput<'a>,
    /// The new content of the store.
    result: RefMap,
    /// Local commits that lose their name.
    displaced: Vec<(RefName, Oid)>,
    diverged: BTreeMap<RefName, Option<RefName>>,
    copies: BTreeMap<RefName, Copy>,
    open: RefCell<BTreeSet<AncestryQuestion>>,
}

impl<'a> Pass<'a> {
    fn new(input: &'a RefMergeInput<'a>) -> Self {
        let shared = |map: &RefMap| map.keys().all(|name| name.class() == RefClass::Shared);
        assert!(
            shared(input.local) && shared(input.stored),
            "read_refs leaves out the others"
        );
        Self {
            input,
            result: input.stored.clone(),
            displaced: Vec::new(),
            diverged: BTreeMap::new(),
            copies: BTreeMap::new(),
            open: RefCell::new(BTreeSet::new()),
        }
    }

    fn contains(&self, descendant: Oid, ancestor: Oid) -> bool {
        if descendant == ancestor {
            return true;
        }
        let question = AncestryQuestion {
            ancestor,
            descendant,
        };
        let known = self.input.ancestry.get(question);
        known.unwrap_or_else(|| {
            self.open.borrow_mut().insert(question);
            false
        })
    }

    /// Whether `name` is a mark of `jj` that this host has had like the store, and has deleted.
    fn is_mark_deleted_here(&self, name: &RefName) -> bool {
        let RefMergeInput {
            bases,
            local,
            stored,
            ..
        } = *self.input;
        let there = stored.get(name);
        name.is_mark_of_jj()
            && !local.contains_key(name)
            && there.is_some()
            && bases.values.get(name, there) == there
    }

    /// See [`RefMerge::deleted_marks`].
    fn deleted_marks(&self) -> BTreeMap<RefName, Oid> {
        let RefMergeInput {
            stored, skipped, ..
        } = *self.input;
        let marks = stored
            .iter()
            .filter(|(name, _)| self.is_mark_deleted_here(name) && !skipped.contains(*name));
        marks
            .filter_map(|(name, value)| Some((name.clone(), value.oid()?)))
            .collect()
    }

    /// Every ref with the side that changed it. A mark of `jj` that one side lacks is new on the
    /// other one.
    fn changed(&self) -> Vec<(&'a RefName, Since)> {
        let RefMergeInput {
            bases,
            local,
            stored,
            skipped,
            ..
        } = *self.input;
        let names: BTreeSet<&RefName> = local.keys().chain(stored.keys()).collect();
        let names = names.into_iter().filter(|name| !skipped.contains(*name));
        names
            .map(|name| {
                let there = stored.get(name);
                let is_whole = local.contains_key(name) && there.is_some();
                let base = if name.is_mark_of_jj() && !is_whole {
                    None
                } else {
                    bases.values.get(name, there)
                };
                (name, since(base, local.get(name), there))
            })
            .collect()
    }

    fn verdict(&self, name: &RefName) -> Verdict {
        let (local, stored) = (self.input.local.get(name), self.input.stored.get(name));
        let commits = (
            local.and_then(RefValue::oid),
            stored.and_then(RefValue::oid),
        );
        match commits {
            // Two tag objects for one commit contain each other. Neither replaces the other.
            (Some(here), Some(there))
                if name.branch().is_none()
                    && self.contains(here, there)
                    && self.contains(there, here) =>
            {
                Verdict::Diverged
            }
            (Some(here), Some(there)) if self.contains(here, there) => Verdict::Local,
            (Some(here), Some(there)) if self.contains(there, here) => Verdict::Stored,
            (Some(_), _) => Verdict::Diverged,
            // A deletion or a symbolic ref names no commit that could be lost.
            (None, _) => Verdict::Stored,
        }
    }

    /// Put into the result every local change that stands.
    fn unite(&mut self) {
        let mut local = Vec::new();
        for (name, side) in self.changed() {
            match side {
                Since::Same | Since::There => {}
                Since::Here => local.push(name),
                Since::Both => match self.verdict(name) {
                    Verdict::Local => local.push(name),
                    Verdict::Stored => self.note_lost_deletion(name),
                    Verdict::Diverged => self.displace(name),
                },
            }
        }
        // Deletions first: a branch `feat` may have become `feat/x`.
        let values = &self.input.local;
        for name in local.iter().filter(|name| !values.contains_key(**name)) {
            self.result.remove(*name);
        }
        for name in local {
            let Some(value) = values.get(name) else {
                continue;
            };
            if clashes(&self.result, name.as_str()) {
                self.displace(name);
            } else {
                self.result.insert(name.clone(), value.clone());
            }
        }
    }

    fn note_lost_deletion(&mut self, name: &RefName) {
        let is_deleted = !self.input.local.contains_key(name);
        if is_deleted && self.input.stored.contains_key(name) {
            self.diverged.insert(name.clone(), None);
        }
    }

    /// Let the stored value stand and keep the local commit for [`Pass::keep_copies`].
    fn displace(&mut self, name: &RefName) {
        // Remote-tracking refs are copies already; the next fetch sets them again.
        if name.as_str().starts_with("refs/remotes/") {
            return;
        }
        if let Some(oid) = self.input.local.get(name).and_then(RefValue::oid) {
            self.displaced.push((name.clone(), oid));
        }
    }

    fn keep_copies(&mut self) {
        for (name, oid) in std::mem::take(&mut self.displaced) {
            let copy = self.copy_name(&name, oid);
            let there = self.result.get(&copy).and_then(RefValue::oid);
            let follows = self.follows(&name, &copy, there);
            if follows || !there.is_some_and(|there| self.contains(there, oid)) {
                self.result.insert(copy.clone(), RefValue::Oid(oid));
            }
            self.copies.insert(
                name.clone(),
                Copy {
                    name: copy.clone(),
                    oid,
                },
            );
            self.diverged.insert(name, Some(copy));
        }
    }

    /// Whether `copy` holds what this host stored there for `name`, so that it can be replaced.
    fn follows(&self, name: &RefName, copy: &RefName, there: Option<Oid>) -> bool {
        let last = self.input.bases.copies.get(name);
        last.is_some_and(|last| last.name == *copy && Some(last.oid) == there)
    }

    /// A name for the copy of `oid` that hides no other commit.
    fn copy_name(&self, name: &RefName, oid: Oid) -> RefName {
        let short = self.input.endpoint.short_hex();
        let (dir, tail) = copy_place(name);
        let is_blocked = |tail: &str| {
            let path = format!("{dir}/{tail}");
            has_parent(&self.result, &path) || has_parent(self.input.local, &path)
        };
        let tail = if is_blocked(tail) {
            tail.replace('/', "-")
        } else {
            tail.to_owned()
        };
        // Each number is refused only because of a ref that exists, so one of them is free.
        let RefMergeInput {
            local,
            held,
            skipped,
            ..
        } = self.input;
        let last = self.result.len() + local.len() + held.0.len() + skipped.len() + 1;
        let mut names = (1..=last).map(|number| copy_ref(dir, &tail, &copy_suffix(&short, number)));
        let free = names.find(|copy| self.is_free(name, copy, oid));
        free.unwrap_or_else(|| copy_ref(dir, &tail, &copy_suffix(&short, last + 1)))
    }

    fn is_free(&self, name: &RefName, copy: &RefName, oid: Oid) -> bool {
        let (local, stored) = (self.input.local.get(copy), self.result.get(copy));
        let is_blocked = clashes(&self.result, copy.as_str())
            || clashes(self.input.local, copy.as_str())
            || self.input.held.0.contains(copy)
            || self.input.skipped.contains(copy);
        if is_blocked {
            return false;
        }
        let here = local.and_then(RefValue::oid);
        let Some(there) = stored else {
            return local.is_none() || here == Some(oid);
        };
        // A copy that this host has yet to update here is one that it could not update now.
        if local.is_some_and(|local| local != there && here != Some(oid)) {
            return false;
        }
        there.oid().is_some_and(|there| {
            let is_kept = self.contains(oid, there) || self.contains(there, oid);
            is_kept || self.follows(name, copy, Some(there))
        })
    }

    /// Remove this host's copies that the published ref contains by now.
    fn drop_contained_copies(&mut self) {
        let short = self.input.endpoint.short_hex();
        let in_use: BTreeSet<&RefName> = self.copies.values().map(|copy| &copy.name).collect();
        let mut contained = Vec::new();
        for (name, value) in &self.result {
            let Some(copied) = copied_refs(name, &short) else {
                continue;
            };
            let (local, stored) = (self.input.local.get(name), self.input.stored.get(name));
            let is_settled = local.is_none_or(|local| Some(local) == stored);
            let is_free = !in_use.contains(name) && !self.input.held.0.contains(name);
            let Some(oid) = value.oid().filter(|_| is_settled && is_free) else {
                continue;
            };
            let mut now = copied
                .iter()
                .filter_map(|name| self.result.get(name.as_str())?.oid());
            if now.any(|now| self.contains(now, oid)) {
                contained.push(name.clone());
            }
        }
        for name in contained {
            self.result.remove(&name);
        }
    }

    /// Refs whose own value a limited writer keeps.
    fn own_values(&mut self) -> BTreeSet<RefName> {
        let mut kept = BTreeSet::new();
        for (name, side) in self.changed() {
            let is_own = match side {
                Since::Same | Since::There => false,
                Since::Here => true,
                Since::Both => match self.verdict(name) {
                    Verdict::Local => true,
                    Verdict::Stored => {
                        self.note_lost_deletion(name);
                        false
                    }
                    Verdict::Diverged => !name.as_str().starts_with("refs/remotes/"),
                },
            };
            if is_own {
                kept.insert(name.clone());
            }
        }
        kept
    }

    fn finish(self, kept: &BTreeSet<RefName>) -> RefMerge {
        let RefMergeInput {
            bases,
            local,
            stored,
            skipped,
            held,
            ..
        } = *self.input;
        let names: BTreeSet<&RefName> = local.keys().chain(self.result.keys()).collect();
        let differ = names
            .into_iter()
            .filter(|name| local.get(*name) != self.result.get(*name) && !skipped.contains(*name));
        let differ: Vec<&RefName> = differ
            .filter(|name| !kept.contains(*name) && !self.is_mark_deleted_here(name))
            .collect();
        let mut withheld: BTreeSet<RefName> = BTreeSet::new();
        withheld.extend(
            differ
                .iter()
                .copied()
                .filter(|name| held.0.contains(*name))
                .cloned(),
        );
        // Refs that stay here. Git can hold no ref beside them that needs their name.
        let stays = |name: &&RefName| kept.contains(*name) || withheld.contains(*name);
        let mut staying: BTreeMap<RefName, Option<&RefValue>> = BTreeMap::new();
        staying.extend(
            local
                .keys()
                .filter(stays)
                .map(|name| (name.clone(), local.get(name))),
        );
        staying.extend(skipped.iter().map(|name| (name.clone(), local.get(name))));
        let in_the_way = differ
            .iter()
            .copied()
            .filter(|name| self.result.contains_key(*name) && clashes(&staying, name.as_str()));
        withheld.extend(in_the_way.cloned().collect::<Vec<_>>());

        let moving = differ.into_iter().filter(|name| !withheld.contains(*name));
        let changes = self.changes(moving);
        let result = RefMerge {
            changes,
            shown: self.shown(kept, &withheld),
            agreed: self.agreed(bases),
            deleted_marks: self.deleted_marks(),
            publishes: self.result != *stored,
            stored: self.result,
            diverged: self.diverged,
            withheld,
            kept: kept.clone(),
            open: self.open.into_inner(),
            copies: self.copies,
        };
        assert!(result
            .changes
            .iter()
            .all(|change| !held.0.contains(&change.name)));
        assert!(result.kept.is_disjoint(&result.withheld));
        result
    }

    /// Copies first, so that a commit has its new name before it loses the old one, then
    /// deletions, which make room for other names.
    fn changes<'n>(&self, moving: impl Iterator<Item = &'n RefName>) -> Vec<RefChange> {
        let is_stored = |name: &RefName| self.result.get(name) == self.input.stored.get(name);
        let is_copy = |name: &RefName| self.copies.values().any(|copy| copy.name == *name);
        let mut changes: Vec<RefChange> = moving
            .map(|name| {
                let copy = self.copies.get(name);
                let waits = copy.is_some_and(|copy| !is_stored(&copy.name));
                RefChange {
                    name: name.clone(),
                    from: self.input.local.get(name).cloned(),
                    to: self.result.get(name).cloned(),
                    after_publish: waits || !is_stored(name),
                }
            })
            .collect();
        changes.sort_by_key(|change| (!is_copy(&change.name), change.to.is_some()));
        assert!(changes.iter().all(|change| change.from != change.to));
        changes
    }

    fn shown(
        &self,
        kept: &BTreeSet<RefName>,
        withheld: &BTreeSet<RefName>,
    ) -> BTreeMap<RefName, Oid> {
        let mut shown = BTreeMap::new();
        for name in kept.union(withheld) {
            let oid = self.result.get(name).and_then(RefValue::oid);
            let there = name
                .branch()
                .and_then(|branch| RefName::new(format!("{SHOWN_REMOTE}/{branch}")).ok());
            if let (Some(oid), Some(there)) = (oid, there) {
                shown.insert(there, oid);
            }
        }
        assert!(shown.len() <= kept.len() + withheld.len());
        shown
    }

    /// Names with one value here and in the result whose base is another one. A mark of `jj` that
    /// only this host has left gets none, so that the host contributes it.
    fn agreed(&self, bases: &RefBases) -> Agreed<RefName, RefValue> {
        let RefMergeInput {
            local,
            stored,
            skipped,
            ..
        } = *self.input;
        let known = bases
            .values
            .names()
            .chain(local.keys())
            .chain(stored.keys());
        let names: BTreeSet<&RefName> = known.chain(self.result.keys()).collect();
        let mut agreed = Agreed::new();
        for name in names {
            let value = self.result.get(name);
            let is_news = !bases.values.is_settled(name, value);
            let is_left = name.is_mark_of_jj() && value.is_none() && local.contains_key(name);
            if is_news && is_left && !skipped.contains(name) {
                agreed.insert(name.clone(), (None, true));
            }
            if is_news && local.get(name) == value && !skipped.contains(name) {
                agreed.insert(name.clone(), (value.cloned(), value == stored.get(name)));
            }
        }
        agreed
    }
}

/// Directory for copies of `name`, and the part of the name that says what is copied.
pub(super) fn copy_place(name: &RefName) -> (&'static str, &str) {
    let text = name.as_str();
    for dir in [COPIES_OF_BRANCHES, COPIES_OF_OTHERS] {
        // A copy of a copy stays beside it.
        if let Some(tail) = text
            .strip_prefix(dir)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return (dir, tail);
        }
    }
    match name.branch() {
        Some(branch) => (COPIES_OF_BRANCHES, branch),
        None => (COPIES_OF_OTHERS, text.strip_prefix("refs/").unwrap_or(text)),
    }
}

/// The name of a copy. If Git could not keep it as a file, it is shortened, and if it is too long
/// as a whole, a digest stands for the name.
pub(super) fn copy_ref(dir: &str, tail: &str, suffix: &str) -> RefName {
    let (dirs, last) = tail
        .rsplit_once('/')
        .map_or(("", tail), |(dirs, last)| (dirs, last));
    let last = fit(last, suffix, REF_COMPONENT_BYTES_MAX);
    let dirs = if dirs.is_empty() {
        String::new()
    } else {
        format!("{dirs}/")
    };
    let long = RefName::new(format!("{dir}/{dirs}{last}"));
    long.unwrap_or_else(|_| {
        let digest = Blake3Digest::hash(tail.as_bytes()).to_string();
        let name = format!("{dir}/{digest}{suffix}");
        assert!(name.len() <= REF_NAME_BYTES_MAX);
        RefName::unchecked(name)
    })
}

/// If `name` is a copy made by the host `short`, the refs of which it may be one.
fn copied_refs(name: &RefName, short: &str) -> Option<[String; 2]> {
    let (dir, tail) = [COPIES_OF_BRANCHES, COPIES_OF_OTHERS]
        .into_iter()
        .find_map(|dir| {
            let tail = name.as_str().strip_prefix(dir)?.strip_prefix('/')?;
            Some((dir, tail))
        })?;
    let suffix = copy_suffix(short, 1);
    let copied = tail.strip_suffix(&suffix).or_else(|| {
        let (rest, number) = tail.rsplit_once('-')?;
        let number: usize = number.parse().ok()?;
        (number >= 2 && tail.ends_with(&copy_suffix(short, number))).then_some(())?;
        rest.strip_suffix(&suffix)
    })?;
    let source = if dir == COPIES_OF_BRANCHES {
        BRANCHES
    } else {
        "refs/"
    };
    let direct = if copied == "HEAD" {
        copied.to_owned()
    } else {
        format!("{source}{copied}")
    };
    Some([direct, format!("{dir}/{copied}")])
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINE: &str = "refs/heads/space-diverged";

    fn oid(number: u8) -> Oid {
        Oid::new(&format!("{number:040x}")).unwrap()
    }

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    fn refs(entries: &[(&str, u8)]) -> RefMap {
        entries
            .iter()
            .map(|(text, number)| (name(text), RefValue::Oid(oid(*number))))
            .collect()
    }

    /// Commits 1 to 9, of which each contains the ones before, and 11 to 19 and 21 to 29 likewise.
    fn ancestry() -> Ancestry {
        let mut ancestry = Ancestry::default();
        for (ancestor, descendant) in (1..30).flat_map(|a| (1..30).map(move |b| (a, b))) {
            let question = AncestryQuestion {
                ancestor: oid(ancestor),
                descendant: oid(descendant),
            };
            ancestry.insert(
                question,
                ancestor / 10 == descendant / 10 && ancestor <= descendant,
            );
        }
        ancestry
    }

    struct Case {
        base: RefMap,
        local: RefMap,
        stored: RefMap,
        held: HeldRefs,
        skipped: BTreeSet<RefName>,
    }

    impl Case {
        fn new(base: &[(&str, u8)], local: &[(&str, u8)], stored: &[(&str, u8)]) -> Self {
            let (base, local, stored) = (refs(base), refs(local), refs(stored));
            Self {
                base,
                local,
                stored,
                held: HeldRefs::default(),
                skipped: BTreeSet::new(),
            }
        }

        fn holding(mut self, text: &str) -> Self {
            self.held.0.insert(name(text));
            self
        }

        fn bases(&self) -> RefBases {
            let mut bases = RefBases::default();
            for (name, value) in &self.base {
                bases.values.applied(name, Some(value));
            }
            bases
        }

        fn with(&self, ancestry: &Ancestry, merge: fn(&RefMergeInput<'_>) -> RefMerge) -> RefMerge {
            self.with_bases(&self.bases(), ancestry, merge)
        }

        fn with_bases(
            &self,
            bases: &RefBases,
            ancestry: &Ancestry,
            merge: fn(&RefMergeInput<'_>) -> RefMerge,
        ) -> RefMerge {
            merge(&RefMergeInput {
                endpoint: &IrohEndpointId::from_bytes([0xa1; 32]),
                bases,
                local: &self.local,
                stored: &self.stored,
                skipped: &self.skipped,
                held: &self.held,
                ancestry,
            })
        }

        fn merged(&self) -> RefMerge {
            self.with(&ancestry(), merge_refs)
        }

        fn limited(&self) -> RefMerge {
            self.with(&ancestry(), merge_refs_of_limited_writer)
        }
    }

    fn copy(branch: &str) -> String {
        format!("{MINE}/{branch}-a1a1a1a1")
    }

    #[test]
    fn each_outcome_since_the_base() {
        let main = "refs/heads/main";
        // Base, local and stored commit, and the commit and copy that result. 0 is no ref.
        for (base, local, stored, result, kept) in [
            (1, 1, 1, 1, 0),
            (1, 3, 1, 3, 0),
            (3, 1, 3, 1, 0),
            (1, 11, 1, 11, 0),
            (1, 0, 1, 0, 0),
            (0, 1, 0, 1, 0),
            (1, 1, 11, 11, 0),
            (1, 1, 0, 0, 0),
            (0, 0, 1, 1, 0),
            // Both changed it and one commit contains the other.
            (1, 3, 2, 3, 0),
            (1, 2, 3, 3, 0),
            (0, 3, 2, 3, 0),
            (1, 2, 2, 2, 0),
            (1, 0, 0, 0, 0),
            // Both changed it and diverged.
            (1, 3, 11, 11, 3),
            (0, 3, 11, 11, 3),
            (1, 3, 0, 0, 3),
            (1, 0, 3, 3, 0),
        ] {
            let entries = |number: u8| {
                if number == 0 {
                    vec![]
                } else {
                    vec![(main, number)]
                }
            };
            let case = Case::new(&entries(base), &entries(local), &entries(stored));
            let merge = case.merged();
            let copy = copy("main");
            let mut expected = entries(result);
            if kept != 0 {
                expected.push((&copy, kept));
            }
            let label = format!("base {base}, local {local}, stored {stored}");
            assert_eq!(merge.stored, refs(&expected), "{label}");
            assert_eq!(merge.publishes(), merge.stored != case.stored, "{label}");
            let is_diverged = kept != 0 || (base, local, stored) == (1, 0, 3);
            assert_eq!(
                merge.diverged.contains_key(&name(main)),
                is_diverged,
                "{label}"
            );
            let mut local = case.local.clone();
            for change in &merge.changes {
                assert_eq!(local.get(&change.name), change.from.as_ref(), "{label}");
                match &change.to {
                    Some(to) => local.insert(change.name.clone(), to.clone()),
                    None => local.remove(&change.name),
                };
            }
            assert_eq!(local, merge.stored, "{label}");
        }
    }

    #[test]
    fn unanswered_questions_are_listed_and_count_as_diverged() {
        let main = "refs/heads/main";
        let case = Case::new(&[(main, 1)], &[(main, 3)], &[(main, 2)]);
        let mut known = Ancestry::default();
        let merge = case.with(&known, merge_refs);
        assert_eq!(merge.stored, refs(&[(main, 2), (&copy("main"), 3)]));
        let question = AncestryQuestion {
            ancestor: oid(2),
            descendant: oid(3),
        };
        assert!(merge.open.contains(&question));
        known.insert(question, true);
        let merge = case.with(&known, merge_refs);
        assert_eq!((merge.stored, merge.open.len()), (refs(&[(main, 3)]), 0));
    }

    #[test]
    fn names_that_git_cannot_hold_together_diverge() {
        let (feat, below) = ("refs/heads/feat", "refs/heads/feat/x");
        let merge = Case::new(&[], &[(below, 3)], &[(feat, 1)]).merged();
        assert_eq!(merge.stored, refs(&[(feat, 1), (&copy("feat/x"), 3)]));
        let order: Vec<&str> = merge
            .changes
            .iter()
            .map(|change| change.name.as_str())
            .collect();
        assert_eq!(
            order,
            [&copy("feat/x"), below, feat],
            "the copy first, then room for the other"
        );
        let merge = Case::new(&[], &[(feat, 3)], &[(below, 1)]).merged();
        assert_eq!(merge.stored, refs(&[(below, 1), (&copy("feat"), 3)]));
        // A rename from one to the other is no conflict.
        let merge = Case::new(&[(feat, 1)], &[(below, 1)], &[(feat, 1)]).merged();
        assert_eq!(
            (merge.stored, merge.diverged.len()),
            (refs(&[(below, 1)]), 0)
        );
    }

    #[test]
    fn other_refs_diverge_into_their_own_place_except_remote_ones() {
        let (tag, remote) = ("refs/tags/v1", "refs/remotes/origin/main");
        let merge = Case::new(&[], &[(tag, 1), (remote, 1)], &[(tag, 11), (remote, 11)]).merged();
        let kept = "refs/space-diverged/tags/v1-a1a1a1a1";
        assert_eq!(merge.stored, refs(&[(tag, 11), (remote, 11), (kept, 1)]));
    }

    #[test]
    fn a_branch_that_is_held_never_moves_and_its_stored_value_is_shown() {
        let main = "refs/heads/main";
        let case = Case::new(&[(main, 1)], &[(main, 1)], &[(main, 2)]).holding(main);
        let merge = case.merged();
        assert!(merge.changes.is_empty() && !merge.publishes());
        assert_eq!(merge.withheld, [name(main)].into());
        assert_eq!(
            merge.shown,
            [(name("refs/remotes/space-shared/main"), oid(2))].into()
        );
        assert!(
            merge.agreed.is_empty(),
            "a value that was only seen is no base"
        );
        // The next commit on the old value does not undo the stored one.
        let merge = Case::new(&[(main, 1)], &[(main, 11)], &[(main, 2)])
            .holding(main)
            .merged();
        assert_eq!(merge.stored, refs(&[(main, 2), (&copy("main"), 11)]));
        // A held branch keeps a clashing name away, too.
        let below = "refs/heads/main/x";
        let case = Case::new(&[(main, 1)], &[(main, 1)], &[(below, 3)]).holding(main);
        let merge = case.merged();
        assert_eq!(merge.changes, []);
        assert_eq!(merge.withheld, [name(main), name(below)].into());
    }

    #[test]
    fn a_copy_hides_nothing_follows_its_branch_and_goes_when_it_is_contained() {
        let main = "refs/heads/main";
        let taken = copy("main");
        let merge = Case::new(&[], &[(main, 3)], &[(main, 11), (&taken, 12)]).merged();
        let second = format!("{taken}-2");
        assert_eq!(
            merge.stored,
            refs(&[(main, 11), (&taken, 12), (&second, 3)])
        );

        let settled = [(main, 11), (taken.as_str(), 3)];
        let merge = Case::new(&settled, &[(main, 13), (&taken, 3)], &settled).merged();
        assert_eq!(
            merge.stored,
            refs(&[(main, 13), (&taken, 3)]),
            "it is still needed"
        );
        let settled = [(main, 1), (taken.as_str(), 3)];
        let merge = Case::new(&settled, &[(main, 4), (&taken, 3)], &settled).merged();
        assert_eq!(merge.stored, refs(&[(main, 4)]));
        let foreign = format!("{MINE}/main-b2b2b2b2");
        let settled = [(main, 1), (foreign.as_str(), 1)];
        assert!(!Case::new(&settled, &settled, &settled).merged().publishes());
    }

    #[test]
    fn a_copy_is_replaced_when_the_user_rewrites_its_commit() {
        let (main, copied) = ("refs/heads/main", copy("main"));
        let first = Case::new(&[(main, 1)], &[(main, 3)], &[(main, 11)]).holding(main);
        let (merge, mut bases) = (first.merged(), first.bases());
        assert_eq!(merge.stored, refs(&[(main, 11), (&copied, 3)]));
        bases.record(&merge, true);
        for local in [&[(main, 21)][..], &[(main, 21), (&copied, 3)]] {
            let next = Case::new(&[], local, &[(main, 11), (&copied, 3)]).holding(main);
            let next = next.with_bases(&bases, &ancestry(), merge_refs);
            assert_eq!(next.stored, refs(&[(main, 11), (&copied, 21)]));
        }
        // Somebody else has put another commit there.
        let next = Case::new(&[], &[(main, 21)], &[(main, 11), (&copied, 4)]).holding(main);
        let next = next.with_bases(&bases, &ancestry(), merge_refs);
        let second = format!("{copied}-2");
        let expected = refs(&[(main, 11), (&copied, 4), (&second, 21)]);
        assert_eq!(next.stored, expected);
    }

    #[test]
    fn a_copy_gets_the_first_number_that_is_free() {
        let main = "refs/heads/main";
        let numbered = |number: usize| match number {
            1 => copy("main"),
            _ => format!("{}-{number}", copy("main")),
        };
        let taken: Vec<String> = (1..=4).map(numbered).collect();
        let fifth = name(&numbered(5));
        let with = |number| {
            let copies = taken.iter().map(|copy| (copy.as_str(), 12));
            copies.chain([(main, number)]).collect::<Vec<_>>()
        };
        let in_both = Case::new(&[], &with(3), &with(11));
        let mut held = Case::new(&[], &[(main, 3)], &[(main, 11)]);
        let mut skipped = Case::new(&[], &[(main, 3)], &[(main, 11)]);
        held.held.0.extend(taken.iter().map(|copy| name(copy)));
        skipped.skipped.extend(taken.iter().map(|copy| name(copy)));
        for case in [in_both, held, skipped] {
            let merge = case.merged();
            assert_eq!(merge.diverged[&name(main)], Some(fifth.clone()));
            assert_eq!(merge.stored[&fifth], RefValue::Oid(oid(3)));
        }
    }

    #[test]
    fn a_branch_moves_only_when_its_commit_has_a_copy_in_the_store() {
        let (main, copied) = ("refs/heads/main", copy("main"));
        let first = Case::new(&[(main, 1)], &[(main, 3)], &[(main, 11)]);
        let next = Case::new(&[(main, 1)], &[(main, 3)], &[(main, 11), (&copied, 3)]);
        let mut bases = first.bases();
        bases.record(&first.merged(), true);
        let next = next.with_bases(&bases, &ancestry(), merge_refs);
        for (merge, is_published) in [(first.merged(), false), (next, true)] {
            assert_eq!(merge.publishes(), !is_published);
            let order = merge.changes.iter().map(|change| change.name.as_str());
            assert_eq!(order.collect::<Vec<_>>(), [copied.as_str(), main]);
            let mut waits = merge.changes.iter().map(|change| change.after_publish);
            assert!(waits.all(|waits| waits != is_published));
        }
    }

    #[test]
    fn only_an_unused_copy_of_this_host_goes_when_it_is_contained() {
        let main = "refs/heads/main";
        let merged = |copy: &str, local: u8, is_held: bool| {
            let settled = [(main, 4), (copy, 3)];
            let mut case = Case::new(&settled, &[(main, 4), (copy, local)], &settled);
            if is_held {
                case = case.holding(copy);
            }
            case.merged().stored.get(copy).cloned()
        };
        let copied = copy("main");
        assert_eq!(merged(&copied, 3, false), None);
        assert_eq!(merged(&format!("{copied}-2"), 3, false), None);
        let there = |number| Some(RefValue::Oid(oid(number)));
        assert_eq!(merged(&copied, 3, true), there(3), "a worktree has it");
        assert_eq!(merged(&copied, 2, false), there(2), "the user moved it");
        for end in ["b2b2b2b2", "a1a1a1a1-1", "a1a1a1a1-02", "a1a1a1a1-x"] {
            let other = format!("{MINE}/main-{end}");
            assert_eq!(merged(&other, 3, false), there(3), "{other}");
        }
    }

    #[test]
    fn a_copy_that_contains_the_commit_or_is_contained_is_used_again() {
        let (main, copied) = ("refs/heads/main", copy("main"));
        for (there, result) in [(2, 3), (3, 3), (4, 4)] {
            let stored = [(main, 11), (copied.as_str(), there)];
            let merge = Case::new(&[], &[(main, 3)], &stored).merged();
            assert_eq!(merge.stored, refs(&[(main, 11), (&copied, result)]));
        }
        // Git can keep no ref beside others that are below its name.
        let below = format!("{copied}/x");
        for (local, stored) in [
            (vec![(main, 3)], vec![(main, 11), (below.as_str(), 12)]),
            (vec![(main, 3), (below.as_str(), 12)], vec![(main, 11)]),
        ] {
            let merge = Case::new(&[], &local, &stored).merged();
            let second = format!("{copied}-2");
            let expected = [(main, 11), (below.as_str(), 12), (&second, 3)];
            assert_eq!(merge.stored, refs(&expected));
        }
    }

    #[test]
    fn a_copy_takes_no_name_that_has_another_commit_here() {
        let (main, copied) = ("refs/heads/main", copy("main"));
        let second = format!("{copied}-2");
        for (base, here, there, expected) in [
            (None, 12, None, &second),
            (None, 3, None, &copied),
            // Another host has removed the copy, and it is still here.
            (Some(12), 12, None, &second),
            (Some(3), 3, None, &copied),
            // The store has an ancestor there, which the copy could replace.
            (None, 12, Some(2), &second),
            (None, 3, Some(2), &copied),
        ] {
            let mut stored = vec![(main, 11)];
            stored.extend(there.map(|there| (copied.as_str(), there)));
            let local = [(main, 3), (copied.as_str(), here)];
            let base: Vec<_> = base
                .map(|base| (copied.as_str(), base))
                .into_iter()
                .collect();
            let merge = Case::new(&base, &local, &stored).merged();
            let taken = merge.diverged[&name(main)].as_ref().unwrap();
            assert_eq!(taken.as_str(), expected, "{base:?} {here} {there:?}");
            assert_eq!(merge.stored[taken], RefValue::Oid(oid(3)));
        }
    }

    #[test]
    fn a_copy_does_not_go_below_another_ref() {
        let (branch, other) = ("refs/heads/feat/x", format!("{MINE}/feat"));
        for (local, stored) in [
            (vec![(branch, 3)], vec![(branch, 11), (other.as_str(), 12)]),
            (vec![(branch, 3), (other.as_str(), 12)], vec![(branch, 11)]),
        ] {
            let merge = Case::new(&[], &local, &stored).merged();
            let expected = [(branch, 11), (other.as_str(), 12), (&copy("feat-x"), 3)];
            assert_eq!(merge.stored, refs(&expected));
        }
    }

    #[test]
    fn long_names_get_copies_that_git_can_keep() {
        for len in [REF_COMPONENT_BYTES_MAX - 1, REF_COMPONENT_BYTES_MAX] {
            let long = format!("refs/heads/{}", "x".repeat(len));
            let merge = Case::new(&[], &[(&long, 3)], &[(&long, 11)]).merged();
            let copy = merge.diverged[&name(&long)].clone().unwrap();
            assert!(copy.as_str().ends_with("x-a1a1a1a1"), "{copy}");
        }
        let deep = format!("refs/heads{}", "/y".repeat((REF_NAME_BYTES_MAX - 10) / 2));
        let merge = Case::new(&[], &[(&deep, 3)], &[(&deep, 11)]).merged();
        let copy = merge.diverged[&name(&deep)].clone().unwrap();
        assert!(
            copy.as_str().len() < 150 && merge.stored.contains_key(&copy),
            "{copy}"
        );
    }

    #[test]
    fn a_limited_writer_keeps_its_branches_until_the_shared_ones_contain_them() {
        let main = "refs/heads/main";
        for (base, local, stored, kept) in [
            (1, 3, 1, true),
            (1, 3, 2, true),
            (1, 3, 11, true),
            (1, 3, 4, false),
            (1, 1, 2, false),
            (3, 2, 3, true),
        ] {
            let case = Case::new(&[(main, base)], &[(main, local)], &[(main, stored)]);
            let merge = case.limited();
            let label = format!("base {base}, local {local}, stored {stored}");
            assert_eq!(merge.stored, case.stored, "{label}");
            assert_eq!(merge.kept.contains(&name(main)), kept, "{label}");
            assert_eq!(merge.changes.is_empty(), kept, "{label}");
            assert_eq!(merge.shown.is_empty(), !kept, "{label}");
        }
        let merge = Case::new(&[], &[(main, 3), ("refs/tags/v1", 1)], &[]).limited();
        assert_eq!(merge.kept, [name(main), name("refs/tags/v1")].into());
        assert!(!merge.publishes() && merge.changes.is_empty());
    }

    #[test]
    fn two_tags_of_one_commit_are_both_kept() {
        let mut ancestry = ancestry();
        for (ancestor, descendant) in [(oid(1), oid(2)), (oid(2), oid(1))] {
            let question = AncestryQuestion {
                ancestor,
                descendant,
            };
            ancestry.insert(question, true);
        }
        let tag = "refs/tags/v1";
        let merge = Case::new(&[], &[(tag, 1)], &[(tag, 2)]).with(&ancestry, merge_refs);
        let kept = "refs/space-diverged/tags/v1-a1a1a1a1";
        assert_eq!(merge.stored, refs(&[(tag, 2), (kept, 1)]));
    }

    #[test]
    fn bases_tell_what_the_store_holds() {
        let mut bases = RefBases::default();
        assert!(!bases.has_refs() && bases.branch_tips().is_empty());
        let head = RefValue::Symbolic(name("refs/heads/main"));
        bases.values.applied(&name("HEAD"), Some(&head));
        assert!(!bases.has_refs(), "every repository has a HEAD");

        let shared = refs(&[("refs/heads/main", 1), ("refs/tags/v1", 2)]);
        for (name, value) in &shared {
            bases.values.applied(name, Some(value));
        }
        assert!(bases.has_refs());
        assert_eq!(bases.branch_tips(), [oid(1)].into());
        let main = name("refs/heads/main");
        assert!(bases.holds(&main, &RefValue::Oid(oid(1))));
        assert!(!bases.holds(&main, &RefValue::Oid(oid(2))));
    }

    #[test]
    fn a_publication_that_took_effect_counts_once_that_is_known() {
        let topic = "refs/heads/topic";
        let first = Case::new(&[], &[(topic, 1)], &[]);
        let (root, mut bases) = (Blake3Digest::hash(b"root"), first.bases());
        bases.sending(root, &first.merged());
        // Another host has deleted the branch since, so that nothing is in the store.
        let of = |bases: &RefBases| first.with_bases(bases, &ancestry(), merge_refs);
        assert!(of(&bases).publishes(), "it may never have been stored");
        bases.settle(&|snapshot| Some(*snapshot == root));
        let merge = of(&bases);
        assert!(!merge.publishes(), "the deletion stands");
        assert_eq!(merge.changes.len(), 1);
        assert_eq!(merge.changes[0].to, None);
    }

    #[test]
    fn a_mark_of_jj_that_one_side_has_deleted_stays_on_the_other() {
        let mark = "refs/jj/keep/0123";
        for access in ["full", "limited"] {
            let merge = |case: &Case| match access {
                "full" => case.merged(),
                _ => case.limited(),
            };
            // Deleted here: the store keeps it, and it does not come back.
            let here = Case::new(&[(mark, 1)], &[], &[(mark, 1)]);
            let merged = merge(&here);
            assert_eq!(merged.stored, here.stored, "{access}");
            assert!(!merged.publishes() && merged.changes.is_empty(), "{access}");
            assert!(merged.diverged.is_empty() && merged.withheld.is_empty());
            assert!(merged.agreed.is_empty(), "the next merge finds the same");
            assert_eq!(merged.deleted_marks, [(name(mark), oid(1))].into());

            // A mark that this host has never had is new to it.
            let new = merge(&Case::new(&[], &[], &[(mark, 1)]));
            let to: Vec<_> = new.changes.iter().map(|change| &change.to).collect();
            assert_eq!(to, [&Some(RefValue::Oid(oid(1)))], "{access}");
            assert!(!new.publishes());
            assert!(new.agreed.is_empty(), "it is not here before it is applied");
            assert!(new.deleted_marks.is_empty(), "{access}");

            // Deleted in the store, as a host of an earlier version does.
            let there = Case::new(&[(mark, 1)], &[(mark, 1)], &[]);
            let merged = merge(&there);
            assert!(merged.changes.is_empty(), "{access}: {:?}", merged.changes);
            assert!(merged.deleted_marks.is_empty(), "{access}");
            assert_eq!(merged.publishes(), access == "full");
            // Whoever cannot publish it contributes it, because the store is known to lack it.
            let mut bases = there.bases();
            bases.record(&merged, merged.publishes());
            let is_stored = bases.holds(&name(mark), &RefValue::Oid(oid(1)));
            assert_eq!(is_stored, access == "full");
        }
        // Only marks are like that, also beside other refs of `jj`.
        for other in ["refs/tags/v1", "refs/jj/other/0123", "refs/jj/keeper"] {
            let deleted = Case::new(&[(other, 1)], &[], &[(other, 1)]).merged();
            assert!(deleted.stored.is_empty(), "{other}");
            assert!(deleted.deleted_marks.is_empty(), "{other}");
            let deleted = Case::new(&[(other, 1)], &[(other, 1)], &[]).merged();
            assert_eq!(deleted.changes.len(), 1, "{other}");
            // Without its base it would look like a new one until the deletion is applied.
            assert!(deleted.agreed.is_empty(), "{other}");
        }
    }

    #[test]
    fn a_skipped_mark_of_jj_is_left_alone() {
        let mark = "refs/jj/keep/0123";
        let mut case = Case::new(&[(mark, 1)], &[(mark, 1)], &[]);
        case.skipped.insert(name(mark));
        let merge = case.limited();
        assert!(merge.changes.is_empty() && merge.agreed.is_empty());
        let mut case = Case::new(&[(mark, 1)], &[], &[(mark, 1)]);
        assert_eq!(case.limited().deleted_marks.len(), 1);
        case.skipped.insert(name(mark));
        assert!(case.limited().deleted_marks.is_empty());
    }

    #[test]
    fn skipped_refs_stay_as_they_are_on_both_sides() {
        let main = "refs/heads/main";
        let mut case = Case::new(&[(main, 1)], &[], &[(main, 1)]);
        case.skipped.insert(name(main));
        let merge = case.merged();
        assert!(!merge.publishes() && merge.changes.is_empty() && merge.agreed.is_empty());
    }
}

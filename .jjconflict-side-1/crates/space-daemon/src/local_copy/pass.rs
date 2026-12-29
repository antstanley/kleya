//! Passes: what programs have changed on the disk goes into the store.
//!
//! [`PassOrder`] says which step comes next, and every step is done for all trees before the next
//! one, because files move between them. What may be stored and removed is decided by
//! [`space_core::local_copy`]. Here the files are read, and each decision becomes a transaction.

mod git;
mod removal;
mod settling;

pub use settling::settle;

use super::{
    disk::Disk,
    listing::{other_worktree, shown, Walk, Whole},
    reading::{Paces, Reader, Reading},
};
use git::GitReading;
use space_core::{
    local_copy::{
        check_tree, compare, Change, Comparison, CopyProblem, CopyProblemReason, CopyProblems,
        Found, Noted, NotedFiles, PassOrder, PassPurpose, PassStep, Proof, StepEnd, TreeRules,
    },
    model::WorkspaceName,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{crash_point, DiskFile, DiskTree, SpaceVfs, TakeOver};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// When a pass, or the writing of a tree, has to end before it is done.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    /// Set by whoever does not want it any more.
    pub is_wanted: Arc<AtomicBool>,
    /// Time of the [clock](super::reading::Clock) at which it ends.
    pub deadline: Option<Duration>,
}

impl Stop {
    /// Fail with `Io` if it is time to end.
    pub fn check(&self, now: Duration) -> Result<()> {
        if self.is_wanted.load(Ordering::SeqCst) {
            let text = "the local copy was told to stop";
            return Err(io::Error::new(io::ErrorKind::Interrupted, text).into());
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            let text = "the files of the local copy were not all read in time";
            return Err(io::Error::new(io::ErrorKind::TimedOut, text).into());
        }
        Ok(())
    }
}

/// What a pass has found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Files that are not in the store as they are on the disk.
    pub problems: CopyProblems,
    /// Names that have changed in the store.
    pub edits: u64,
    /// The first edit of each tree that has any, relative to the Space.
    pub edited: BTreeMap<DiskTree, String>,
    /// The trees that it has read.
    pub trees: BTreeSet<DiskTree>,
    /// The problems of each tree that has any.
    pub problems_of: BTreeMap<DiskTree, CopyProblems>,
    /// Whether the store has the state of Git that this pass has seen. If not, it did not keep
    /// still, or an object is missing, and the store has that of an earlier pass.
    pub has_git_state: bool,
}

/// What a pass works with.
pub struct PassContext<'c> {
    /// The store.
    pub vfs: &'c SpaceVfs,
    /// Root of the copy.
    pub root: &'c Path,
    /// What its `copy-id` has to be.
    pub copy_id: &'c str,
    /// Where each tree is, relative to the root.
    pub trees: &'c BTreeMap<DiskTree, String>,
    /// Who waits.
    pub purpose: PassPurpose,
    /// When to end.
    pub stop: &'c Stop,
}

/// One tree in a pass.
struct TreePass {
    tree: DiskTree,
    place: String,
    /// What the store has noted now.
    noted: NotedFiles,
    first: Comparison,
    /// Files of the first listing that could not be stored.
    left: Vec<Change>,
    /// Those that could not even be read, and why.
    unread: Vec<(Change, CopyProblemReason)>,
    second: Comparison,
    /// Files that the store lacks after the second listing.
    unstored: Vec<Change>,
}

/// What became of files that were to be stored.
#[derive(Default)]
struct Stored {
    /// They wait for the next listing or the next pass.
    unstored: Vec<Change>,
    /// They can never be stored.
    unstorable: Vec<(Change, CopyProblemReason)>,
    /// Whether one was gone or replaced when it was to be read.
    lists_again: bool,
}

/// A transaction that is being filled.
struct Batch<'c> {
    change: TakeOver<'c>,
    removed: Vec<String>,
    noted: Vec<(String, Noted)>,
}

impl<'c> Batch<'c> {
    const fn new(tree: DiskTree) -> Self {
        Self {
            change: TakeOver::new(tree),
            removed: Vec::new(),
            noted: Vec::new(),
        }
    }

    fn remove(&mut self, path: String) {
        self.change.remove(path.clone());
        self.removed.push(path);
    }

    fn store(&mut self, file: DiskFile<'c>) {
        self.noted.push((file.path.clone(), file.noted));
        self.change.store(file);
    }
}

struct Pass<'c> {
    vfs: &'c SpaceVfs,
    disk: Disk,
    ignore: SpaceIgnore,
    held: BTreeSet<WorkspaceName>,
    trees: Vec<TreePass>,
    order: PassOrder,
    purpose: PassPurpose,
    paces: &'c mut Paces,
    stop: &'c Stop,
    git: Option<GitReading<'c>>,
    /// Objects of Git that were read in this pass.
    read_objects: BTreeSet<String>,
    /// Whether the trees were listed twice.
    has_second: bool,
    /// Problems of files in the last listing that no [`Comparison`] knows, by path in the Space.
    problems: BTreeMap<String, CopyProblemReason>,
    report: Report,
}

pub(super) const fn rules<'a>(tree: &DiskTree, ignore: &'a SpaceIgnore) -> TreeRules<'a> {
    match tree {
        DiskTree::Repository => TreeRules::Repository,
        DiskTree::Workspace(_) => TreeRules::Workspace(ignore),
    }
}

/// The workspaces among the trees of a copy.
#[must_use]
pub fn held(trees: &BTreeMap<DiskTree, String>) -> BTreeSet<WorkspaceName> {
    let workspaces = trees.keys().filter_map(|tree| match tree {
        DiskTree::Workspace(workspace) => Some(workspace.clone()),
        DiskTree::Repository => None,
    });
    workspaces.collect()
}

/// Run a pass over all trees.
///
/// If this fails, what it has stored until then stays, and is a safe state: names go last, and the
/// state of Git after the objects it needs. But it can be half of what a program has done, so no
/// flush may read it. See [`space_core::local_copy::FlushGate`].
pub fn run(context: &PassContext<'_>, paces: &mut Paces) -> Result<(Report, PassOrder)> {
    let mut pass = Pass::begin(context, paces)?;
    while let Some(step) = pass.order.step() {
        crash_point();
        pass.check_stop()?;
        let end = match step {
            PassStep::ReadGitState => pass.read_git_state()?,
            PassStep::StoreObjects => pass.store_objects()?,
            PassStep::ReadGitStateAgain | PassStep::CheckGitState => pass.check_git_state()?,
            PassStep::StoreFiles => pass.store_files()?,
            PassStep::StoreGitState => pass.store_git_state()?,
            PassStep::ListAgain => pass.list_again()?,
            PassStep::Remove => pass.remove()?,
        };
        pass.order.advance(end);
    }
    Ok(pass.end())
}

/// Open the copy, and fail unless every tree is one that a pass may read.
fn open(context: &PassContext<'_>) -> Result<Disk> {
    let disk = Disk::open(context.root, context.copy_id)?;
    let states = context.vfs.disk_trees()?;
    for (tree, place) in context.trees {
        let is_there = disk.dir(place).is_ok();
        let state = states.get(tree).ok_or_else(|| SpaceError::Validation {
            reason: format!("'{}' is not part of the local copy", tree.path()),
        })?;
        check_tree(*state, true, is_there)?;
    }
    Ok(disk)
}

impl<'c> Pass<'c> {
    fn begin(context: &PassContext<'c>, paces: &'c mut Paces) -> Result<Self> {
        let disk = open(context)?;
        let mut trees = Vec::new();
        let held: BTreeSet<WorkspaceName> = held(context.trees);
        for (tree, place) in context.trees {
            let mut noted = context.vfs.noted_files(tree)?;
            if *tree == DiskTree::Repository {
                // From a workspace that this copy had, and that the store keeps as it was.
                noted.retain(|path, _| other_worktree(&held, path).is_none());
            }
            trees.push(TreePass {
                tree: tree.clone(),
                place: place.clone(),
                noted,
                first: Comparison::default(),
                left: Vec::new(),
                unread: Vec::new(),
                second: Comparison::default(),
                unstored: Vec::new(),
            });
        }
        Ok(Self {
            vfs: context.vfs,
            disk,
            ignore: context.vfs.ignore(),
            held,
            trees,
            order: PassOrder::new(context.purpose),
            purpose: context.purpose,
            paces,
            stop: context.stop,
            git: None,
            read_objects: BTreeSet::new(),
            has_second: false,
            problems: BTreeMap::new(),
            report: Report::default(),
        })
    }

    fn check_stop(&self) -> Result<()> {
        self.stop.check(self.paces.now())
    }

    fn repository(&self) -> Option<usize> {
        let mut trees = self.trees.iter();
        trees.position(|tree| tree.tree == DiskTree::Repository)
    }

    fn walk(&self, tree: usize) -> Walk<'_> {
        let tree = &self.trees[tree];
        Walk {
            disk: &self.disk,
            tree: &tree.tree,
            place: &tree.place,
            rules: rules(&tree.tree, &self.ignore),
        }
    }

    /// Notes that a listing may rely on. A pass that somebody waits for looks at every file.
    fn trusted(&self, tree: usize) -> Option<&NotedFiles> {
        let is_awaited = self.purpose == PassPurpose::Awaited;
        (!is_awaited).then_some(&self.trees[tree].noted)
    }

    fn read(&mut self, tree: usize, change: &Change) -> Result<Reading<'c>> {
        let tree = &self.trees[tree];
        let walk = Walk {
            disk: &self.disk,
            tree: &tree.tree,
            place: &tree.place,
            rules: rules(&tree.tree, &self.ignore),
        };
        let (vfs, purpose, stop) = (self.vfs, self.purpose, self.stop);
        let paces = &mut *self.paces;
        let mut reader = Reader {
            vfs,
            walk,
            purpose,
            stop,
            paces,
        };
        reader.read(change)
    }

    fn add_problem(&mut self, tree: usize, path: &str, reason: CopyProblemReason) {
        let path = format!("{}/{}", self.trees[tree].tree.path(), shown(path));
        self.problems.insert(path, reason);
    }

    /// Read `changes` and store them, in several transactions. Parents come first in it.
    fn store(&mut self, tree: usize, changes: &[Change]) -> Result<Stored> {
        let mut stored = Stored::default();
        let mut missing: BTreeSet<&str> = BTreeSet::new();
        let mut batch = Batch::new(self.trees[tree].tree.clone());
        for change in changes {
            self.check_stop()?;
            let mut dirs = change
                .path
                .match_indices('/')
                .map(|(at, _)| &change.path[..at]);
            // The store would refuse a file without its directory, and all that go with it. A
            // directory that has replaced a file may be something else again, and not stored.
            let noted = &self.trees[tree].noted;
            let is_no_dir = |dir: &str| noted.get(dir).is_some_and(|it| !it.state.kind.is_dir());
            if dirs.any(|dir| missing.contains(dir) || is_no_dir(dir)) {
                stored.unstored.push(change.clone());
                continue;
            }
            if let Some(file) = self.read_one(tree, change, &mut stored)? {
                batch.store(file);
            } else if change.state.kind.is_dir() {
                missing.insert(&change.path);
            }
            if batch.change.is_full() {
                let next = Batch::new(self.trees[tree].tree.clone());
                self.take_over(tree, std::mem::replace(&mut batch, next))?;
            }
        }
        self.take_over(tree, batch)?;
        Ok(stored)
    }

    /// Read a file, and say in `stored` what else has become of it.
    fn read_one(
        &mut self,
        tree: usize,
        change: &Change,
        stored: &mut Stored,
    ) -> Result<Option<DiskFile<'c>>> {
        let reading = self.read(tree, change)?;
        if !matches!(
            reading,
            Reading::Whole {
                is_mixed: false,
                ..
            } | Reading::Unstorable(_)
        ) {
            self.add_problem(tree, &change.path, CopyProblemReason::Changing);
        }
        match reading {
            Reading::Whole { file, .. } => {
                if change.was_replaced(&file.noted.state) {
                    stored.unstored.push(change.clone());
                    stored.lists_again = true;
                }
                return Ok(Some(file));
            }
            Reading::Unstorable(reason) => stored.unstorable.push((change.clone(), reason)),
            Reading::Changing => stored.unstored.push(change.clone()),
            Reading::Gone => {
                stored.unstored.push(change.clone());
                stored.lists_again = true;
            }
        }
        Ok(None)
    }

    /// Commit a batch, and note it as the store does.
    fn take_over(&mut self, tree: usize, batch: Batch<'c>) -> Result<()> {
        if batch.change.is_empty() {
            return Ok(());
        }
        let done = self.vfs.take_over(batch.change)?;
        crash_point();
        let count = self.trees[tree].noted.len() + batch.noted.len();
        let mut left_out = Vec::new();
        let noted = &mut self.trees[tree].noted;
        for path in batch.removed {
            noted.remove(&path);
        }
        for (path, note) in batch.noted {
            if done.left_out.contains(&path) {
                left_out.push((path, note.state.ino));
            } else {
                noted.insert(path, note);
            }
        }
        assert!(noted.len() <= count);
        for (path, ino) in left_out {
            // The store takes nothing there, so a file that was moved there keeps its old name.
            self.add_problem(tree, &path, CopyProblemReason::NotStoredHere);
            let tree = &mut self.trees[tree];
            let there = Found::Hidden {
                ino: Some(ino),
                reason: CopyProblemReason::NotStoredHere,
            };
            tree.first.keep_elsewhere([there]);
            tree.second.keep_elsewhere([there]);
        }
        self.report.edits += done.edited.len() as u64;
        if let Some(path) = done.edited.first() {
            let tree = &self.trees[tree].tree;
            let path = || format!("{}/{path}", tree.path());
            let edited = &mut self.report.edited;
            edited.entry(tree.clone()).or_insert_with(path);
        }
        Ok(())
    }

    /// List every tree, and compare each with what is noted.
    fn list(&mut self, purpose: PassPurpose) -> Result<Vec<(Comparison, Whole)>> {
        self.problems.clear();
        let mut listed = Vec::new();
        for tree in 0..self.trees.len() {
            self.check_stop()?;
            listed.push(self.walk(tree).whole(&self.held, self.trusted(tree))?);
        }
        let mut compared = Vec::new();
        for (tree, whole) in listed.into_iter().enumerate() {
            let of = &self.trees[tree];
            let rules = rules(&of.tree, &self.ignore);
            let mut comparison = compare(rules, &of.noted, &whole.found, purpose)?;
            comparison.keep_elsewhere(whole.elsewhere.values().flatten().copied());
            for worktree in whole.elsewhere.keys() {
                let path = format!(".git/worktrees/{worktree}");
                self.add_problem(tree, &path, CopyProblemReason::NotStoredHere);
            }
            compared.push((comparison, whole));
        }
        assert_eq!(compared.len(), self.trees.len());
        Ok(compared)
    }

    /// Store what the first listing has, apart from the state of Git.
    fn store_files(&mut self) -> Result<StepEnd> {
        let mut lists_again = false;
        for (tree, (first, _)) in self.list(self.purpose)?.into_iter().enumerate() {
            lists_again |= first.needs_second_listing();
            self.trees[tree].first = first;
        }
        for tree in 0..self.trees.len() {
            let first = &self.trees[tree].first;
            // One that was read since the pass began need not be read again.
            let unsettled = first.unsettled.iter();
            let unsettled = unsettled.filter(|it| !self.read_objects.contains(&it.path));
            let changes: Vec<Change> = first.changed.iter().chain(unsettled).cloned().collect();
            let stored = self.store(tree, &changes)?;
            lists_again |= stored.lists_again;
            let of = &mut self.trees[tree];
            for (change, reason) in &stored.unstorable {
                of.first
                    .keep(rules(&of.tree, &self.ignore), change, *reason);
            }
            of.unread = stored.unstorable;
            of.left = stored.unstored;
        }
        Ok(if lists_again {
            StepEnd::ListAgain
        } else {
            StepEnd::Done
        })
    }

    /// Ask what both listings prove about one tree beside the others.
    fn prove<T>(&self, tree: usize, ask: impl FnOnce(&Proof<'_>) -> T) -> T {
        let proofs = self.trees.iter().map(|of| Proof {
            rules: rules(&of.tree, &self.ignore),
            noted: &of.noted,
            first: &of.first,
            second: &of.second,
            unstored: &of.unstored,
            others: &[],
        });
        let mut others: Vec<Proof<'_>> = proofs.collect();
        let of = others.remove(tree);
        let others = others.as_slice();
        ask(&Proof { others, ..of })
    }

    fn end(self) -> (Report, PassOrder) {
        let mut report = self.report;
        report.trees = self.trees.iter().map(|of| of.tree.clone()).collect();
        let mut problems = self.problems;
        for of in &self.trees {
            // The first listing says nothing any more once there was a second.
            let last = if self.has_second {
                &of.second
            } else {
                &of.first
            };
            for problem in &last.problems {
                let path = format!("{}/{}", of.tree.path(), shown(&problem.path));
                problems.insert(path, problem.reason);
            }
        }
        report.has_git_state = self.order.git_is_stored();
        if let Some(git) = self.git {
            problems.extend(git.problems);
        }
        for (path, reason) in problems {
            let problem = CopyProblem { path, reason };
            let tree = self.trees.iter().map(|of| &of.tree).find(|tree| {
                let rest = problem.path.strip_prefix(&tree.path());
                rest.is_some_and(|rest| rest.starts_with('/'))
            });
            if let Some(tree) = tree {
                let of = report.problems_of.entry(tree.clone()).or_default();
                of.add(problem.clone());
            }
            report.problems.add(problem);
        }
        self.paces.prune();
        (report, self.order)
    }
}

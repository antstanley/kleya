//! A daemon that takes changes from a [`Disk`] over as the decisions of `space-core` say, and that
//! can be killed between any two steps.

pub mod disk;

pub use super::shared_support::{for_seeds, Random};
use disk::{relative, Content, Disk, OTHER_WS, REPO, WS};
use space_core::{
    local_copy::{
        after_reading, compare, git_state_change, AfterReading, Change, Comparison, DiskKind,
        FlushGate, Found, Listing, Noted, NotedFiles, Part, PassOrder, PassPurpose, PassStep,
        Proof, StepEnd, TreeRules,
    },
    slices::SpaceIgnore,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// The daemon was killed. What it had in memory is gone.
#[derive(Debug)]
pub struct Killed;

type Step<T> = Result<T, Killed>;

/// How much programs do while a pass goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Rest,
    /// Far less than the daemon.
    Calm,
    /// As much as the daemon.
    Busy,
}

/// What survives a crash.
#[derive(Default, Clone)]
pub struct Store {
    /// Files by their path from the root of the copy.
    pub files: BTreeMap<String, (DiskKind, Content)>,
    pub noted: BTreeMap<&'static str, NotedFiles>,
}

impl Store {
    pub fn has(&self, content: u64) -> bool {
        let mut files = self.files.values();
        files.any(|(_, stored)| *stored == Content::Data(content))
    }

    fn noted(&self, tree: &str) -> NotedFiles {
        self.noted.get(tree).cloned().unwrap_or_default()
    }

    /// One transaction for one file.
    fn put(&mut self, tree: &'static str, change: &Change, content: Content) {
        let path = format!("{tree}{}", change.path);
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let has_dir =
            format!("{dir}/") == tree || matches!(self.files.get(dir), Some((DiskKind::Dir, _)));
        assert!(has_dir, "'{path}' has no directory");
        let kind = change.state.kind;
        if let Some((old, _)) = self.files.get(&path) {
            assert_eq!(old.is_dir(), kind.is_dir(), "'{path}' was not exchanged");
        }
        self.files.insert(path, (kind, content));
        let (state, is_settled) = (change.state, true);
        let noted = Noted { state, is_settled };
        let tree = self.noted.entry(tree).or_default();
        tree.insert(change.path.clone(), noted);
    }

    fn remove(&mut self, tree: &'static str, name: &str) {
        let path = format!("{tree}{name}");
        let below = format!("{path}/");
        let mut later = self.files.range(below.clone()..);
        let is_used = later
            .next()
            .is_some_and(|(name, _)| name.starts_with(&below));
        assert!(!is_used, "'{path}' is not empty");
        assert!(self.files.remove(&path).is_some());
        assert!(self.noted.entry(tree).or_default().remove(name).is_some());
    }
}

/// One pass and what it keeps in memory.
pub struct Pass<'a> {
    pub disk: &'a mut Disk,
    pub store: &'a mut Store,
    pub random: &'a mut Random,
    pub purpose: PassPurpose,
    /// What programs do meanwhile.
    pub pace: Pace,
    /// Steps until the daemon is killed.
    pub steps_left: usize,
    ignore: SpaceIgnore,
    git: (Listing, BTreeMap<String, Content>),
    first: BTreeMap<&'static str, Comparison>,
    second: BTreeMap<&'static str, Comparison>,
    /// Files of the last listing that were not stored. The status would name them.
    unstored: BTreeMap<&'static str, Vec<Change>>,
    /// Those that changed on every reading.
    unsteady: BTreeMap<&'static str, Vec<Change>>,
}

const TREES: [&str; 3] = [WS, OTHER_WS, REPO];

impl<'a> Pass<'a> {
    pub fn new(
        (disk, store, random): (&'a mut Disk, &'a mut Store, &'a mut Random),
        purpose: PassPurpose,
        pace: Pace,
        steps_left: usize,
    ) -> Self {
        disk.watch();
        Self {
            disk,
            store,
            random,
            purpose,
            pace,
            steps_left,
            ignore: SpaceIgnore::with_defaults(),
            git: Default::default(),
            first: BTreeMap::new(),
            second: BTreeMap::new(),
            unstored: BTreeMap::new(),
            unsteady: BTreeMap::new(),
        }
    }

    /// Do all steps, and open the gate for a flush.
    pub fn run(&mut self) -> Step<FlushGate> {
        let mut gate = FlushGate::default();
        let mut order = PassOrder::new(self.purpose);
        while let Some(step) = order.step() {
            assert!(!gate.may_flush());
            let end = match step {
                PassStep::ReadGitState => {
                    let read = self.read_git_state()?;
                    self.git = read.clone().unwrap_or_default();
                    steady(read.is_some())
                }
                PassStep::StoreObjects => steady(self.store_objects()?),
                PassStep::ReadGitStateAgain => {
                    let read = self.read_git_state()?;
                    steady(read.is_some_and(|read| read == self.git))
                }
                PassStep::StoreFiles => self.store_files()?,
                PassStep::StoreGitState => self.store_git_state()?,
                PassStep::ListAgain => self.list_again()?,
                PassStep::CheckGitState => {
                    let read = self.read_git_state()?;
                    steady(read.is_some_and(|read| read == self.git))
                }
                PassStep::Remove => self.remove(order.may_remove_objects())?,
            };
            order.advance(end);
        }
        gate.complete(&order);
        Ok(gate)
    }

    /// Between any two things that the daemon does, programs go on, or it is killed.
    fn tick(&mut self) -> Step<()> {
        self.steps_left = self.steps_left.checked_sub(1).ok_or(Killed)?;
        let steps = match self.pace {
            Pace::Rest => 0,
            Pace::Calm => usize::from(self.random.one_in(20)),
            Pace::Busy => self.random.below(3),
        };
        for _ in 0..steps {
            self.disk.step(self.random);
        }
        Ok(())
    }

    fn rules(&self, tree: &str) -> TreeRules<'_> {
        if tree == REPO {
            TreeRules::Repository
        } else {
            TreeRules::Workspace(&self.ignore)
        }
    }

    /// List a tree, one directory after the other, in any order.
    fn list(&mut self, tree: &'static str) -> Step<Listing> {
        let mut listing = Listing::new();
        let mut dirs = vec![tree.trim_end_matches('/').to_owned()];
        while !dirs.is_empty() {
            let dir = dirs.swap_remove(self.random.below(dirs.len()));
            self.tick()?;
            let names = self.disk.read_dir(&dir);
            let below = names.iter().filter(|(_, state)| state.kind.is_dir());
            dirs.extend(below.map(|(name, _)| name.clone()));
            listing.extend(relative(tree, names));
        }
        Ok(listing)
    }

    /// `None` if something was gone when it was to be read.
    fn read_git_state(&mut self) -> Step<Option<(Listing, BTreeMap<String, Content>)>> {
        let mut listing = self.list(REPO)?;
        listing.retain(|path, _| {
            self.rules(REPO).part(path) == Part::GitState && !path.ends_with("packed-refs")
        });
        let mut contents = BTreeMap::new();
        for path in listing.keys() {
            self.tick()?;
            let Some(node) = self.disk.at(&format!("{REPO}{path}")) else {
                return Ok(None);
            };
            if Found::Seen(node.state) != listing[path] {
                return Ok(None);
            }
            contents.insert(path.clone(), node.content.clone());
        }
        // Loose refs come first, because Git deletes them after it has packed them.
        self.tick()?;
        let packed = ".git/packed-refs";
        if let Some(node) = self.disk.at(&format!("{REPO}{packed}")) {
            listing.insert(packed.into(), Found::Seen(node.state));
            contents.insert(packed.into(), node.content.clone());
        }
        Ok(Some((listing, contents)))
    }

    /// Whether every object that was listed could be stored.
    fn store_objects(&mut self) -> Step<bool> {
        for dir in ["repo", "repo/.git", "repo/.git/objects"] {
            self.tick()?;
            if !self.store_new_objects(self.disk.read_dir(dir))? {
                return Ok(false);
            }
        }
        let packs = "repo/.git/objects/pack";
        let mut last = self.disk.read_dir(packs);
        for _ in 0..3 {
            if !self.store_new_objects(last.clone())? {
                return Ok(false);
            }
            self.tick()?;
            let now = self.disk.read_dir(packs);
            if now == last {
                return Ok(true);
            }
            last = now;
        }
        Ok(false)
    }

    fn store_new_objects(
        &mut self,
        files: Vec<(String, space_core::local_copy::DiskState)>,
    ) -> Step<bool> {
        for (path, found) in relative(REPO, files) {
            let is_object = self.rules(REPO).part(&path) == Part::Object || path == ".git";
            let Found::Seen(state) = found else { continue };
            let known = self.store.noted.get(REPO).and_then(|all| all.get(&path));
            let is_known = known.is_some_and(|n| !n.state.differs_from(&state));
            if is_object && !is_known && !self.take(REPO, &Change { path, state })? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Inode numbers of the files that the status names.
    pub fn named(&self) -> BTreeSet<u64> {
        let files = self.unstored.values().flatten();
        files.map(|change| change.state.ino).collect()
    }

    /// Read a file as often as it takes.
    fn read(&mut self, tree: &'static str, change: &Change) -> Step<Option<(Change, Content)>> {
        if change.state.kind.is_dir() {
            return Ok(Some((change.clone(), Content::None)));
        }
        let path = format!("{tree}{}", change.path);
        for attempt in 1.. {
            self.tick()?;
            let before = self.disk.at(&path).cloned();
            self.tick()?;
            let after = self.disk.at(&path).cloned();
            let (Some(before), Some(after)) = (before, after) else {
                break;
            };
            if before.state.kind != change.state.kind {
                break;
            }
            match after_reading(&before.state, &after.state, attempt, Duration::ZERO) {
                AfterReading::Store => {
                    if change.was_replaced(&before.state) {
                        self.unstored.entry(tree).or_default().push(change.clone());
                    }
                    let (path, state) = (change.path.clone(), before.state);
                    return Ok(Some((Change { path, state }, before.content)));
                }
                AfterReading::ReadAgain => {}
                AfterReading::KeepLast | AfterReading::StoreAsRead => {
                    self.unsteady.entry(tree).or_default().push(change.clone());
                    break;
                }
            }
        }
        self.unstored.entry(tree).or_default().push(change.clone());
        Ok(None)
    }

    /// Read and store one file. Returns whether that was possible.
    fn take(&mut self, tree: &'static str, change: &Change) -> Step<bool> {
        let Some((read, content)) = self.read(tree, change)? else {
            return Ok(false);
        };
        self.tick()?;
        self.store.put(tree, &read, content);
        Ok(!change.was_replaced(&read.state))
    }

    fn compare(&mut self, tree: &'static str) -> Step<Comparison> {
        let listing = self.list(tree)?;
        let noted = self.store.noted(tree);
        Ok(compare(self.rules(tree), &noted, &listing, self.purpose).unwrap())
    }

    fn store_files(&mut self) -> Step<StepEnd> {
        let mut end = StepEnd::Done;
        for tree in TREES {
            let compared = self.compare(tree)?;
            for change in compared.changed.iter().chain(&compared.unsettled) {
                if !self.take(tree, change)? {
                    end = StepEnd::ListAgain;
                }
            }
            if compared.needs_second_listing() {
                end = StepEnd::ListAgain;
            }
            self.first.insert(tree, compared);
        }
        Ok(end)
    }

    fn store_git_state(&mut self) -> Step<StepEnd> {
        self.tick()?;
        let noted = self.store.noted(REPO);
        let change = git_state_change(&noted, &self.git.0, self.purpose).unwrap();
        for name in &change.remove {
            self.store.remove(REPO, name);
        }
        for change in &change.store {
            self.store
                .put(REPO, change, self.git.1[&change.path].clone());
        }
        Ok(StepEnd::Done)
    }

    /// Each step is done for all trees before the next one, because files move between them.
    fn list_again(&mut self) -> Step<StepEnd> {
        for tree in TREES {
            let compared = self.compare(tree)?;
            let unsteady = self.unsteady.remove(tree).unwrap_or_default().into_iter();
            let left = unsteady.filter(|change| !compared.has_seen(change.state.ino));
            self.unstored.insert(tree, left.collect());
            self.second.insert(tree, compared);
        }
        for tree in TREES {
            let changes = self.proof(tree, |proof| proof.confirm_changes());
            for change in &changes.store {
                self.take(tree, change)?;
            }
            self.defer(tree, changes.deferred);
        }
        for tree in TREES {
            let dirs = self.proof(tree, |proof| proof.confirm_dirs());
            for change in &dirs.into_dirs {
                self.tick()?;
                self.store.remove(tree, &change.path);
                self.store.put(tree, change, Content::None);
            }
            for change in &dirs.below {
                self.take(tree, change)?;
            }
            self.defer(tree, dirs.deferred);
        }
        Ok(StepEnd::Done)
    }

    fn defer(&mut self, tree: &'static str, changes: Vec<Change>) {
        self.unstored.entry(tree).or_default().extend(changes);
    }

    fn proof<T>(&self, tree: &str, prove: impl Fn(Proof<'_>) -> T) -> T {
        let noted = TREES.map(|tree| self.store.noted(tree));
        let mut all = TREES.iter().zip(&noted).map(|(tree, noted)| {
            let proof = Proof {
                rules: self.rules(tree),
                noted,
                first: &self.first[tree],
                second: &self.second[tree],
                unstored: self.unstored.get(tree).map_or(&[][..], Vec::as_slice),
                others: &[],
            };
            (*tree, proof)
        });
        let own = all.clone().find(|(name, _)| *name == tree).unwrap().1;
        let others: Vec<_> = all
            .by_ref()
            .filter(|(name, _)| *name != tree)
            .map(|(_, proof)| proof)
            .collect();
        prove(Proof {
            others: &others,
            ..own
        })
    }

    fn remove(&mut self, may_remove_objects: bool) -> Step<StepEnd> {
        let mut read = BTreeMap::new();
        for tree in TREES {
            let turned = self.second[tree].turned.clone();
            for change in turned.iter().filter(|c| !c.state.kind.is_dir()) {
                if let Some(file) = self.read(tree, change)? {
                    read.insert((tree, change.path.clone()), file);
                }
            }
        }
        let all = TREES.map(|tree| {
            let last = self.proof(tree, |proof| proof.confirm_removals(may_remove_objects));
            (tree, last)
        });
        for (tree, last) in all {
            for exchange in &last.into_files {
                self.tick()?;
                let path = &exchange.change.path;
                for name in exchange.removed.iter().chain([path]) {
                    self.store.remove(tree, name);
                }
                let file = read.remove(&(tree, path.clone()));
                let (change, content) = file.expect("it was not read");
                self.store.put(tree, &change, content);
            }
            for name in &last.remove {
                self.tick()?;
                self.store.remove(tree, name);
            }
            self.defer(tree, last.deferred);
        }
        Ok(StepEnd::Done)
    }
}

const fn steady(is_steady: bool) -> StepEnd {
    if is_steady {
        StepEnd::Done
    } else {
        StepEnd::Unsteady
    }
}

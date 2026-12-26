//! A disk on which programs and Git change files one step at a time.

use super::Random;
use space_core::local_copy::{DiskKind, DiskState, DiskTime, Found, Listing};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const WS: &str = "ws/";
/// Another workspace, to which files are moved too.
pub const OTHER_WS: &str = "wt/";
pub const REPO: &str = "repo/";
const NAMES: [&str; 4] = ["a", "b", "x", "y"];
const BRANCHES: [&str; 4] = ["m", "n", "n/o", "p"];

/// Content of a file. Every number is written once, so that none can be mistaken for another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    None,
    Data(u64),
    /// The object that a ref names.
    Ref(u64),
    /// A Git object, and the one that it needs.
    Object(u64, Option<u64>),
    Pack(BTreeMap<u64, Option<u64>>),
    PackedRefs(BTreeMap<String, u64>),
}

#[derive(Debug, Clone)]
pub struct Node {
    pub state: DiskState,
    pub content: Content,
}

/// One change that takes effect at once.
#[derive(Debug, Clone)]
enum Op {
    Write(String, Content),
    /// Write another file and rename it over the path.
    Replace(String, Content),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
    /// Replace the refs of `packed-refs` by all that there are.
    PackRefs,
    /// Remove a loose ref if it still has the packed value.
    Prune(String, u64),
    /// Put everything that refs need into one pack.
    Repack(u64),
    /// Remove other packs and loose objects that this pack has, or that no ref needs.
    DropOld(String),
}

/// Every file by its path from the root of the copy.
#[derive(Default)]
pub struct Disk {
    pub nodes: BTreeMap<String, Node>,
    /// Files of the workspace that were neither written nor removed since the last
    /// [`Self::watch`], by inode number, with the number of their renames.
    pub untouched: BTreeMap<u64, (u64, u32)>,
    /// Paths of the workspace that have had the same file since then.
    pub in_place: BTreeSet<String>,
    /// Whether programs do nothing but rotate files.
    pub only_rotates: bool,
    /// Whether nothing works but Git.
    pub only_git: bool,
    next: u64,
    waiting: VecDeque<Op>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

impl Disk {
    pub fn new() -> Self {
        let mut disk = Self::default();
        for dir in ["repo/.git", "repo/.git/objects", "repo/.git/objects/pack"] {
            disk.apply(Op::Mkdir(dir.into()));
        }
        for dir in ["repo/.git/refs", "repo/.git/refs/heads"] {
            disk.apply(Op::Mkdir(dir.into()));
        }
        let head = Op::Write("repo/.git/HEAD".into(), Content::Data(0));
        disk.apply(head);
        disk
    }

    fn tick(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn time(&mut self) -> DiskTime {
        let seconds = i64::try_from(self.tick()).unwrap();
        DiskTime { seconds, nanos: 0 }
    }

    pub fn at(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    fn is_dir(&self, path: &str) -> bool {
        matches!(path, "ws" | "wt" | "repo")
            || self
                .at(path)
                .is_some_and(|node| node.state.kind == DiskKind::Dir)
    }

    pub fn below(&self, dir: &str) -> Vec<String> {
        let dir = format!("{dir}/");
        let names = self.nodes.range(dir.clone()..).map(|(name, _)| name);
        names
            .take_while(|name| name.starts_with(&dir))
            .cloned()
            .collect()
    }

    fn in_workspaces(&self) -> Vec<String> {
        [self.below("ws"), self.below("wt")].concat()
    }

    /// The names in one directory, as a listing reads them at one moment.
    pub fn read_dir(&self, dir: &str) -> Vec<(String, DiskState)> {
        let names = self.below(dir).into_iter();
        let own = names.filter(|name| parent(name) == dir);
        own.map(|name| (name.clone(), self.nodes[&name].state))
            .collect()
    }

    /// Begin to note which files keep still.
    pub fn watch(&mut self) {
        let files = self
            .nodes
            .iter()
            .filter(|(path, node)| !path.starts_with(REPO) && node.state.kind == DiskKind::File);
        let (mut untouched, mut in_place) = (BTreeMap::new(), BTreeSet::new());
        for (path, node) in files {
            let Content::Data(content) = node.content else {
                continue;
            };
            untouched.insert(node.state.ino, (content, 0));
            in_place.insert(path.clone());
        }
        (self.untouched, self.in_place) = (untouched, in_place);
    }

    fn put(&mut self, path: &str, kind: DiskKind, content: Content) {
        let time = self.time();
        let state = DiskState {
            ino: self.tick(),
            kind,
            mode: 0o755,
            size: 1,
            mtime: time,
            ctime: time,
        };
        self.nodes.insert(path.into(), Node { state, content });
    }

    fn forget(&mut self, path: &str) {
        self.in_place.remove(path);
        if let Some(node) = self.nodes.remove(path) {
            self.untouched.remove(&node.state.ino);
        }
    }

    fn apply(&mut self, op: Op) {
        match op {
            Op::Write(path, content) => {
                if !self.is_dir(parent(&path)) || self.is_dir(&path) {
                    return;
                }
                let time = self.time();
                self.in_place.remove(&path);
                if let Some(node) = self.nodes.get_mut(&path) {
                    (node.state.mtime, node.state.ctime) = (time, time);
                    node.content = content;
                    self.untouched.remove(&node.state.ino);
                } else {
                    self.put(&path, DiskKind::File, content);
                }
            }
            Op::Replace(path, content) => {
                if self.is_dir(parent(&path)) && !self.is_dir(&path) {
                    self.forget(&path);
                    self.put(&path, DiskKind::File, content);
                }
            }
            Op::Mkdir(path) => {
                if self.is_dir(parent(&path)) && self.at(&path).is_none() {
                    self.put(&path, DiskKind::Dir, Content::None);
                }
            }
            Op::Remove(path) => {
                if self.below(&path).is_empty() {
                    self.forget(&path);
                }
            }
            Op::Rename(from, to) => self.rename(&from, &to),
            Op::PackRefs => {
                let refs = self.refs();
                let packed = Content::PackedRefs(refs.clone());
                self.apply(Op::Replace("repo/.git/packed-refs".into(), packed));
                for (name, object) in refs {
                    self.waiting.push_back(Op::Prune(name, object));
                }
            }
            Op::Prune(name, object) => {
                let path = format!("repo/.git/{name}");
                if self
                    .at(&path)
                    .is_some_and(|n| n.content == Content::Ref(object))
                {
                    self.forget(&path);
                }
            }
            Op::Repack(id) => {
                let path = format!("repo/.git/objects/pack/pack-{id}.pack");
                let pack = Content::Pack(self.needed_objects());
                self.apply(Op::Replace(path.clone(), pack));
                self.waiting.push_front(Op::DropOld(path));
            }
            Op::DropOld(new) => self.drop_old(&new),
        }
    }

    fn rename(&mut self, from: &str, to: &str) {
        let is_below = to.starts_with(&format!("{from}/"));
        let fits = self.at(from).is_some() && self.is_dir(parent(to));
        let onto_other = self.at(to).is_some() && (self.is_dir(from) || self.is_dir(to));
        if from == to || is_below || !fits || onto_other {
            return;
        }
        self.forget(to);
        let time = self.time();
        for old in std::iter::once(from.to_owned()).chain(self.below(from)) {
            let mut node = self.nodes.remove(&old).unwrap();
            self.in_place.remove(&old);
            if let Some((_, renames)) = self.untouched.get_mut(&node.state.ino) {
                *renames += 1;
            }
            if old == from {
                node.state.ctime = time;
            }
            self.nodes
                .insert(format!("{to}{}", &old[from.len()..]), node);
        }
    }

    /// The refs as Git reads them. A loose one counts before a packed one.
    pub fn refs(&self) -> BTreeMap<String, u64> {
        let files = self.nodes.iter();
        refs_of(files.map(|(path, node)| (path.as_str(), &node.content)))
    }

    fn objects(&self) -> BTreeMap<u64, Option<u64>> {
        objects_of(self.nodes.values().map(|node| &node.content))
    }

    fn needed_objects(&self) -> BTreeMap<u64, Option<u64>> {
        let all = self.objects();
        let mut needed = BTreeMap::new();
        for mut object in self.refs().into_values().map(Some) {
            while let Some(id) = object {
                let next = *all.get(&id).expect("a program sees a broken repository");
                needed.insert(id, next);
                object = next;
            }
        }
        needed
    }

    fn drop_old(&mut self, new: &str) {
        // Git never drops what a ref needs that has come since.
        let Some(Content::Pack(packed)) = self.at(new).map(|node| node.content.clone()) else {
            return;
        };
        let needed = self.needed_objects();
        let old = self.below("repo/.git/objects").into_iter().find(|path| {
            let missing = |id: &u64| needed.contains_key(id) && !packed.contains_key(id);
            path != new
                && match &self.nodes[path].content {
                    Content::Object(id, _) => !missing(id),
                    Content::Pack(ids) => !ids.keys().any(missing),
                    _ => false,
                }
        });
        if let Some(old) = old {
            self.forget(&old);
            self.waiting.push_front(Op::DropOld(new.into()));
        }
    }

    /// Let a program do one step.
    pub fn step(&mut self, random: &mut Random) {
        if self.waiting.is_empty() {
            if self.only_rotates {
                self.plan_rotation(random);
                // Both at once, or the name would be missing for the time between them.
                self.settle();
            } else if self.only_git || random.one_in(3) {
                self.plan_git(random);
            } else {
                self.plan_edit(random);
            }
        }
        if let Some(op) = self.waiting.pop_front() {
            self.apply(op);
        }
    }

    /// Let the program that is at work finish.
    pub fn settle(&mut self) {
        while let Some(op) = self.waiting.pop_front() {
            self.apply(op);
        }
    }

    fn plan_edit(&mut self, random: &mut Random) {
        let there = self.in_workspaces();
        // Not too deep, so that names meet again and again.
        let is_open = |path: &&String| self.is_dir(path) && path.matches('/').count() < 3;
        let mut dirs: Vec<String> = there.iter().filter(is_open).cloned().collect();
        dirs.extend(["ws".into(), "wt".into()]);
        let path = format!("{}/{}", random.pick(&dirs), random.pick(&NAMES));
        let old = if there.is_empty() {
            path.clone()
        } else {
            random.pick(&there)
        };
        let content = Content::Data(self.tick());
        match random.below(10) {
            0 | 1 => self.waiting.push_back(Op::Write(path, content)),
            2 => self.waiting.push_back(Op::Replace(old, content)),
            3 => self.waiting.push_back(Op::Mkdir(path)),
            4 => self.waiting.push_back(Op::Remove(old)),
            5 | 6 => self.waiting.push_back(Op::Rename(old, path)),
            7 => self.rotate(old, path, content),
            8 => {
                // Everything below a directory, and a file in its place.
                let below = self.below(&old).into_iter().rev().map(Op::Remove);
                self.waiting.extend(below);
                self.waiting.push_back(Op::Remove(old.clone()));
                self.waiting.push_back(Op::Write(old, content));
            }
            _ => {
                // A file moves into a directory with its own former name.
                let (away, into) = (format!("{WS}tmp"), format!("{old}/x"));
                self.waiting
                    .push_back(Op::Rename(old.clone(), away.clone()));
                self.waiting.push_back(Op::Mkdir(old));
                self.waiting.push_back(Op::Rename(away, into));
            }
        }
    }

    /// As a program does with a log.
    fn rotate(&mut self, old: String, path: String, content: Content) {
        self.waiting.push_back(Op::Rename(old.clone(), path));
        self.waiting.push_back(Op::Write(old, content));
    }

    fn plan_rotation(&mut self, random: &mut Random) {
        let (dirs, files): (Vec<String>, Vec<String>) = self
            .in_workspaces()
            .into_iter()
            .partition(|path| self.is_dir(path));
        if !dirs.is_empty() && !files.is_empty() {
            let id = self.tick();
            let path = format!("{}/{id}", random.pick(&dirs));
            self.rotate(random.pick(&files), path, Content::Data(id));
        }
    }

    fn plan_git(&mut self, random: &mut Random) {
        let name = format!("refs/heads/{}", random.pick(&BRANCHES));
        let path = format!("repo/.git/{name}");
        let refs = self.refs();
        match random.below(9) {
            0..=3 => {
                let id = self.tick();
                let is_blocked = refs.keys().any(|other| {
                    other.starts_with(&format!("{name}/")) || name.starts_with(&format!("{other}/"))
                });
                if is_blocked {
                    return;
                }
                let object = Content::Object(id, refs.get(&name).copied());
                let file = format!("repo/.git/objects/{id}");
                self.waiting.push_back(Op::Replace(file, object));
                if let Some(dir) = path.strip_suffix("/o") {
                    self.waiting.push_back(Op::Mkdir(dir.into()));
                } else if self.is_dir(&path) {
                    self.waiting.push_back(Op::Remove(path.clone()));
                }
                self.waiting.push_back(Op::Replace(path, Content::Ref(id)));
            }
            4 => {
                // First from `packed-refs`, so that no old value comes back.
                let mut left = refs;
                left.remove(&name);
                let packed = Content::PackedRefs(left);
                self.waiting
                    .push_back(Op::Replace("repo/.git/packed-refs".into(), packed));
                self.waiting.push_back(Op::Remove(path));
            }
            5 | 6 => self.waiting.push_back(Op::PackRefs),
            7 => self.plan_worktree(),
            _ => {
                let id = self.tick();
                self.waiting.push_back(Op::Repack(id));
            }
        }
    }
}

impl Disk {
    /// Add a worktree with a submodule, or remove it.
    fn plan_worktree(&mut self) {
        let all = "repo/.git/worktrees";
        if self.is_dir(all) {
            let below = self.below(all).into_iter().rev().map(Op::Remove);
            self.waiting.extend(below);
            self.waiting.push_back(Op::Remove(all.into()));
            return;
        }
        for dir in ["", "/w", "/w/modules"] {
            self.waiting.push_back(Op::Mkdir(format!("{all}{dir}")));
        }
        for file in ["/w/HEAD", "/w/modules/s"] {
            let content = Content::Data(self.tick());
            self.waiting
                .push_back(Op::Write(format!("{all}{file}"), content));
        }
    }
}

pub fn refs_of<'a>(files: impl Iterator<Item = (&'a str, &'a Content)>) -> BTreeMap<String, u64> {
    let (mut packed, mut loose) = (BTreeMap::new(), BTreeMap::new());
    for (path, content) in files {
        match content {
            Content::PackedRefs(refs) => packed.clone_from(refs),
            Content::Ref(object) => {
                let name = path.trim_start_matches(REPO).trim_start_matches(".git/");
                loose.insert(name.to_owned(), *object);
            }
            _ => {}
        }
    }
    packed.extend(loose);
    packed
}

pub fn objects_of<'a>(contents: impl Iterator<Item = &'a Content>) -> BTreeMap<u64, Option<u64>> {
    let mut objects = BTreeMap::new();
    for content in contents {
        match content {
            Content::Object(id, needs) => {
                objects.insert(*id, *needs);
            }
            Content::Pack(all) => objects.extend(all),
            _ => {}
        }
    }
    objects
}

/// Paths of a tree as the store knows them.
pub fn relative(tree: &str, files: Vec<(String, DiskState)>) -> Listing {
    let found =
        |(path, state): (String, DiskState)| (path[tree.len()..].to_owned(), Found::Seen(state));
    files.into_iter().map(found).collect()
}

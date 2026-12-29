//! A model of several hosts that change files in one shared area and publish them.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod shared_support;

use shared_support::{endpoint, for_seeds, Random};
use space_core::{
    model::{Blake3Digest, InodePayload},
    shared::{merge_paths, Bases, PathMerge, PathMergeInput, SharedEntry},
};
use std::collections::{BTreeMap, BTreeSet};

type Tree = BTreeMap<String, SharedEntry>;

const NAMES: [&str; 8] = [
    "a",
    "a/b",
    "a/b/c",
    "a/d",
    "e",
    "e/f",
    "g",
    "g.conflict-a1a1a1a1",
];

#[derive(Default)]
struct Host {
    local: Tree,
    bases: Bases<String, SharedEntry>,
}

struct World {
    random: Random,
    hosts: Vec<Host>,
    stored: Tree,
    version: u64,
    next: u64,
    /// Contents that a user has replaced or deleted.
    dropped: BTreeSet<String>,
    trace: Vec<String>,
}

fn file(content: u64, mtime_ns: u64) -> SharedEntry {
    let data_b64 = format!("<{content}>");
    SharedEntry::File {
        payload: InodePayload::Inline { data_b64 },
        mode: 0o644,
        size: 8,
        mtime_ns,
    }
}

fn content(entry: &SharedEntry) -> Option<&String> {
    match entry {
        SharedEntry::File {
            payload: InodePayload::Inline { data_b64 },
            ..
        } => Some(data_b64),
        _ => None,
    }
}

fn contents(tree: &Tree) -> BTreeSet<String> {
    tree.values().filter_map(content).cloned().collect()
}

fn below<'a>(tree: &'a Tree, dir: &str) -> Vec<&'a String> {
    let dir = format!("{dir}/");
    tree.keys().filter(|path| path.starts_with(&dir)).collect()
}

/// Whether a file system can make `path` in `tree` now.
fn fits(tree: &Tree, path: &str) -> bool {
    let parent = path.rsplit_once('/').map(|(dir, _)| dir);
    parent.is_none_or(|dir| matches!(tree.get(dir), Some(SharedEntry::Dir { .. })))
}

impl World {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let hosts = (0..2 + random.below(3)).map(|_| Host::default()).collect();
        Self {
            random,
            hosts,
            stored: Tree::new(),
            version: 0,
            next: 0,
            dropped: BTreeSet::new(),
            trace: Vec::new(),
        }
    }

    fn edit(&mut self, at: usize) {
        self.next += 1;
        let mut names: Vec<String> = NAMES.iter().map(|name| (*name).to_owned()).collect();
        names.extend(self.hosts[at].local.keys().cloned());
        let path = self.random.pick(&names);
        // Few contents, so that hosts now and then write the same.
        let content = if self.random.one_in(4) {
            self.random.below(3) as u64
        } else {
            10 + self.next
        };
        let (is_dir, is_removal) = (self.random.one_in(4), self.random.one_in(3));
        let local = &mut self.hosts[at].local;
        let old = local.get(&path).cloned();
        let new = if is_removal {
            if !below(local, &path).is_empty() {
                return;
            }
            None
        } else if is_dir {
            Some(SharedEntry::Dir { mode: 0o755 })
        } else {
            Some(file(content, self.next))
        };
        let is_other_kind = old.as_ref().zip(new.as_ref()).is_some_and(|(old, new)| {
            matches!(old, SharedEntry::Dir { .. }) != matches!(new, SharedEntry::Dir { .. })
        });
        if is_other_kind || old == new || !fits(local, &path) {
            return;
        }
        self.trace.push(format!("{at} makes {path} {new:?}"));
        self.dropped
            .extend(old.as_ref().and_then(|old| self::content(old).cloned()));
        for data in new.iter().filter_map(self::content) {
            self.dropped.remove(data);
        }
        match new {
            Some(new) => local.insert(path, new),
            None => local.remove(&path),
        };
    }

    fn sync(&mut self, at: usize, is_reliable: bool) {
        for _ in 0..8 {
            let (version, stored) = (self.version, self.stored.clone());
            let host = &self.hosts[at];
            let endpoint = endpoint(at);
            let merge = merge_paths(&PathMergeInput {
                endpoint: &endpoint,
                bases: &host.bases,
                local: &host.local,
                stored: &stored,
            });
            let snapshot = Blake3Digest::hash(&self.next.to_le_bytes());
            self.next += 1;
            if !merge.publishes() {
                self.hosts[at].bases.record(&merge.agreed, true);
                return self.apply(at, &merge, is_reliable);
            }
            self.hosts[at].bases.sending(snapshot, &merge.agreed);
            if !is_reliable && self.random.one_in(3) {
                let other = self.random.below(self.hosts.len());
                if other == at {
                    self.edit(at);
                } else {
                    self.sync(other, true);
                }
            }
            if self.version != version {
                continue;
            }
            assert_tree(&merge.stored);
            self.version += 1;
            self.trace
                .push(format!("{at} publishes {:?}", merge.stored));
            self.stored = merge.stored.clone();
            if !is_reliable && self.random.one_in(5) {
                return;
            }
            self.hosts[at].bases.record(&merge.agreed, true);
            return self.apply(at, &merge, is_reliable);
        }
    }

    fn apply(&mut self, at: usize, merge: &PathMerge, is_reliable: bool) {
        for change in &merge.changes {
            let host = &mut self.hosts[at];
            let is_fit = match &change.to {
                Some(SharedEntry::Dir { .. }) => fits(&host.local, &change.path),
                Some(_) => {
                    let is_empty = below(&host.local, &change.path).is_empty();
                    is_empty && fits(&host.local, &change.path)
                }
                None => below(&host.local, &change.path).is_empty(),
            };
            let is_same = host.local.get(&change.path) == change.from.as_ref();
            if !is_same || !is_fit || (!is_reliable && self.random.one_in(12)) {
                self.trace.push(format!("{at} stops at {}", change.path));
                return;
            }
            self.trace.push(format!("{at} applies {change:?}"));
            match &change.to {
                Some(to) => host.local.insert(change.path.clone(), to.clone()),
                None => host.local.remove(&change.path),
            };
            host.bases.applied(&change.path, change.to.as_ref());
        }
    }

    fn check(&self) {
        assert_tree(&self.stored);
        let mut held = contents(&self.stored);
        for host in &self.hosts {
            assert_tree(&host.local);
            held.extend(contents(&host.local));
        }
        for made in 0..self.next {
            let data = format!("<{}>", 10 + made);
            let was_made = self.trace.iter().any(|line| line.contains(&data));
            let is_kept = held.contains(&data) || self.dropped.contains(&data);
            assert!(!was_made || is_kept, "content {} is lost", 10 + made);
        }
    }
}

fn assert_tree(tree: &Tree) {
    for path in tree.keys() {
        assert!(fits(tree, path), "{path} has no directory in {tree:?}");
    }
}

fn run(seed: u64) {
    let mut world = World::new(seed);
    let steps = 10 + world.random.below(40);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for _ in 0..steps {
            let at = world.random.below(world.hosts.len());
            if world.random.one_in(3) {
                let is_reliable = world.random.one_in(2);
                world.sync(at, is_reliable);
            } else {
                world.edit(at);
            }
        }
        world.check();
        for round in 0.. {
            assert!(round < 10, "the hosts do not agree");
            let version = world.version;
            for at in 0..world.hosts.len() {
                world.sync(at, true);
            }
            if world.version == version && world.hosts.iter().all(|host| host.local == world.stored)
            {
                break;
            }
        }
        world.check();
    }));
    if let Err(cause) = result {
        println!("{}", world.trace.join("\n"));
        std::panic::resume_unwind(cause);
    }
}

#[test]
fn no_content_is_lost_and_all_hosts_agree() {
    for_seeds(2_000, run);
}

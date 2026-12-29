//! Generated histories of programs, Git and a daemon that takes their changes over from a local
//! copy, with crashes at every step.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(dead_code)] // Both support modules serve other tests too.

mod local_copy_support;
mod shared_support;

use local_copy_support::{
    disk::{objects_of, refs_of, Content, Disk},
    for_seeds, Pace, Pass, Random, Store,
};
use space_core::local_copy::{FlushGate, PassPurpose};
use std::{cell::Cell, collections::BTreeMap};

/// Every ref in the store leads only to objects that are there too.
fn check_refs(store: &Store) {
    let files = store.files.iter();
    let refs = refs_of(files.map(|(path, (_, content))| (path.as_str(), content)));
    let objects = objects_of(store.files.values().map(|(_, content)| content));
    for (name, first) in refs {
        let mut object = Some(first);
        while let Some(id) = object {
            let next = objects.get(&id);
            object = *next.unwrap_or_else(|| panic!("{name} needs object {id}"));
        }
    }
}

/// How often files were looked for, and how often the status had to name one instead.
#[derive(Default)]
struct Looked {
    found: Cell<u32>,
    named: Cell<u32>,
}

/// The name under which the store has a file with this content.
fn name_of(store: &Store, content: u64) -> Option<String> {
    let mut files = store.files.iter();
    let found = files.find(|(_, (_, stored))| *stored == Content::Data(content));
    found.map(|(path, _)| path.clone())
}

/// Check what a flush would now take from the store. `before` is the store from before the pass.
/// A file that is not there must be one that the status names.
fn check_flushable(pass: &Pass<'_>, before: &Store, looked: &Looked) {
    check_refs(pass.store);
    let named = pass.named();
    let is_named = |ino: &u64| named.contains(ino);
    for (ino, (content, renames)) in &pass.disk.untouched {
        if *renames > 1 {
            continue; // It can be missed, and the next pass stores it.
        }
        if pass.store.has(*content) {
            looked.found.set(looked.found.get() + 1);
        } else if is_named(ino) {
            looked.named.set(looked.named.get() + 1);
            // Another file may have its name now, but the name does not go while the file waits.
            let old = name_of(before, *content);
            let is_left = old.is_none_or(|path| pass.store.files.contains_key(&path));
            assert!(is_left, "the name of {ino} with {content} went too early");
        } else {
            // It is new, nobody waits for it, and the next pass finds it.
            let may_be_missed = pass.purpose == PassPurpose::Background && !before.has(*content);
            assert!(
                may_be_missed,
                "file {ino} with {content}, renamed {renames} times, is lost"
            );
        }
    }
    for path in &pass.disk.in_place {
        let node = pass.disk.at(path).unwrap();
        let stored = pass.store.files.get(path).map(|(_, content)| content);
        let is_there = stored == Some(&node.content);
        assert!(
            is_there || is_named(&node.state.ino),
            "'{path}' is {stored:?}"
        );
    }
}

fn check_equal(disk: &Disk, store: &Store) {
    let on_disk: BTreeMap<_, _> = disk
        .nodes
        .iter()
        .map(|(path, node)| (path.clone(), (node.state.kind, node.content.clone())))
        .collect();
    assert_eq!(on_disk, store.files);
}

fn purpose(random: &mut Random) -> PassPurpose {
    if random.one_in(2) {
        PassPurpose::Awaited
    } else {
        PassPurpose::Background
    }
}

fn run_history(seed: u64, mut disk: Disk, pace: Pace, looked: &Looked) {
    let (mut random, mut store) = (Random(seed), Store::default());
    for _ in 0..12 {
        for _ in 0..random.below(12) {
            disk.step(&mut random);
        }
        let before = store.clone();
        let purpose = purpose(&mut random);
        let is_killed = random.one_in(3);
        let steps = if is_killed {
            random.below(150)
        } else {
            usize::MAX
        };
        let world = (&mut disk, &mut store, &mut random);
        let mut pass = Pass::new(world, purpose, pace, steps);
        // A daemon that is killed leaves the gate shut, and the next one begins with a pass.
        if pass.run().is_ok_and(FlushGate::may_flush) {
            check_flushable(&pass, &before, looked);
        }
    }
    // Once the programs rest, one pass finds everything.
    disk.settle();
    let world = (&mut disk, &mut store, &mut random);
    let mut pass = Pass::new(world, PassPurpose::Background, Pace::Rest, usize::MAX);
    assert!(pass.run().unwrap().may_flush());
    assert_eq!(pass.named().len(), 0);
    check_equal(&disk, &store);
    check_refs(&store);
}

/// Run histories at one pace, and return how many files were found for each one that was only
/// named.
fn found_for_each_named(pace: Pace) -> u32 {
    let looked = Looked::default();
    for_seeds(1_500, |seed| run_history(seed, Disk::new(), pace, &looked));
    let (found, named) = (looked.found.get(), looked.named.get());
    assert!(found > 1_000 && named > 0, "{found} found, {named} named");
    found / named
}

#[test]
fn no_history_loses_a_file_or_an_object() {
    let found = found_for_each_named(Pace::Calm);
    assert!(found > 50, "{found}");
}

#[test]
fn no_history_of_a_busy_disk_loses_a_file_or_an_object() {
    let found = found_for_each_named(Pace::Busy);
    assert!(found >= 1, "{found}");
}

/// Refs move and objects go while a pass reads them, far more often than beside other programs.
#[test]
fn no_history_of_git_alone_loses_an_object() {
    for_seeds(1_500, |seed| {
        let mut disk = Disk::new();
        disk.only_git = true;
        run_history(seed, disk, Pace::Calm, &Looked::default());
    });
}

/// The same history with a crash at every step in turn, and a next daemon that finishes.
#[test]
fn a_crash_at_every_step_of_a_pass_is_repaired_by_the_next_one() {
    for_seeds(12, |seed| {
        let mut crashes = 0;
        for steps in 0.. {
            let mut random = Random(seed);
            let (mut disk, mut store) = (Disk::new(), Store::default());
            for is_first in [true, false] {
                for _ in 0..40 {
                    disk.step(&mut random);
                }
                disk.settle();
                let limit = if is_first { usize::MAX } else { steps };
                let world = (&mut disk, &mut store, &mut random);
                let mut pass = Pass::new(world, PassPurpose::Awaited, Pace::Rest, limit);
                let ended = pass.run();
                assert!(ended.is_ok() || !is_first);
                crashes += usize::from(ended.is_err());
            }
            let is_last = crashes == steps;
            let world = (&mut disk, &mut store, &mut random);
            let mut pass = Pass::new(world, PassPurpose::Background, Pace::Rest, usize::MAX);
            assert!(pass.run().unwrap().may_flush());
            check_equal(&disk, &store);
            check_refs(&store);
            if is_last {
                break;
            }
        }
        assert!(crashes > 20, "{crashes}");
    });
}

/// Files that had their only name taken by another one: content and that name.
fn rotated(disk: &Disk, before: &Store) -> Vec<(u64, String)> {
    let renamed = disk.untouched.values().filter(|(_, times)| *times == 1);
    let named = renamed.filter_map(|(content, _)| Some((*content, name_of(before, *content)?)));
    named.filter(|(_, path)| disk.at(path).is_some()).collect()
}

/// `mv a b; touch a` in the middle of a listing: no name is gone, and `b` was not there when its
/// directory was read.
#[test]
fn a_file_whose_name_is_taken_again_is_found() {
    let (hits, looked) = (Cell::new(0), Looked::default());
    for_seeds(3_000, |seed| {
        let mut random = Random(seed);
        let (mut disk, mut store) = (Disk::new(), Store::default());
        for _ in 0..30 {
            disk.step(&mut random);
        }
        disk.settle();
        let world = (&mut disk, &mut store, &mut random);
        let mut first = Pass::new(world, PassPurpose::Background, Pace::Rest, usize::MAX);
        assert!(first.run().unwrap().may_flush());
        let before = store.clone();
        disk.only_rotates = true;
        let world = (&mut disk, &mut store, &mut random);
        let mut pass = Pass::new(world, PassPurpose::Background, Pace::Calm, usize::MAX);
        assert!(pass.run().unwrap().may_flush());
        check_flushable(&pass, &before, &looked);
        hits.set(hits.get() + rotated(pass.disk, &before).len());
    });
    assert!(hits.get() > 200, "{}", hits.get());
}

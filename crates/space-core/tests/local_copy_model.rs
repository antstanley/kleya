//! Generated histories of programs, Git and a daemon that takes their changes over from a local
//! copy, with crashes at every step.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(dead_code)] // Both support modules serve other tests too.

mod local_copy_support;
mod shared_support;

use local_copy_support::{
    disk::{objects_of, refs_of, Disk, WS},
    for_seeds, Pass, Random, Store,
};
use space_core::local_copy::{DiskKind, PassPurpose};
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

fn run_history(seed: u64, looked: &Looked) {
    let mut random = Random(seed);
    let (mut disk, mut store) = (Disk::new(), Store::default());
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
        let mut pass = Pass::new(world, purpose, true, steps);
        // A daemon that is killed leaves the gate shut, and the next one begins with a pass.
        if pass.run().is_ok_and(|gate| gate.may_flush()) {
            check_flushable(&pass, &before, looked);
        }
    }
    // Once the programs rest, one pass finds everything.
    disk.settle();
    let world = (&mut disk, &mut store, &mut random);
    let mut pass = Pass::new(world, PassPurpose::Background, false, usize::MAX);
    assert!(pass.run().unwrap().may_flush());
    assert_eq!(pass.named().len(), 0);
    check_equal(&disk, &store);
    check_refs(&store);
}

#[test]
fn no_history_loses_a_file_or_an_object() {
    let looked = Looked::default();
    for_seeds(3_000, |seed| run_history(seed, &looked));
    let (found, named) = (looked.found.get(), looked.named.get());
    assert!(found > 100 * named, "{found} found, {named} named");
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
                let mut pass = Pass::new(world, PassPurpose::Awaited, false, limit);
                let ended = pass.run();
                assert!(ended.is_ok() || !is_first);
                crashes += usize::from(ended.is_err());
            }
            let is_last = crashes == steps;
            let world = (&mut disk, &mut store, &mut random);
            let mut pass = Pass::new(world, PassPurpose::Background, false, usize::MAX);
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

/// `mv a b; touch a` in the middle of a listing: no name is gone, and `b` was not there when its
/// directory was read.
#[test]
fn a_file_whose_name_is_taken_again_is_found() {
    let (is_hit, looked) = (Cell::new(0), Looked::default());
    for_seeds(3_000, |seed| {
        let mut random = Random(seed);
        let (mut disk, mut store) = (Disk::new(), Store::default());
        for _ in 0..30 {
            disk.step(&mut random);
        }
        disk.settle();
        let world = (&mut disk, &mut store, &mut random);
        Pass::new(world, PassPurpose::Background, false, usize::MAX)
            .run()
            .unwrap();
        let before = store.clone();
        let world = (&mut disk, &mut store, &mut random);
        let mut pass = Pass::new(world, PassPurpose::Background, true, usize::MAX);
        pass.run().unwrap();
        check_flushable(&pass, &before, &looked);
        // The file is in the store, and its old name stands for another one.
        let renamed = pass
            .disk
            .untouched
            .iter()
            .filter(|(_, (_, renames))| *renames == 1);
        for (_, (content, _)) in renamed {
            let mut old = before.files.iter();
            let old =
                old.find(|(_, (_, c))| *c == local_copy_support::disk::Content::Data(*content));
            is_hit.set(
                is_hit.get()
                    + usize::from(old.is_some_and(|(path, _)| {
                        path.starts_with(WS)
                            && pass
                                .disk
                                .at(path)
                                .is_some_and(|node| node.state.kind == DiskKind::File)
                    })),
            );
        }
    });
    assert!(is_hit.get() > 20, "{}", is_hit.get());
}

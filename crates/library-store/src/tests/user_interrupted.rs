//! Stops or fails a change of the set at each of its steps, also while a harness writes.

use super::{
    user::{one, two, Machine, KIRO},
    *,
};
use crate::tree::Step;
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
    rc::Rc,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Stopped,
    Failed,
    FullDisk,
}

const ENDS: [End; 3] = [End::Stopped, End::Failed, End::FullDisk];

type Change = fn(&Machine) -> Result<Used>;

fn begin(machine: &Machine) -> Result<Used> {
    machine.try_use(&one(), false, Options::default())
}

fn update(machine: &Machine) -> Result<Used> {
    machine.try_use(&two(), false, Options::default())
}

fn remove(machine: &Machine) -> Result<Used> {
    machine.try_remove(Options::default())
}

/// Let the step with the number `at` end like this, after `before_it` was called for every step.
fn end_at(
    machine: &mut Machine,
    at: usize,
    end: End,
    before_it: impl Fn(Step, &str) + 'static,
) -> Rc<Cell<bool>> {
    let (count, reached) = (Cell::new(0), Rc::new(Cell::new(false)));
    let is_reached = Rc::clone(&reached);
    machine.node.hook = Some(Rc::new(move |step, path| {
        before_it(step, path);
        let now = count.replace(count.get() + 1);
        if now < at || (now > at && end != End::FullDisk) {
            return Ok(());
        }
        is_reached.set(true);
        assert!(end != End::Stopped, "stopped by the test");
        Err(Error::Io(std::io::ErrorKind::StorageFull.into()))
    }));
    reached
}

fn quietly(run: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(run));
}

fn prepared(is_used: bool) -> Machine {
    let machine = Machine::with_settings();
    if is_used {
        machine.install(&one());
    }
    machine
}

/// End `change` at every step. Afterwards the files are as before or after it, byte for byte.
fn end_everywhere(change: Change, is_used: bool, end: End) {
    let first = Machine::with_settings().snapshot();
    let ends = {
        let machine = prepared(is_used);
        let before = machine.snapshot();
        change(&machine).unwrap();
        [before, machine.snapshot()]
    };
    for_every_step(|at| {
        let mut machine = prepared(is_used);
        let reached = end_at(&mut machine, at, end, |_, _| {});
        quietly(|| drop(change(&machine)));
        machine.node.hook = None;
        if !reached.get() {
            assert!(at > 20, "a change has more steps");
            return false;
        }
        let context = format!("{end:?} at {at}");
        if end == End::Failed {
            let now = machine.snapshot();
            let differ = |end: &BTreeMap<String, (u32, String)>| {
                let paths = now.keys().chain(end.keys());
                let paths = paths.filter(|path| now.get(*path) != end.get(*path));
                paths.cloned().collect::<Vec<_>>()
            };
            let differ = ends.each_ref().map(differ);
            assert!(ends.contains(&now), "{context}: {differ:?}");
        }
        let status = machine.status();
        let now = machine.snapshot();
        assert!(ends.contains(&now), "{context}: {:?}", now.keys());
        assert_eq!(status.report.items, [], "{context}");
        // The way back is known in each case.
        machine.try_remove(Options::default()).unwrap();
        assert_eq!(machine.snapshot(), first, "{context}");
        let state = machine.home(".config/kleya/in-use/user");
        let left = fs::read_dir(state).map_or(0, Iterator::count);
        assert_eq!(left, 0, "{context}");
        true
    });
}

#[test]
fn a_first_use_can_stop_anywhere() {
    end_everywhere(begin, false, ENDS[0]);
}

#[test]
fn a_first_use_can_fail_anywhere() {
    end_everywhere(begin, false, ENDS[1]);
}

#[test]
fn a_first_use_can_meet_a_full_disk() {
    end_everywhere(begin, false, ENDS[2]);
}

#[test]
fn an_update_of_the_set_can_stop_anywhere() {
    end_everywhere(update, true, ENDS[0]);
}

#[test]
fn an_update_of_the_set_can_fail_anywhere() {
    end_everywhere(update, true, ENDS[1]);
}

#[test]
fn an_update_of_the_set_can_meet_a_full_disk() {
    end_everywhere(update, true, ENDS[2]);
}

#[test]
fn a_removal_of_the_set_can_stop_anywhere() {
    end_everywhere(remove, true, ENDS[0]);
}

#[test]
fn a_removal_of_the_set_can_fail_anywhere() {
    end_everywhere(remove, true, ENDS[1]);
}

#[test]
fn a_removal_of_the_set_can_meet_a_full_disk() {
    end_everywhere(remove, true, ENDS[2]);
}

/// A Library for the harness whose file is written meanwhile. Every step is then near that.
fn only_kiro() -> Library {
    let servers = json!({ "docs": { "url": "https://example.com/1" } });
    library_for(json!(["kiro"]), "team", &[("review", "one")], servers)
}

/// The value that a harness writes right before Kleya exchanges its file is never lost, wherever
/// the change ends after that.
fn end_while_a_harness_writes(is_removal: bool, end: End) {
    let begun = |machine: &Machine| machine.try_use(&only_kiro(), false, Options::default());
    for_every_step(|at| {
        let mut machine = Machine::with_settings();
        if is_removal {
            begun(&machine).unwrap();
        }
        let (file, was_written) = (machine.home(KIRO), Rc::new(Cell::new(false)));
        let written = Rc::clone(&was_written);
        let reached = end_at(&mut machine, at, end, move |step, path| {
            if step == Step::Replace && path == KIRO && !written.replace(true) {
                let text = fs::read_to_string(&file).unwrap();
                let beside = file.with_extension("harness");
                fs::write(&beside, text.replace("\"a\"", "\"mine-too\"")).unwrap();
                fs::rename(&beside, &file).unwrap();
            }
        });
        quietly(|| {
            drop(if is_removal {
                remove(&machine)
            } else {
                begun(&machine)
            });
        });
        machine.node.hook = None;
        if !reached.get() {
            assert!(at > 20, "a change has more steps");
            assert!(was_written.get());
            return false;
        }
        let context = format!("{end:?} at {at}");
        assert_eq!(machine.status().report.items, [], "{context}");
        let has_value = || machine.node.read(KIRO).contains("mine-too") == was_written.get();
        assert!(has_value(), "{context}: {}", machine.node.read(KIRO));
        let left = fs::read_dir(machine.home(".kiro/settings")).unwrap();
        assert_eq!(left.count(), 1, "{context}");
        remove(&machine).unwrap();
        assert!(has_value(), "{context}: {}", machine.node.read(KIRO));
        assert!(
            !machine.node.read(KIRO).contains("example.com"),
            "{context}"
        );
        true
    });
}

#[test]
fn a_first_use_keeps_what_a_harness_writes_wherever_it_ends() {
    for end in ENDS {
        end_while_a_harness_writes(false, end);
    }
}

#[test]
fn a_removal_keeps_what_a_harness_writes_wherever_it_ends() {
    for end in ENDS {
        end_while_a_harness_writes(true, end);
    }
}

#[test]
fn a_recovery_of_the_set_can_stop_anywhere_too() {
    let first = Machine::with_settings().snapshot();
    for at in [30, 60] {
        for_every_step(|second| {
            let mut machine = prepared(true);
            let reached = end_at(&mut machine, at, End::Stopped, |_, _| {});
            quietly(|| drop(update(&machine)));
            assert!(reached.get());
            let reached = end_at(&mut machine, second, End::Stopped, |_, _| {});
            quietly(|| drop(machine.status()));
            machine.node.hook = None;
            assert_eq!(machine.status().report.items, [], "{at}, then {second}");
            machine.try_remove(Options::default()).unwrap();
            assert_eq!(machine.snapshot(), first, "{at}, then {second}");
            reached.get()
        });
    }
}

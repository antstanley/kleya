//! Stops the store at each of its steps, and looks at what the next request makes of it.

use super::*;
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
    rc::Rc,
};

/// How a step ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    /// The daemon is gone, and nothing after this step runs.
    Stopped,
    /// This one step fails.
    Failed,
    /// This step and every later one fail, as on a full disk.
    FullDisk,
}

/// Let the step with the number `at` end like this. Returns whether it was reached.
fn end_at(node: &mut Node, at: usize, end: End) -> Rc<Cell<bool>> {
    let (count, reached) = (Cell::new(0), Rc::new(Cell::new(false)));
    let is_reached = Rc::clone(&reached);
    node.hook = Some(Rc::new(move |_, _| {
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

type Snapshot = BTreeMap<String, (u32, String)>;

/// A change that begins with a prepared Node.
struct Change {
    prepare: fn() -> Node,
    run: fn(&Node) -> Result<LibraryReport>,
}

impl Change {
    /// The files before and after it.
    fn ends(&self) -> (Snapshot, Snapshot) {
        let node = (self.prepare)();
        let before = node.snapshot();
        let report = (self.run)(&node).unwrap();
        assert_eq!(report.outcome, LibraryOutcome::Changed);
        (before, node.snapshot())
    }
}

fn updated() -> Node {
    let node = Node::with_settings();
    node.attach(&first());
    node
}

/// A Node on which somebody has changed two items of the Library.
fn edited() -> Node {
    let node = updated();
    node.write(SKILL, "mine");
    node.replace(CODEX, "example.com/1", "example.com/mine");
    node
}

const CHANGES: [Change; 5] = [
    Change {
        prepare: Node::with_settings,
        run: |node| node.try_attach(&first(), Options::default()),
    },
    Change {
        prepare: updated,
        run: |node| node.try_attach(&second(), Options::default()),
    },
    Change {
        prepare: updated,
        run: |node| node.with(|store| store.detach(Options::default())),
    },
    Change {
        prepare: edited,
        run: |node| node.try_attach(&second(), FORCE),
    },
    Change {
        prepare: edited,
        run: |node| node.with(|store| store.detach(FORCE)),
    },
];

/// Every line of the configuration files in one order, because the fields of an entry that is put
/// back can have another one. All other files are compared as they are.
fn in_order(files: &Snapshot) -> Snapshot {
    let mut files = files.clone();
    for path in [CODEX, OPENCODE] {
        if let Some((_, text)) = files.get_mut(path) {
            let lines = text.lines().map(|line| line.trim_end_matches(','));
            let mut lines: Vec<_> = lines.collect();
            lines.sort_unstable();
            *text = lines.join("\n");
        }
    }
    files
}

/// What is not as in `expected`, because all files are too much to read.
fn difference(now: &Snapshot, expected: &Snapshot) -> String {
    let paths: std::collections::BTreeSet<_> = now.keys().chain(expected.keys()).collect();
    let differ = paths
        .into_iter()
        .filter(|path| now.get(*path) != expected.get(*path));
    let differ = differ.map(|path| format!("{path}: {:?}", now.get(path)));
    differ.collect::<Vec<_>>().join(
        "
",
    )
}

/// Check that the Node is in one of these states and knows it.
fn settled(node: &Node, ends: [&Snapshot; 2], context: &str) {
    let status = node.status();
    let now = node.snapshot();
    let is_settled = ends.iter().any(|end| in_order(end) == in_order(&now));
    assert!(is_settled, "{context}: {}", difference(&now, ends[0]));
    assert!(
        !node.state().join("pending-library.json").exists(),
        "{context}"
    );
    let is_known = status.name.is_some() == now.contains_key(SKILL);
    assert!(is_known, "{context}: {status:?}");
    // Whatever the state is, the Library can be replaced and removed.
    node.try_attach(&second(), FORCE).unwrap();
    assert_eq!(node.status().items, [], "{context}");
    node.detach(Options::default());
    assert_eq!(
        node.snapshot(),
        Node::with_settings().snapshot(),
        "{context}"
    );
    assert!(node.stored().is_empty(), "{context}");
}

fn stop_quietly(run: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(run));
}

/// Run each change with a step that ends early, for `share` of all steps.
fn at_every_step(
    end: End,
    change: &Change,
    check: impl Fn(&mut Node, &Snapshot, &Snapshot, &str) + Sync,
) {
    let (before, after) = change.ends();
    for_every_step(|at| {
        let mut node = (change.prepare)();
        let reached = end_at(&mut node, at, end);
        stop_quietly(|| {
            let outcome = (change.run)(&node);
            assert!(
                outcome.is_err()
                    || !reached.get()
                    || in_order(&node.snapshot()) == in_order(&after)
            );
        });
        node.hook = None;
        if !reached.get() {
            assert!(at > 20, "a change has more steps");
            return false;
        }
        check(&mut node, &before, &after, &format!("{end:?} at {at}"));
        true
    });
}

fn stop_every_step(change: &Change) {
    at_every_step(End::Stopped, change, |node, before, after, context| {
        settled(node, [before, after], context);
    });
}

#[test]
fn a_first_attach_can_stop_anywhere() {
    stop_every_step(&CHANGES[0]);
}

#[test]
fn an_update_can_stop_anywhere() {
    stop_every_step(&CHANGES[1]);
}

#[test]
fn a_detach_can_stop_anywhere() {
    stop_every_step(&CHANGES[2]);
}

#[test]
fn a_forced_update_can_stop_anywhere() {
    stop_every_step(&CHANGES[3]);
}

#[test]
fn a_forced_detach_can_stop_anywhere() {
    stop_every_step(&CHANGES[4]);
}

fn fail_every_step(change: &Change) {
    at_every_step(End::Failed, change, |node, before, after, context| {
        let now = node.snapshot();
        // A failure after the record was written is no failure of the change.
        let is_settled = [before, after].contains(&&now) || in_order(&now) == in_order(before);
        assert!(is_settled, "{context}: {}", difference(&now, before));
        settled(node, [before, after], context);
    });
}

#[test]
fn a_first_attach_that_fails_is_undone_at_once() {
    fail_every_step(&CHANGES[0]);
}

#[test]
fn an_update_that_fails_is_undone_at_once() {
    fail_every_step(&CHANGES[1]);
}

#[test]
fn a_detach_that_fails_is_undone_at_once() {
    fail_every_step(&CHANGES[2]);
}

fn fill_disk_at_every_step(change: &Change) {
    at_every_step(End::FullDisk, change, |node, before, after, context| {
        settled(node, [before, after], context);
    });
}

#[test]
fn a_first_attach_on_a_full_disk_ends_when_there_is_space_again() {
    fill_disk_at_every_step(&CHANGES[0]);
}

#[test]
fn an_update_on_a_full_disk_ends_when_there_is_space_again() {
    fill_disk_at_every_step(&CHANGES[1]);
}

#[test]
fn a_detach_on_a_full_disk_ends_when_there_is_space_again() {
    fill_disk_at_every_step(&CHANGES[2]);
}

#[test]
fn a_recovery_can_stop_anywhere_too() {
    let change = &CHANGES[1];
    let (before, after) = change.ends();
    for (at, end) in [(15, End::Stopped), (40, End::Stopped), (60, End::FullDisk)] {
        for_every_step(|second_stop| {
            let mut node = (change.prepare)();
            let reached = end_at(&mut node, at, end);
            stop_quietly(|| drop((change.run)(&node)));
            assert!(reached.get());
            let reached = end_at(&mut node, second_stop, End::Stopped);
            stop_quietly(|| drop(node.with(|store| store.status(""))));
            node.hook = None;
            settled(
                &node,
                [&before, &after],
                &format!("{at}, then {second_stop}"),
            );
            reached.get()
        });
    }
}

/// Stop an update after half of its files, and let somebody change `path` before the next request.
fn changed_between(path: &str, text: &str) -> Node {
    let mut node = updated();
    end_at(&mut node, 45, End::Stopped);
    stop_quietly(|| drop(node.try_attach(&second(), Options::default())));
    node.hook = None;
    assert!(node.state().join("pending-library.json").exists());
    node.write(path, text);
    node
}

#[test]
fn what_somebody_changed_after_a_stop_is_left_and_reported() {
    // Files of the new Library, and one that the change removes.
    for path in [SKILL, ".agents/skills/gone/SKILL.md"] {
        let node = changed_between(path, "mine");
        let status = node.status();
        assert_eq!(status.name.as_ref().unwrap().as_str(), "other");
        assert_eq!(node.read(path), "mine");
        let item = directory_of_test(path);
        assert_eq!(states(&status), [(item, State::Modified)]);
        assert_eq!(
            node.detach(Options::default()).outcome,
            LibraryOutcome::Refused
        );
        assert_eq!(node.detach(FORCE).outcome, LibraryOutcome::Changed);
        assert_eq!(node.snapshot(), Node::with_settings().snapshot());
    }
}

fn directory_of_test(path: &str) -> &str {
    path.strip_suffix("/SKILL.md").unwrap()
}

#[test]
fn a_failed_recovery_keeps_the_journal_and_is_tried_again() {
    let node = changed_between(CODEX, "broken = \n");
    for _ in 0..2 {
        let error = node.with(|store| store.status("")).unwrap_err().to_string();
        assert!(
            error.contains(".codex/config.toml cannot be parsed"),
            "{error}"
        );
        assert!(node.state().join("pending-library.json").exists());
        assert_eq!(node.read(CODEX), "broken = \n");
    }
    fs::write(node.home(CODEX), CODEX_TEXT).unwrap();
    // The entries of the old Library are gone, which is what somebody else has done.
    assert_eq!(node.status().items_total, 1);
    node.try_attach(&second(), FORCE).unwrap();
    assert_eq!(node.status().items, []);
}

#[test]
fn a_stopped_detach_that_meets_a_change_is_undone() {
    let entry = format!("{CODEX}#mcp_servers.docs");
    for item in [directory_of_test(SKILL), entry.as_str()] {
        let mut node = updated();
        // The journal is there, and nothing of the Library is gone yet.
        node.hook = Some(Rc::new(|_, path| {
            assert!(!path.contains("config.toml"), "stopped by the test");
            Ok(())
        }));
        stop_quietly(|| drop(node.with(|store| store.detach(Options::default()))));
        node.hook = None;
        assert!(node.state().join("pending-library.json").exists());
        if item == entry {
            node.replace(CODEX, "example.com/1", "example.com/mine");
        } else {
            node.write(SKILL, "mine");
        }
        let changed = node.snapshot();
        let status = node.status();
        assert_eq!(status.name.as_ref().unwrap().as_str(), "team");
        assert_eq!(states(&status), [(item, State::Modified)]);
        assert!(!node.state().join("pending-library.json").exists());
        assert_eq!(in_order(&node.snapshot()), in_order(&changed));
    }
}

#[test]
fn a_link_that_appears_after_a_stop_is_left_as_it_is() {
    let mut node = updated();
    // The new contents are there, beside the file.
    node.hook = Some(Rc::new(|step, path| {
        assert!(step != Step::Look || path != SKILL, "stopped by the test");
        Ok(())
    }));
    stop_quietly(|| drop(node.try_attach(&second(), Options::default())));
    node.hook = None;
    let beside = || {
        let directory = node.home(directory_of_test(SKILL));
        fs::read_dir(directory).unwrap().count()
    };
    let with_new = beside();
    node.write("outside", "private");
    fs::remove_file(node.home(SKILL)).unwrap();
    symlink(node.home("outside"), node.home(SKILL)).unwrap();
    let status = node.status();
    assert_eq!(status.name.as_ref().unwrap().as_str(), "other");
    assert_eq!(
        states(&status),
        [(directory_of_test(SKILL), State::Conflict)]
    );
    assert_eq!(
        fs::read_link(node.home(SKILL)).unwrap(),
        node.home("outside")
    );
    assert_eq!(node.read("outside"), "private");
    assert_eq!(beside(), with_new - 1);
}

/// Where the user has moved the settings of `OpenCode`.
const RENAMED: &str = ".config/opencode/opencode.json";

fn rename(node: &Node) {
    fs::rename(node.home(OPENCODE), node.home(RENAMED)).unwrap();
}

/// Stop `change` at every step of a Node with a Library, whose user gives a configuration file its
/// other name before the change or after the stop.
fn stop_with_another_name(change: fn(&Node) -> Result<LibraryReport>, is_before: bool) {
    for_every_step(|at| {
        let mut node = edited();
        node.replace(OPENCODE, "example.com/1", "example.com/mine");
        if is_before {
            rename(&node);
        }
        let reached = end_at(&mut node, at, End::Stopped);
        stop_quietly(|| drop(change(&node)));
        node.hook = None;
        if !reached.get() {
            assert!(at > 20, "a change has more steps");
            return false;
        }
        if !is_before {
            rename(&node);
        }
        let has_begun = node.state().join("pending-library.json").exists();
        let status = node.status();
        // The consent to overwrite the entry is for the file with its new name too.
        let items = states(&status);
        let is_left = items.iter().any(|(item, _)| item.contains("opencode"));
        assert!(!(has_begun && is_left), "{at}: {items:?}");
        let has_entry = node.read(RENAMED).contains("example.com");
        assert_eq!(has_entry, status.name.is_some(), "{at}: {status:?}");
        node.detach(FORCE);
        assert_eq!(node.read(RENAMED), OPENCODE_TEXT, "{at}");
        assert!(!node.home(OPENCODE).exists(), "{at}");
        true
    });
}

#[test]
fn a_stopped_update_follows_a_file_with_another_name() {
    for is_before in [true, false] {
        stop_with_another_name(|node| node.try_attach(&second(), FORCE), is_before);
    }
}

#[test]
fn a_stopped_detach_follows_a_file_with_another_name() {
    for is_before in [true, false] {
        stop_with_another_name(|node| node.with(|store| store.detach(FORCE)), is_before);
    }
}

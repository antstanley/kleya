//! Stops or fails a change of a project at each of its steps.

use super::{
    project::{one, two, Project, OPENCODE_IGNORE},
    *,
};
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

type Change = fn(&Project) -> Result<Used>;

fn end_at(project: &mut Project, at: usize, end: End) -> Rc<Cell<bool>> {
    let (count, reached) = (Cell::new(0), Rc::new(Cell::new(false)));
    let is_reached = Rc::clone(&reached);
    project.machine.node.hook = Some(Rc::new(move |_, _| {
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

fn prepared(is_used: bool) -> Project {
    let project = Project::new();
    project.write(OPENCODE_IGNORE, "a\n.gitignore");
    if is_used {
        project.install(&one());
    }
    project
}

/// End `change` at every step. Git sees no file then nor later, and the way back is known.
fn end_everywhere(change: Change, is_used: bool) {
    let first = prepared(false).snapshot();
    let ends = {
        let project = prepared(is_used);
        let before = project.snapshot();
        change(&project).unwrap();
        [before, project.snapshot()]
    };
    for end in [End::Stopped, End::Failed, End::FullDisk] {
        for_every_step(|at| {
            let mut project = prepared(is_used);
            let reached = end_at(&mut project, at, end);
            let _ = catch_unwind(AssertUnwindSafe(|| drop(change(&project))));
            project.machine.node.hook = None;
            if !reached.get() {
                assert!(at > 20, "a change has more steps");
                return false;
            }
            let context = format!("{end:?} at {at}");
            assert_eq!(project.git_status(), "", "{context}");
            assert_eq!(project.status().report.items, [], "{context}");
            let now = project.snapshot();
            assert!(ends.contains(&now), "{context}: {:?}", now.keys());
            let left = fs::read_dir(project.root.join(".git")).unwrap();
            let mut left = left.map(|entry| entry.unwrap().file_name());
            assert!(
                left.all(|name| !name.to_string_lossy().starts_with(".kleya")),
                "{context}"
            );
            project.try_remove(Options::default()).unwrap();
            assert_eq!(project.snapshot(), first, "{context}");
            let left = project.machine.home(".config/kleya/in-use");
            assert!(!left.exists(), "{context}");
            true
        });
    }
}

#[test]
fn a_first_use_in_a_project_can_end_anywhere() {
    end_everywhere(|project| project.try_use(&one(), Options::default()), false);
}

#[test]
fn an_update_of_a_project_can_end_anywhere() {
    end_everywhere(|project| project.try_use(&two(), Options::default()), true);
}

#[test]
fn a_removal_from_a_project_can_end_anywhere() {
    end_everywhere(|project| project.try_remove(Options::default()), true);
}

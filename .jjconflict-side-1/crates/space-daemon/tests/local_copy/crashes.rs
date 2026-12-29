//! A daemon that is killed at any step of a pass, of copying in, or of the end. The next one finds
//! a store that has lost nothing, and a disk on which nothing is missing that the store lacks.

use super::local_copy_support::{dev, disk_dir, git_in, open_store, Copy, Stored};
use space_core::local_copy::TreeState;
use space_nfs::{crash::steps_taken, crash::CRASH_AT_VAR, DiskTree, Staged};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

/// Directory of the copy, for the process that is to be killed.
const DIR_VAR: &str = "KLEYA_TEST_COPY_DIR";
const REPOSITORY: DiskTree = DiskTree::Repository;
/// Crashes that are tried side by side.
const AT_ONCE: usize = 4;

/// Run the test `name` of this program in `dir`, killed at `step`. Returns whether it got to its
/// end.
fn run_until(name: &str, dir: &Path, step: u64) -> bool {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored"])
        .env(DIR_VAR, dir)
        .env(CRASH_AT_VAR, step.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(
        status.success() || status.code().is_none(),
        "it failed at {step}"
    );
    status.success()
}

/// Do `check` with a copy of `from` that was killed at each step of the test `name`.
fn at_each_step(name: &str, from: &Path, check: impl Fn(&Path, u64) + Sync) {
    let check_every = |first: u64| {
        let mut step = first;
        loop {
            let dir = disk_dir();
            let copied = Command::new("cp")
                .args(["-a", "--"])
                .arg(from.join("."))
                .arg(dir.path())
                .status();
            assert!(copied.unwrap().success());
            // The record names the place where the copy was made.
            let record = dir.path().join("copy.json");
            let json = fs::read_to_string(&record).unwrap();
            let (was, is) = (from.display().to_string(), dir.path().display().to_string());
            fs::write(&record, json.replace(&was, &is)).unwrap();
            let is_done = run_until(name, dir.path(), step);
            check(dir.path(), step);
            if is_done {
                return step;
            }
            step += AT_ONCE as u64;
        }
    };
    let last = thread::scope(|scope| {
        let all: Vec<_> = (1..=AT_ONCE as u64)
            .map(|first| scope.spawn(move || check_every(first)))
            .collect();
        all.into_iter().map(|one| one.join().unwrap()).max()
    });
    assert!(last.unwrap() > 5, "{name} has only {last:?} steps");
}

fn killed_dir() -> std::path::PathBuf {
    std::env::var_os(DIR_VAR).unwrap().into()
}

fn stored(dir: &Path) -> (Copy, BTreeMap<String, Stored>) {
    let copy = Copy::open(dir, &[]);
    let stored = copy.stored(&dev());
    (copy, stored)
}

#[test]
#[ignore = "is started by another test, which kills it"]
fn killed_pass() {
    let mut copy = Copy::open(&killed_dir(), &[REPOSITORY, dev()]);
    copy.settled_pass();
    assert!(steps_taken() > 0);
}

/// Whatever step a pass gets to, each file is in the store in its old or its new version, and the
/// refs have their objects. The next pass finishes the work.
#[test]
fn a_pass_that_is_killed_at_any_step_loses_nothing() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    for (path, text) in [
        ("a", "old"),
        ("b", "b"),
        ("c/d", "d"),
        ("e", "e"),
        ("f/g", "g"),
    ] {
        copy.write(&format!("ws/dev/{path}"), text);
    }
    copy.git("ws/dev", &["add", "."]);
    copy.git("ws/dev", &["commit", "-qm", "one"]);
    copy.settled_pass();
    let root = copy.at("ws/dev");
    fs::write(root.join("a"), "new").unwrap();
    fs::rename(root.join("b"), root.join("moved")).unwrap();
    fs::remove_dir_all(root.join("c")).unwrap();
    fs::write(root.join("c"), "file").unwrap();
    fs::remove_file(root.join("e")).unwrap();
    copy.write("ws/dev/e/x", "x");
    copy.git("ws/dev", &["add", "-A"]);
    copy.git("ws/dev", &["commit", "-qm", "two"]);
    copy.git("ws/dev", &["branch", "-q", "other"]);
    copy.git("repo", &["repack", "-qad"]);
    let expected = copy.on_disk(&dev());
    drop(copy);

    at_each_step("crashes::killed_pass", dir.path(), |dir, step| {
        let (copy, stored) = stored(dir);
        let has = |path: &str, texts: &[&str]| {
            let file = stored.get(path);
            texts.iter().any(|text| file == Some(&Stored::text(text)))
        };
        assert!(has("a", &["old", "new"]), "{step}");
        assert!(has("b", &["b"]) || has("moved", &["b"]), "{step}");
        assert!(has("c/d", &["d"]) || has("c", &["file"]), "{step}");
        assert!(
            has("e", &["e"]) || stored.get("e") == Some(&Stored::Dir),
            "{step}"
        );
        assert!(has("f/g", &["g"]), "{step}");
        copy.check_stored_repository(&dir.join("export"));
        drop(copy);
        let mut copy = Copy::open(dir, &[REPOSITORY, dev()]);
        assert!(!copy.gate.may_flush(), "half a pass could be flushed");
        assert!(copy.on_disk(&dev()) == expected, "{step}");
        copy.settled_pass();
        copy.assert_same();
    });
}

#[test]
#[ignore = "is started by another test, which kills it"]
fn killed_end() {
    let mut copy = Copy::open(&killed_dir(), &[REPOSITORY, dev()]);
    // The files of this copy are not those that the first one has noted.
    copy.settled_pass();
    copy.write("ws/dev/new", "not stored");
    assert_eq!(copy.end(&dev()), [".kleya/ended/ws/dev/new"]);
}

/// Whatever step the end gets to, the store has all it had, and a file that it lacks is on the
/// disk.
#[test]
fn an_end_that_is_killed_at_any_step_loses_nothing() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a/b", "stored");
    copy.settled_pass();
    let before = copy.stored(&dev());
    drop(copy);
    at_each_step("crashes::killed_end", dir.path(), |dir, step| {
        let (copy, stored) = stored(dir);
        assert!(stored == before, "{step}");
        let places = ["ws/dev/new", ".kleya/ended/ws/dev/new"];
        let mut found = places
            .iter()
            .filter_map(|path| fs::read(copy.at(path)).ok());
        let is_placed = copy.state(&dev()) == Some(TreeState::Placed);
        let has_new = found.next().as_deref() == Some(b"not stored");
        assert!(has_new || is_placed, "{step}");
        // No pass takes the half that is left for deletions.
        if !is_placed {
            drop(copy);
            let mut copy = Copy::open(dir, &[REPOSITORY, dev()]);
            let refused = copy.try_pass(space_core::local_copy::PassPurpose::Awaited);
            assert!(refused.is_err(), "{step}");
        }
    });
}

#[test]
#[ignore = "is started by another test, which kills it"]
fn killed_placing() {
    let mut copy = Copy::open(&killed_dir(), &[REPOSITORY]);
    copy.place(&dev()).unwrap();
}

/// Whatever step copying in gets to, the path shows all of the workspace or nothing, and the store
/// has all of it.
#[test]
fn copying_in_that_is_killed_at_any_step_shows_no_part() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a/b", "1");
    copy.write("ws/dev/c", vec![1; 2_000_000]);
    copy.settled_pass();
    assert_eq!(copy.end(&dev()), [""; 0]);
    let before = copy.stored(&dev());
    drop(copy);
    at_each_step("crashes::killed_placing", dir.path(), |dir, step| {
        let (copy, stored) = stored(dir);
        assert!(stored == before, "{step}");
        let is_there = copy.at("ws/dev").exists();
        if is_there {
            assert!(copy.on_disk(&dev()) == before, "{step}");
        }
        match copy.state(&dev()) {
            Some(TreeState::Placed) => assert!(is_there, "{step}"),
            Some(TreeState::New) | None => {}
            other => panic!("{step}: {other:?}"),
        }
        let was_new = copy.state(&dev()) == Some(TreeState::New);
        drop(copy);
        open_store(dir);
        if was_new && !is_there {
            // What is left of it does not keep it from being copied in.
            let mut copy = Copy::open(dir, &[REPOSITORY]);
            copy.place(&dev()).unwrap();
            assert!(copy.on_disk(&dev()) == before, "{step}");
        }
    });
}

#[test]
#[ignore = "is started by another test, which kills it"]
fn killed_bringing() {
    Copy::open(&killed_dir(), &[REPOSITORY, dev()])
        .bring_objects()
        .unwrap();
}

/// Whatever step it gets to, Git finds each object whole or not at all, and a pack by its index
/// only once it is there. The next try brings the rest.
#[test]
fn objects_that_are_brought_when_the_daemon_is_killed_are_whole() {
    const OBJECT: &str = "repo/.git/objects/11/11111111111111111111111111111111111111";
    let pack = |end: &str| format!("repo/.git/objects/pack/pack-{}.{end}", "2".repeat(40));
    let objects = [
        (OBJECT.to_owned(), vec![1; 100]),
        (pack("idx"), vec![2; 1_000]),
        (pack("pack"), vec![3; 2_000_000]),
    ];
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.settled_pass();
    let added = copy.vfs.change_shared(|change| {
        for (path, content) in &objects {
            change.adopt(path, Staged::local(0o444, content.clone()))?;
        }
        Ok(Some(()))
    });
    added.unwrap();
    let edits = copy.vfs.store().edits().unwrap();
    drop(copy);
    at_each_step("crashes::killed_bringing", dir.path(), |dir, step| {
        let mut copy = Copy::open(dir, &[REPOSITORY, dev()]);
        for (path, content) in &objects {
            let there = fs::read(copy.at(path)).ok();
            assert!(there.is_none_or(|there| there == *content), "{step}");
        }
        assert!(
            !copy.at(&pack("idx")).exists() || copy.at(&pack("pack")).exists(),
            "{step}"
        );
        // A pass that comes first deletes none of them from the store.
        if step % 2 == 0 {
            copy.settled_pass();
        }
        copy.bring_objects().unwrap();
        for (path, content) in &objects {
            assert!(fs::read(copy.at(path)).unwrap() == *content, "{step}");
        }
        copy.settled_pass();
        copy.assert_same();
        assert_eq!(copy.vfs.objects_not_on_disk().unwrap().len(), 0);
        assert_eq!(copy.vfs.store().edits().unwrap(), edits, "{step}");
    });
}

#[test]
#[ignore = "is started by another test, which kills it"]
fn killed_passes() {
    let mut copy = Copy::open(&killed_dir(), &[REPOSITORY, dev()]);
    loop {
        copy.background();
    }
}

/// `git switch` replaces every file of the workspace, back and forth, beside passes that are killed
/// at any moment. The repository in the store is always whole, and no file is ever lost.
#[test]
fn passes_beside_a_branch_switch_that_are_killed_at_random_lose_nothing() {
    const FILES: usize = 300;
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    for branch in ["dev", "other"] {
        if branch == "other" {
            copy.git("ws/dev", &["switch", "-qc", branch]);
        }
        for i in 0..FILES {
            copy.write(&format!("ws/dev/d{}/f{i}", i % 20), format!("{branch} {i}"));
        }
        copy.git("ws/dev", &["add", "."]);
        copy.git("ws/dev", &["commit", "-qm", branch]);
    }
    copy.settled_pass();
    let worktree = copy.at("ws/dev");
    drop(copy);
    let is_done = Arc::new(AtomicBool::new(false));
    let program = thread::spawn({
        let is_done = Arc::clone(&is_done);
        move || {
            while !is_done.load(Ordering::SeqCst) {
                for branch in ["dev", "other"] {
                    let output = git_in(&worktree, &["switch", "-q", branch]);
                    assert!(output.status.success(), "{output:?}");
                }
            }
        }
    });
    let mut wait = 17;
    for round in 0..8 {
        let mut passes = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crashes::killed_passes", "--ignored"])
            .env(DIR_VAR, dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Any sequence that is spread over some passes will do.
        wait = wait * 31 % 1_009;
        thread::sleep(Duration::from_millis(100 + wait));
        assert!(passes.try_wait().unwrap().is_none(), "the passes failed");
        passes.kill().unwrap();
        passes.wait().unwrap();
        let (copy, stored) = stored(dir.path());
        for i in 0..FILES {
            // Git deletes a file before it writes the new one, and a pass can see it like this.
            if let Some(file) = stored.get(&format!("d{}/f{i}", i % 20)) {
                let is_whole = ["dev", "other"]
                    .iter()
                    .any(|branch| *file == Stored::text(&format!("{branch} {i}")))
                    || *file == Stored::text("");
                assert!(is_whole, "{round}: f{i} is {file:?}");
            }
        }
        copy.check_stored_repository(&dir.path().join(format!("export{round}")));
    }
    is_done.store(true, Ordering::SeqCst);
    program.join().unwrap();
    let mut copy = Copy::open(dir.path(), &[REPOSITORY, dev()]);
    copy.settled_pass();
    copy.assert_same();
}

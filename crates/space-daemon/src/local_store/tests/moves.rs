//! Moving a store: after a crash, a full disk or a cancellation at any step, exactly one whole
//! store counts, the edit is in it, and the repeated move completes.

use super::{
    places::{
        at_every_step_of, leave_earlier, leave_edit, marks_of, read_edit, run_with_setting, Lab,
        SETTING_VAR,
    },
    *,
};
use crate::lease_marks::LEASE_MARKS_FILE;
use kleya_ipc::store_place::has_store_in;
use space_core::model::{SpaceIpcResponse, StoreMoveState};
use space_nfs::crash::{writes_begun, FULL_AT_VAR};
use std::sync::atomic::{AtomicBool, Ordering};

/// Exit code of a child process whose move has failed.
const FAILED: i32 = 3;
/// Exit code of one that has ended before the write that was to fail.
const ENDED_EARLIER: i32 = 4;

/// Where a store is, and where it is moved to. `state` is the default place.
const WAYS: [(&str, &str); 3] = [("state", "usb"), ("usb", "state"), ("usb", "disk")];

/// What the child process does: move the store to the setting that it is given.
pub(super) fn move_child(dir: &StoreDir) {
    let setting = std::env::var_os(SETTING_VAR).map(PathBuf::from).unwrap();
    let progress = Progress::new("unknown".into());
    if dir.transfer(Some(&setting), &progress).is_err() {
        std::process::exit(FAILED);
    }
    let full_at = std::env::var(FULL_AT_VAR).ok();
    if full_at.is_some_and(|step| step.parse::<u64>().unwrap() > writes_begun()) {
        std::process::exit(ENDED_EARLIER);
    }
}

/// Leave a store with an edit and some extents at `from`.
fn leave_store_at(lab: &Lab, from: &str) {
    if from != "state" {
        lab.choose(from);
    }
    leave_edit(&lab.dir(), b"mine");
    let store = lab.at(from).join("alpha/store");
    for (name, bytes) in [("upper/1", 0), ("upper/2", 70_000)] {
        fs::write(store.join(name), vec![7; bytes]).unwrap();
    }
}

fn move_to(lab: &Lab, to: &str, progress: &Progress) -> Result<()> {
    lab.dir().transfer(Some(&lab.at(to)), progress)
}

fn progress() -> Progress {
    Progress::new("unknown".into())
}

/// Directories that have a store.
fn stores(lab: &Lab) -> Vec<&'static str> {
    let has_store = |name: &&str| has_store_in(&lab.at(name).join("alpha")).unwrap();
    ["state", "usb", "disk"]
        .into_iter()
        .filter(has_store)
        .collect()
}

/// The place that counts has a whole store with the edit.
fn assert_whole(lab: &Lab, when: &str) {
    assert!(lab.attach().unwrap().has_store, "{when}");
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine", "{when}");
}

/// Repeat the move, which has to complete and to leave nothing else.
fn assert_completes(lab: &Lab, (from, to): (&str, &str), when: &str) {
    let again = progress();
    move_to(lab, to, &again).unwrap();
    assert_eq!(stores(lab), [to], "{when}");
    assert_eq!(lab.location().leftover, None, "{when}");
    if from != "state" {
        assert!(!lab.at(from).join("alpha").exists(), "{when}");
    }
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine", "{when}");
}

fn answered(progress: &Progress) -> (StoreMoveState, String, u64, u64, Option<String>) {
    match progress.answer() {
        SpaceIpcResponse::StoreMove {
            state,
            store_dir,
            done_bytes,
            total_bytes,
            leftover,
            ..
        } => (state, store_dir, done_bytes, total_bytes, leftover),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_store_is_moved_with_everything_in_it() {
    use StoreMoveState::{Checking, Comparing, Copying, Deleting};
    for way in WAYS {
        let lab = Lab::new();
        leave_store_at(&lab, way.0);
        let place = |name: &str| lab.at(name).join("alpha");
        let mut before = content(&place(way.0).join("store"));
        before.retain(|path, _| !path.components().any(|part| part.as_os_str() == "cache"));
        let total: usize = before.values().map(Vec::len).sum();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let states = Arc::clone(&seen);
        let mut progress = progress();
        progress.on_state = Box::new(move |_, state| states.lock().unwrap().push(state));
        move_to(&lab, way.1, &progress).unwrap();
        let after = content(&place(way.1).join("store"));
        let relative = |found: BTreeMap<PathBuf, Vec<u8>>, name: &str| {
            let below = place(name).join("store");
            let short = |path: PathBuf| path.strip_prefix(&below).unwrap().to_owned();
            found
                .into_iter()
                .map(|(path, bytes)| (short(path), bytes))
                .collect::<BTreeMap<_, _>>()
        };
        let (after, before) = (relative(after, way.1), relative(before, way.0));
        assert!(after.keys().eq(before.keys()), "{:?}", after.keys());
        assert!(after == before, "{way:?}");
        assert_eq!(
            *seen.lock().unwrap(),
            [Checking, Copying, Comparing, Deleting]
        );
        let (_, store_dir, done, all, leftover) = answered(&progress);
        assert_eq!(Path::new(&store_dir), place(way.1));
        assert_eq!((done, all), (total as u64, total as u64));
        assert_eq!(leftover, None);
        assert_completes(&lab, way, "a second move");
    }
}

#[test]
fn a_crash_at_any_step_leaves_one_whole_store_that_counts() {
    for way in WAYS {
        let steps = at_every_step_of(
            "move",
            way.1,
            |lab| leave_store_at(lab, way.0),
            |lab, step| {
                let when = format!("{way:?}, after a crash at {step}");
                // By the record alone, before anything is tidied up.
                let current = lab.dir().place();
                assert!(has_store_in(&current).unwrap(), "{when}");
                if step % 2 == 0 {
                    assert_whole(lab, &when);
                }
                assert_completes(lab, way, &when);
            },
        );
        assert!(steps >= 18, "{way:?}: {steps} steps");
    }
}

#[test]
fn an_old_store_stays_while_the_new_place_is_missing() {
    for way in [WAYS[0], WAYS[2]] {
        let hits = AtomicBool::new(false);
        at_every_step_of(
            "move",
            way.1,
            |lab| leave_store_at(lab, way.0),
            |lab, step| {
                let location = lab.location();
                let new = lab.at(way.1).join("alpha");
                if lab.dir().place() != new || stores(lab).len() < 2 {
                    return;
                }
                assert!(location.leftover.is_some());
                hits.store(true, Ordering::SeqCst);
                fs::rename(lab.at(way.1), lab.at("away")).unwrap();
                let before = lab.listing();
                lab.dir().tidy().unwrap();
                assert!(lab.attach().is_err());
                assert_eq!(lab.listing(), before, "{way:?}, step {step}");
                // Given up, the old one counts again.
                assert!(!lab.dir().discard().unwrap());
                assert_eq!(lab.dir().place(), lab.at(way.0).join("alpha"));
                assert_whole(lab, "given up");
            },
        );
        assert!(hits.load(Ordering::SeqCst), "{way:?}");
    }
}

/// Edit the store at the default place as an older version does, which knows no record.
fn edit_as_earlier_version(lab: &Lab) {
    let record = lab.at("state/alpha").join(STORE_LOCATION_FILE);
    let aside = lab.at("aside");
    fs::rename(&record, &aside).unwrap();
    leave_edit(&lab.dir(), b"theirs");
    fs::rename(aside, record).unwrap();
}

#[test]
fn an_old_store_that_was_used_again_is_not_deleted() {
    for way in [WAYS[0], WAYS[1]] {
        let hits = AtomicBool::new(false);
        at_every_step_of(
            "move",
            way.1,
            |lab| leave_store_at(lab, way.0),
            |lab, step| {
                if stores(lab) != ["state", "usb"] || lab.dir().place() != lab.at("usb/alpha") {
                    return;
                }
                hits.store(true, Ordering::SeqCst);
                edit_as_earlier_version(lab);
                let before = lab.listing();
                let said = lab.attach().unwrap_err().to_string();
                assert!(said.contains("two local stores"), "{said}");
                assert!(move_to(lab, "state", &progress()).is_err());
                assert_eq!(lab.listing(), before, "{way:?}, step {step}");
                assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
                // The one that an older version has used has its edit too.
                let record = lab.at("state/alpha").join(STORE_LOCATION_FILE);
                fs::remove_file(record).unwrap();
                assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs");
            },
        );
        assert!(hits.load(Ordering::SeqCst), "{way:?}");
    }
}

#[test]
fn a_full_disk_at_any_write_keeps_a_whole_store() {
    for way in WAYS {
        let mut has_kept_both = false;
        for write in 1.. {
            let lab = Lab::new();
            leave_store_at(&lab, way.0);
            let ended = run_with_setting("move", &lab, way.1, (FULL_AT_VAR, write)).code();
            if ended == Some(ENDED_EARLIER) {
                assert!(write > 8 && has_kept_both, "{way:?}: {write} writes");
                break;
            }
            let when = format!("{way:?}, write {write}: {ended:?}");
            if ended == Some(FAILED) {
                // Both are there only if the record of the new place could not be written.
                assert_eq!(lab.dir().place(), lab.at(way.0).join("alpha"), "{when}");
                has_kept_both |= stores(&lab).len() == 2;
            } else {
                // Only the old store could not be deleted.
                assert_eq!(ended, Some(0), "{when}");
                assert_eq!(lab.dir().place(), lab.at(way.1).join("alpha"));
            }
            assert_whole(&lab, &when);
            assert_completes(&lab, way, &when);
        }
    }
}

/// Do `change` once the move gets to `state`.
fn at_state(state: StoreMoveState, change: impl Fn(&Progress) + Send + Sync + 'static) -> Progress {
    let mut progress = progress();
    progress.on_state = Box::new(move |progress, now| {
        if now == state {
            change(progress);
        }
    });
    progress
}

#[test]
fn a_damaged_copy_is_noticed_and_deleted() {
    for file in ["meta.redb", "upper/2"] {
        let lab = Lab::new();
        leave_store_at(&lab, "state");
        let before = content(&lab.at("state/alpha/store"));
        let copy = lab.at("usb/alpha/store").join(file);
        let damaging = at_state(StoreMoveState::Comparing, move |_| {
            let mut bytes = fs::read(&copy).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(&copy, bytes).unwrap();
        });
        let said = move_to(&lab, "usb", &damaging).unwrap_err().to_string();
        assert!(
            said.contains(file) && said.contains("not the same"),
            "{said}"
        );
        assert_eq!(content(&lab.at("state/alpha/store")), before);
        assert!(!lab.at("usb/alpha").exists());
        assert_completes(&lab, WAYS[0], file);
    }
}

#[test]
fn a_move_that_is_stopped_leaves_no_copy() {
    use StoreMoveState::{Checking, Comparing, Copying, Deleting};
    for way in WAYS {
        for state in [Checking, Copying, Comparing] {
            let lab = Lab::new();
            leave_store_at(&lab, way.0);
            let before = content(&lab.at(way.0).join("alpha/store"));
            let stopping = at_state(state, |progress| progress.stop(Stop::Cancelled));
            assert!(move_to(&lab, way.1, &stopping).is_err());
            assert_eq!(stopping.stopped_by(), Some(Stop::Cancelled));
            assert_eq!(content(&lab.at(way.0).join("alpha/store")), before);
            assert_eq!(stores(&lab), [way.0], "{state:?}");
            assert_eq!(lab.location().leftover, None, "{state:?}");
            assert_completes(&lab, way, "cancelled");
        }
        // The new place counts already.
        let lab = Lab::new();
        leave_store_at(&lab, way.0);
        let late = at_state(Deleting, |progress| progress.stop(Stop::Cancelled));
        move_to(&lab, way.1, &late).unwrap();
        assert_eq!(late.stopped_by(), None);
        assert_completes(&lab, way, "too late");
    }
    // A daemon that ends does not wait for the deletion of the copy.
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let ending = at_state(Comparing, |progress| progress.stop(Stop::Ending));
    assert!(move_to(&lab, "usb", &ending).is_err());
    assert!(lab.at("usb/alpha/place.json").exists() && lab.dir().has_leftover());
    assert_whole(&lab, "the next start");
    assert!(!lab.at("usb/alpha").exists());
}

/// The record is replaced, but nobody can tell whether a power failure would undo that.
#[test]
fn a_switch_that_cannot_be_synced_deletes_nothing() {
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let own = lab.at("state/alpha");
    let allow = |mode| fs::set_permissions(&own, Permissions::from_mode(mode)).unwrap();
    let hidden = own.clone();
    // A directory that cannot be read cannot be opened for a sync either.
    let failing = at_state(StoreMoveState::Comparing, move |_| {
        fs::set_permissions(&hidden, Permissions::from_mode(0o300)).unwrap();
    });
    let said = move_to(&lab, "usb", &failing).unwrap_err().to_string();
    for part in [
        "Both stores",
        "/state/alpha/store'",
        "/usb/alpha'",
        "Repeat",
    ] {
        assert!(said.contains(part), "no '{part}' in: {said}");
    }
    assert_eq!(stores(&lab), ["state", "usb"]);
    // Whoever would open the store replaces the record first, and opens nothing if that fails.
    assert!(lab.attach().is_err());
    assert_eq!(stores(&lab), ["state", "usb"]);
    allow(0o700);
    assert_whole(&lab, "synced again");
    assert_completes(&lab, WAYS[0], "synced again");
}

#[test]
fn a_move_to_an_unsuitable_place_changes_nothing() {
    let lab = Lab::new();
    leave_store_at(&lab, "usb");
    fs::write(lab.at("file"), "").unwrap();
    fs::create_dir_all(lab.at("full/alpha")).unwrap();
    fs::write(lab.at("full/alpha/notes"), "").unwrap();
    let foreign = ChosenPlace {
        path: text_of(&lab.at("foreign/alpha")).unwrap(),
        place_id: new_place_id().unwrap(),
    };
    fs::create_dir(lab.at("foreign")).unwrap();
    make_place(&foreign).unwrap();
    for (name, why) in [
        ("none", "does not exist"),
        ("file", "not a directory"),
        ("full", "notes"),
        ("foreign", "place.json"),
        ("state/alpha", "state directory"),
    ] {
        let before = lab.listing();
        let err = move_to(&lab, name, &progress()).unwrap_err();
        assert!(matches!(err, SpaceError::Validation { .. }), "{err}");
        assert!(err.to_string().contains(why), "{name}: {err}");
        assert_eq!(lab.listing(), before, "{name}");
    }
    assert_whole(&lab, "refused");
}

#[test]
fn without_a_store_only_the_place_is_recorded() {
    let lab = Lab::new();
    let chosen = progress();
    move_to(&lab, "usb", &chosen).unwrap();
    let (_, store_dir, _, total, _) = answered(&chosen);
    assert_eq!(Path::new(&store_dir), lab.at("usb/alpha"));
    assert_eq!(total, 0);
    assert_eq!(stores(&lab), [""; 0]);
    leave_edit(&lab.dir(), b"mine");
    assert_eq!(stores(&lab), ["usb"]);
}

/// A clean unmount by an earlier version leaves its lock and its marks.
#[test]
fn what_an_earlier_version_has_left_makes_way() {
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let place = lab.at("usb/alpha");
    leave_earlier(&place, b"theirs");
    fs::remove_dir_all(place.join("store")).unwrap();
    fs::write(place.join(LEASE_MARKS_FILE), marks_of(ID, 7, 'a')).unwrap();

    // An older daemon still uses it.
    let lock = crate::run::lock_in(&place).unwrap();
    let said = move_to(&lab, "usb", &progress()).unwrap_err().to_string();
    assert!(said.contains("earlier version still uses"), "{said}");
    drop(lock);

    // Data of another Space is not mixed with this one's.
    fs::write(place.join(LEASE_MARKS_FILE), marks_of(OTHER_ID, 7, 'a')).unwrap();
    let marks = lab.at("state/alpha").join(LEASE_MARKS_FILE);
    fs::write(&marks, marks_of(ID, 5, 'b')).unwrap();
    let said = move_to(&lab, "usb", &progress()).unwrap_err().to_string();
    assert!(said.contains("another Space"), "{said}");

    fs::write(place.join(LEASE_MARKS_FILE), marks_of(ID, 7, 'a')).unwrap();
    assert_completes(&lab, WAYS[0], "with marks");
    assert!(!place.join(LOCK_FILE).exists() && !place.join(LEASE_MARKS_FILE).exists());
    let marks = fs::read_to_string(marks).unwrap();
    assert!(marks.contains("\"epoch\":7") && marks.contains("\"epoch\":5"));
}

/// One entry has room for one old place, so the path of another one is told.
#[test]
fn an_old_store_that_cannot_be_reached_is_named() {
    let lab = Lab::new();
    leave_store_at(&lab, "usb");
    let away = lab.at("away");
    let (usb, gone) = (lab.at("usb"), away.clone());
    let vanishing = at_state(StoreMoveState::Deleting, move |_| {
        fs::rename(&usb, &gone).unwrap();
    });
    move_to(&lab, "disk", &vanishing).unwrap();
    let old = lab.at("usb/alpha").display().to_string();
    assert_eq!(answered(&vanishing).4, Some(old.clone()));
    assert!(lab.dir().has_leftover());

    // A move that needs the entry goes on, and names the path as well.
    let next = progress();
    move_to(&lab, "state", &next).unwrap();
    assert_eq!(answered(&next).4, Some(old));
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
    assert!(!lab.dir().has_leftover());
    assert!(has_store_in(&away.join("alpha")).unwrap());
}

/// A store that was taken over from an earlier version, with the lock of that version, and an
/// empty directory to move it to.
fn with_taken_over_store() -> Lab {
    let lab = Lab::new();
    leave_earlier(&lab.at("usb/alpha"), b"mine");
    assert!(lab.wish(Some("usb")).unwrap().taken_over);
    lab
}

#[test]
fn a_store_that_an_older_daemon_uses_is_not_moved() {
    let lab = with_taken_over_store();
    let lock = crate::run::lock_in(&lab.at("usb/alpha")).unwrap();
    let before = lab.listing();
    let said = move_to(&lab, "disk", &progress()).unwrap_err().to_string();
    assert!(said.contains("earlier version still uses"), "{said}");
    assert_eq!(lab.listing(), before);
    drop(lock);

    // Nor can one begin to use it while it is copied.
    let place = lab.at("usb/alpha");
    let looking = at_state(StoreMoveState::Comparing, move |_| {
        assert!(crate::run::lock_in(&place).is_err());
    });
    move_to(&lab, "disk", &looking).unwrap();
    assert_completes(&lab, WAYS[2], "unused again");
}

#[test]
fn a_store_that_an_older_daemon_begins_to_use_meanwhile_stays() {
    let lab = Lab::new();
    leave_store_at(&lab, "usb");
    let place = lab.at("usb/alpha");
    let used = at_state(StoreMoveState::Comparing, move |_| {
        drop(crate::run::lock_in(&place).unwrap());
    });
    let said = move_to(&lab, "disk", &used).unwrap_err().to_string();
    assert!(
        said.contains("has used") && said.contains("/usb/alpha'"),
        "{said}"
    );
    assert_eq!(stores(&lab), ["usb"]);
    assert_whole(&lab, "used meanwhile");
    assert_completes(&lab, WAYS[2], "used meanwhile");
}

/// The daemon has settled on the place before, for example for a mount that then failed.
#[test]
fn a_daemon_deletes_an_old_store_whose_lock_it_holds() {
    let lab = with_taken_over_store();
    let dir = lab.dir();
    let usb = lab.at("usb");
    let setting = Setting::Is(Some(usb.as_path()));
    dir.settle(Wish {
        setting,
        is_open: false,
    })
    .unwrap();
    assert!(crate::run::lock_in(&lab.at("usb/alpha")).is_err());
    let progress = progress();
    dir.transfer(Some(&lab.at("disk")), &progress).unwrap();
    assert_eq!(answered(&progress).4, None);
    assert_eq!(lab.location().leftover, None);
    assert!(!lab.at("usb/alpha").exists());
    assert_whole(&lab, "moved");
}

/// The default place also has the lease marks and the record that names the new one.
#[test]
fn only_the_store_is_named_for_deletion_at_the_default_place() {
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let upper = lab.at("state/alpha/store/upper");
    let locked = upper.clone();
    let failing = at_state(StoreMoveState::Deleting, move |_| {
        fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
    });
    move_to(&lab, "usb", &failing).unwrap();
    let old = lab.at("state/alpha/store").display().to_string();
    assert_eq!(answered(&failing).4, Some(old));
    fs::set_permissions(&upper, Permissions::from_mode(0o700)).unwrap();
    assert_completes(&lab, WAYS[0], "deleted later");
}

#[test]
fn a_store_that_grows_while_it_is_copied_stays() {
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let file = lab.at("state/alpha/store/upper/2");
    let growing = at_state(StoreMoveState::Copying, move |_| {
        fs::write(&file, vec![7; 9_000_000]).unwrap();
    });
    let said = move_to(&lab, "usb", &growing).unwrap_err().to_string();
    assert!(said.contains("changes while it is copied"), "{said}");
    assert_eq!(stores(&lab), ["state"]);
    assert!(!lab.at("usb/alpha").exists());
    assert_whole(&lab, "grown");
}

/// An older daemon could have begun it after the place was looked at.
#[test]
fn a_store_that_appears_at_the_new_place_is_not_deleted() {
    let lab = Lab::new();
    leave_store_at(&lab, "state");
    let place = lab.at("usb/alpha");
    leave_earlier(&place, b"theirs");
    let before = lab.listing();
    let said = lab.dir().clear_earlier(&place).unwrap_err().to_string();
    assert!(said.contains("changes while it is looked at"), "{said}");
    assert_eq!(lab.listing(), before);
}

/// Its old place has a lock, so the daemon that goes on compares the stores before it deletes.
#[test]
fn a_crash_while_a_taken_over_store_is_moved_leaves_one_whole_store() {
    let prepare = |lab: &Lab| {
        leave_earlier(&lab.at("usb/alpha"), b"mine");
        assert!(lab.wish(Some("usb")).unwrap().taken_over);
    };
    let steps = at_every_step_of("move", "disk", prepare, |lab, step| {
        let when = format!("after a crash at {step}");
        assert_whole(lab, &when);
        assert_completes(lab, WAYS[2], &when);
    });
    assert!(steps >= 15, "{steps} steps");
}

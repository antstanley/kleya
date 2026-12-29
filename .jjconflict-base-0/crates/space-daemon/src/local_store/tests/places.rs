//! Which place counts, for every combination of the setting, the record and the stores, and after
//! a crash at every step of a change.

use super::*;
use crate::{
    access::{ACCESS_FILE, ACCESS_OTHER_FILE},
    lease_marks::LEASE_MARKS_FILE,
};
use kleya_ipc::store_place::read_marker;
use std::os::unix::fs::symlink;

/// Names the directory that a child process gets as the setting.
pub(super) const SETTING_VAR: &str = "KLEYA_TEST_STORE_SETTING";

/// Two directories for stores beside the state directory, on a volume that suits a store.
pub(super) struct Lab {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Lab {
    pub(super) fn new() -> Self {
        // Not in `/tmp`, which is a `tmpfs` on many hosts. The tests themselves are on a disk.
        let beside = std::env::current_exe().unwrap();
        let tmp = tempfile::tempdir_in(beside.parent().unwrap()).unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        for dir in ["state/alpha", "usb", "disk"] {
            private(&root.join(dir));
        }
        Self { _tmp: tmp, root }
    }

    pub(super) fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    pub(super) fn dir(&self) -> StoreDir {
        dir_in(&self.state())
    }

    pub(super) fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    pub(super) fn wish(&self, setting: Option<&str>) -> Result<Settled> {
        let dir = setting.map(|name| self.at(name));
        let setting = Setting::Is(dir.as_deref());
        self.dir().settle(Wish {
            setting,
            is_open: false,
        })
    }

    pub(super) fn attach(&self) -> Result<Settled> {
        let (setting, is_open) = (Setting::Unknown, false);
        self.dir().settle(Wish { setting, is_open })
    }

    /// Settle on a chosen place without a store.
    pub(super) fn choose(&self, name: &str) {
        let settled = self.wish(Some(name)).unwrap();
        assert!(settled.agrees() && !settled.has_store);
        assert_eq!(settled.place, self.at(name).join("alpha"));
    }

    pub(super) fn location(&self) -> StoreLocation {
        self.dir().location().unwrap().unwrap()
    }

    pub(super) fn listing(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        content(&self.root)
    }

    /// Assert that `wish` is refused with every one of `parts`, and that nothing has changed.
    pub(super) fn assert_refused(&self, wish: impl Fn() -> Result<Settled>, parts: &[&str]) {
        let before = self.listing();
        let said = wish().unwrap_err();
        assert!(matches!(said, SpaceError::Validation { .. }), "{said}");
        let said = said.to_string();
        for part in parts {
            assert!(said.contains(part), "no '{part}' in: {said}");
        }
        assert_eq!(self.listing(), before, "{said}");
    }
}

pub(super) fn private(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
}

/// Leave a store with an edit where the record says.
pub(super) fn leave_edit(dir: &StoreDir, value: &[u8]) {
    let local = open(dir).local;
    use_store(&local);
    edit(&local, value);
    local.seal().unwrap();
}

pub(super) fn read_edit(dir: &StoreDir) -> Option<Vec<u8>> {
    let opened = open(dir);
    assert!(!opened.is_new);
    opened.local.store().get_meta("edit").unwrap()
}

/// Leave a store at the place `place`, as an earlier version does it: without a record.
pub(super) fn leave_earlier(place: &Path, value: &[u8]) {
    let earlier = tempfile::tempdir_in(place.parent().unwrap()).unwrap();
    leave_edit(&dir_in(earlier.path()), value);
    let made = earlier.path().join("alpha");
    fs::remove_file(made.join(STORE_LOCATION_FILE)).unwrap();
    private(place);
    for entry in fs::read_dir(made).unwrap() {
        let entry = entry.unwrap();
        fs::rename(entry.path(), place.join(entry.file_name())).unwrap();
    }
    fs::write(place.join(LOCK_FILE), "").unwrap();
}

pub(super) fn marks_of(id: SpaceId, epoch: u64, name: char) -> String {
    let mark = serde_json::json!({
        "epoch": epoch, "updated_at": 1, "root_snapshot": "0".repeat(64),
    });
    let mac = name.to_string().repeat(64);
    serde_json::json!({"version": 1, "space_id": id, "marks": {mac: mark}}).to_string()
}

#[test]
fn without_a_setting_the_default_place_counts_and_is_recorded() {
    for wish in [|lab: &Lab| lab.wish(None), Lab::attach] {
        let lab = Lab::new();
        let settled = wish(&lab).unwrap();
        assert!(settled.agrees() && !settled.has_store && !settled.was_recorded);
        assert_eq!(settled.place, lab.at("state/alpha"));
        assert!(settled.volume.is_some());
        assert_eq!(lab.location(), StoreLocation::new(StorePlace::DEFAULT));
        assert!(wish(&lab).unwrap().was_recorded);
        // The state directory as a setting means the same.
        assert!(lab.wish(Some("state")).unwrap().agrees());
    }
}

#[test]
fn row_1_a_record_that_cannot_be_read_stops_everything() {
    let lab = Lab::new();
    fs::write(lab.at("state/alpha").join(STORE_LOCATION_FILE), "{").unwrap();
    for wish in [None, Some("usb"), Some("state")] {
        lab.assert_refused(|| lab.wish(wish), &[STORE_LOCATION_FILE]);
    }
    lab.assert_refused(|| lab.attach(), &[STORE_LOCATION_FILE]);
    assert!(lab.dir().discard().is_err() && lab.dir().has_store());
}

#[test]
fn row_2_a_disk_under_another_path_is_found() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    fs::rename(lab.at("usb/alpha"), lab.at("disk/alpha")).unwrap();
    let place = lab.at("usb/alpha").display().to_string();
    lab.assert_refused(|| lab.wish(Some("usb")), &[&place, "not there"]);
    let settled = lab.wish(Some("disk")).unwrap();
    assert!(settled.agrees() && settled.has_store);
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
    assert!(lab.attach().unwrap().agrees());
}

#[test]
fn row_3_a_missing_place_is_never_replaced() {
    type Change = fn(&Lab);
    let changes: [(&str, Change); 5] = [
        ("no volume", |lab| {
            fs::rename(lab.at("usb"), lab.at("away")).unwrap();
        }),
        ("an empty mountpoint", |lab| {
            fs::rename(lab.at("usb"), lab.at("away")).unwrap();
            private(&lab.at("usb"));
        }),
        ("another marker", |lab| {
            let place_id = new_place_id().unwrap();
            let path = text_of(&lab.at("usb/alpha")).unwrap();
            write_marker(&ChosenPlace { path, place_id }).unwrap();
        }),
        ("a symbolic link", |lab| {
            fs::rename(lab.at("usb"), lab.at("away")).unwrap();
            symlink(lab.at("away"), lab.at("usb")).unwrap();
        }),
        ("a mode for others", |lab| {
            fs::set_permissions(lab.at("usb/alpha"), Permissions::from_mode(0o750)).unwrap();
        }),
    ];
    for (what, change) in changes {
        for has_store in [true, false] {
            let lab = Lab::new();
            lab.choose("usb");
            if has_store {
                leave_edit(&lab.dir(), b"mine");
            }
            change(&lab);
            let parts = ["/usb/alpha", "Nothing was changed", "--discard"];
            for wish in [None, Some("usb"), Some("disk"), Some("none")] {
                if what == "a symbolic link" && wish == Some("usb") {
                    // The setting still leads to the directory, so it has another path now.
                    continue;
                }
                lab.assert_refused(|| lab.wish(wish), &parts);
            }
            lab.assert_refused(|| lab.attach(), &parts);
            assert!(lab.dir().has_store(), "{what}: it may have one");
            assert!(lab.dir().record().is_err() && lab.dir().delete().is_err());
            assert!(lab.dir().open(ID, &keys(7), CACHE_BYTES).is_err(), "{what}");
        }
    }
}

#[test]
fn rows_4_and_5_a_store_at_the_default_place_is_never_overlooked() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    leave_earlier(&lab.at("state/alpha"), b"theirs");
    let parts = [
        "/usb/alpha",
        "/state/alpha",
        "store.other",
        "Neither was changed",
    ];
    for wish in [None, Some("usb"), Some("disk")] {
        lab.assert_refused(|| lab.wish(wish), &parts);
    }
    lab.assert_refused(|| lab.attach(), &parts);
    let before = lab.listing();
    assert!(lab.dir().discard().is_err(), "nobody has said which one");
    assert_eq!(lab.listing(), before);

    // Without a store at the chosen place, the other one counts again.
    lab_without_chosen_store(&lab);
    let settled = lab.wish(Some("usb")).unwrap();
    assert!(!settled.agrees() && settled.has_store);
    assert_eq!(settled.place, lab.at("state/alpha"));
    assert_eq!(settled.configured, lab.at("usb/alpha"));
    assert!(!lab.at("usb/alpha").exists() && lab.at("usb").exists());
    assert_eq!(lab.location(), StoreLocation::new(StorePlace::DEFAULT));
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs");
}

fn lab_without_chosen_store(lab: &Lab) {
    delete_store_in(&lab.at("usb/alpha")).unwrap();
}

#[test]
fn rows_8_and_10_a_difference_changes_nothing() {
    let lab = Lab::new();
    lab.wish(None).unwrap();
    leave_edit(&lab.dir(), b"mine");
    private(&lab.at("disk/alpha"));
    fs::write(lab.at("disk/alpha/other"), "").unwrap();
    let before = lab.listing();
    // One that suits, one with files of somebody, one that is not there, a file.
    for name in ["usb", "disk", "none", "disk/alpha/other"] {
        let settled = lab.wish(Some(name)).unwrap();
        assert!(!settled.agrees() && settled.has_store, "{name}");
        assert_eq!(settled.place, lab.at("state/alpha"));
        assert_eq!(settled.configured, lab.at(name).join("alpha"));
        assert_eq!(settled.volume, None);
    }
    assert!(lab.wish(None).unwrap().agrees() && lab.attach().unwrap().agrees());
    assert_eq!(lab.listing(), before);
}

#[test]
fn while_the_store_is_open_only_a_difference_is_reported() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    leave_earlier(&lab.at("state/alpha"), b"theirs");
    leave_earlier(&lab.at("disk/alpha"), b"others");
    let before = lab.listing();
    let open_wish = |name: &str| {
        let dir = lab.at(name);
        let setting = Setting::Is(Some(dir.as_path()));
        lab.dir().settle(Wish {
            setting,
            is_open: true,
        })
    };
    assert!(open_wish("usb").unwrap().agrees());
    for other in ["disk", "state", "none"] {
        assert!(!open_wish(other).unwrap().agrees(), "{other}");
    }
    assert_eq!(lab.listing(), before);
    fs::rename(lab.at("usb"), lab.at("away")).unwrap();
    assert!(open_wish("away").is_err() && open_wish("usb").is_err());
}

#[test]
fn row_9_two_stores_are_refused() {
    let lab = Lab::new();
    lab.wish(None).unwrap();
    leave_edit(&lab.dir(), b"mine");
    leave_earlier(&lab.at("usb/alpha"), b"theirs");
    let state = lab.state().display().to_string();
    lab.assert_refused(
        || lab.wish(Some("usb")),
        &["/usb/alpha", &state, "alpha.store_dir"],
    );
    // Without a setting, only the recorded one counts.
    assert!(lab.attach().unwrap().agrees());

    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    let copied = Command::new("cp")
        .arg("-Rp")
        .args([lab.at("usb/alpha"), lab.at("disk/alpha")])
        .status();
    assert!(copied.unwrap().success());
    lab.assert_refused(
        || lab.wish(Some("disk")),
        &["a copy of the other", "alpha.other"],
    );
    // The way that the message gives.
    fs::rename(lab.at("usb/alpha"), lab.at("usb/alpha.other")).unwrap();
    assert!(lab.wish(Some("disk")).unwrap().agrees());
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
}

#[test]
fn row_12_an_unsuitable_place_is_refused() {
    let lab = Lab::new();
    lab.wish(None).unwrap();
    private(&lab.at("disk/alpha"));
    fs::write(lab.at("disk/alpha/other"), "").unwrap();
    fs::write(lab.at("file"), "").unwrap();
    private(&lab.at("state/beta"));
    lab.assert_refused(|| lab.wish(Some("disk")), &["not empty", "'other'"]);
    lab.assert_refused(|| lab.wish(Some("none")), &["does not exist", "/none'"]);
    lab.assert_refused(|| lab.wish(Some("file")), &["not a directory"]);
    lab.assert_refused(|| lab.wish(Some("state/beta")), &["state directory"]);
    #[cfg(target_os = "linux")]
    {
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        let said = shm.path().display().to_string();
        lab.assert_refused(|| lab.wish(Some(&said)), &["tmpfs", "ext4 or xfs"]);
        assert_eq!(fs::read_dir(shm.path()).unwrap().count(), 0);
    }

    // The place of another host on the same disk.
    let other = Lab::new();
    let dir = lab.at("usb");
    let setting = Setting::Is(Some(dir.as_path()));
    other
        .dir()
        .settle(Wish {
            setting,
            is_open: false,
        })
        .unwrap();
    lab.assert_refused(
        || lab.wish(Some("usb")),
        &["another computer", STORE_PLACE_FILE],
    );
    fs::remove_file(lab.at("usb/alpha").join(STORE_PLACE_FILE)).unwrap();
    lab.choose("usb");
}

#[test]
fn a_place_has_a_path_of_bounded_length() {
    use kleya_core::limits::STORE_PATH_BYTES_MAX;
    let lab = Lab::new();
    lab.wish(None).unwrap();
    for (bytes, fits) in [
        (STORE_PATH_BYTES_MAX - 1, true),
        (STORE_PATH_BYTES_MAX, true),
        (STORE_PATH_BYTES_MAX + 1, false),
    ] {
        let mut dir = lab.at("usb");
        let mut left = bytes - dir.as_os_str().len() - "/alpha".len();
        while left > 0 {
            // A single character after a slash is the least that can be added.
            let part = if left > 202 { 200 } else { left - 1 };
            dir.push("d".repeat(part));
            left -= part + 1;
        }
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(dir.join("alpha").as_os_str().len(), bytes);
        let settled = lab.wish(dir.to_str());
        assert_eq!(settled.is_ok(), fits, "{bytes}");
    }
}

#[test]
fn row_13_an_empty_place_is_used_at_once() {
    let lab = Lab::new();
    // The state directory, twice another one, and back.
    for (name, before) in [("usb", None), ("disk", Some("usb")), ("usb", Some("disk"))] {
        lab.choose(name);
        assert_eq!(lab.location().leftover, None);
        let marker = read_marker(&lab.at(name).join("alpha")).unwrap().unwrap();
        let StorePlace::Chosen(place) = lab.location().current else {
            panic!("the default place counts");
        };
        assert_eq!(marker.place_id, place.place_id);
        if let Some(before) = before {
            assert!(!lab.at(before).join("alpha").exists() && lab.at(before).exists());
        }
        // Whether or not a store was there, and was deleted by an unmount.
        leave_edit(&lab.dir(), b"mine");
        assert!(lab.at(name).join("alpha/store/store.json").exists());
        assert!(!lab.at("state/alpha/store").exists());
        lab.dir().delete().unwrap();
        assert!(lab.at(name).join("alpha").join(STORE_PLACE_FILE).exists());
    }
    assert!(lab.wish(None).unwrap().agrees());
    assert!(!lab.at("usb/alpha").exists());
    assert_eq!(lab.location(), StoreLocation::new(StorePlace::DEFAULT));

    // An empty directory of the right name, also with what a crash has left of a marker.
    fs::create_dir(lab.at("usb/alpha")).unwrap();
    fs::write(lab.at("usb/alpha/place.json.tmp"), "{").unwrap();
    lab.choose("usb");
}

#[test]
fn row_11_a_store_of_an_earlier_version_is_taken_over() {
    let lab = Lab::new();
    let (own, theirs) = (lab.at("state/alpha"), lab.at("usb/alpha"));
    leave_earlier(&theirs, b"theirs");
    fs::write(own.join(LEASE_MARKS_FILE), marks_of(ID, 5, 'a')).unwrap();
    fs::write(theirs.join(LEASE_MARKS_FILE), marks_of(ID, 7, 'a')).unwrap();
    fs::write(own.join(ACCESS_FILE), "own").unwrap();
    fs::write(theirs.join(ACCESS_FILE), "theirs").unwrap();
    let dir = lab.dir();
    let usb = lab.at("usb");
    let setting = Setting::Is(Some(usb.as_path()));
    let settled = dir
        .settle(Wish {
            setting,
            is_open: false,
        })
        .unwrap();
    assert!(settled.agrees() && settled.taken_over && settled.has_store);
    assert!(fs::read_to_string(own.join(LEASE_MARKS_FILE))
        .unwrap()
        .contains("\"epoch\":7"));
    assert_eq!(fs::read_to_string(own.join(ACCESS_FILE)).unwrap(), "own");
    assert_eq!(
        fs::read_to_string(own.join(ACCESS_OTHER_FILE)).unwrap(),
        "theirs"
    );
    assert!(!theirs.join(LEASE_MARKS_FILE).exists() && !theirs.join(ACCESS_FILE).exists());
    assert_eq!(read_edit(&dir).unwrap(), b"theirs");
    // An older daemon cannot use the place while this one runs.
    assert!(crate::run::lock_in(&theirs).is_err());

    // Marks that somebody puts there later are never read.
    fs::write(theirs.join(LEASE_MARKS_FILE), marks_of(ID, 9, 'a')).unwrap();
    assert!(
        !dir.settle(Wish {
            setting,
            is_open: false
        })
        .unwrap()
        .taken_over
    );
    assert!(fs::read_to_string(own.join(LEASE_MARKS_FILE))
        .unwrap()
        .contains("\"epoch\":7"));
}

#[test]
fn a_takeover_that_does_not_fit_changes_nothing() {
    let lab = Lab::new();
    lab.wish(None).unwrap();
    let (own, theirs) = (lab.at("state/alpha"), lab.at("usb/alpha"));
    leave_earlier(&theirs, b"theirs");
    fs::write(own.join(LEASE_MARKS_FILE), marks_of(OTHER_ID, 5, 'a')).unwrap();
    lab.assert_refused(|| lab.wish(Some("usb")), &["another Space", "/usb/alpha"]);
    fs::remove_file(own.join(LEASE_MARKS_FILE)).unwrap();

    let running = crate::run::lock_in(&theirs).unwrap();
    lab.assert_refused(|| lab.wish(Some("usb")), &["daemon stop alpha"]);
    drop(running);
    fs::write(theirs.join("notes"), "").unwrap();
    lab.assert_refused(|| lab.wish(Some("usb")), &["'notes'"]);
    fs::remove_file(theirs.join("notes")).unwrap();
    assert!(lab.wish(Some("usb")).unwrap().taken_over);
}

#[test]
fn marks_of_two_places_are_joined() {
    let lab = Lab::new();
    let (own, other) = (lab.at("own"), lab.at("other"));
    for (ours, theirs, epochs) in [
        ((5, 'a'), (3, 'a'), vec![5]),
        ((3, 'a'), (5, 'a'), vec![5]),
        ((3, 'a'), (5, 'b'), vec![3, 5]),
    ] {
        fs::write(&own, marks_of(ID, ours.0, ours.1)).unwrap();
        fs::write(&other, marks_of(ID, theirs.0, theirs.1)).unwrap();
        crate::lease_marks::merge_marks(&own, &other).unwrap();
        let read: serde_json::Value = serde_json::from_slice(&fs::read(&own).unwrap()).unwrap();
        let marks = read["marks"].as_object().unwrap().values();
        let found: Vec<u64> = marks.map(|mark| mark["epoch"].as_u64().unwrap()).collect();
        assert_eq!(found, epochs);
    }
    fs::write(&other, marks_of(OTHER_ID, 9, 'a')).unwrap();
    assert!(crate::lease_marks::merge_marks(&own, &other).is_err());
}

/// Record `leftover` beside what counts now, as an interrupted change does.
fn remember_leftover(lab: &Lab, leftover: StorePlace) {
    let mut location = lab.location();
    location.leftover = Some(leftover);
    lab.dir().write_location(&location).unwrap();
}

/// A store at `usb` that counts, and an equal one at the default place that is left over.
fn moved_from_default() -> Lab {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    let store = |place: &str| lab.at(place).join("store");
    let copied = Command::new("cp")
        .arg("-Rp")
        .args([store("usb/alpha"), store("state/alpha")])
        .status();
    assert!(copied.unwrap().success());
    remember_leftover(&lab, StorePlace::DEFAULT);
    lab
}

#[test]
fn an_old_store_is_deleted_only_if_the_new_one_is_there_and_equal() {
    let lab = moved_from_default();
    lab.dir().tidy().unwrap();
    assert!(!lab.at("state/alpha/store").exists() && !lab.dir().has_leftover());
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");

    let lab = moved_from_default();
    fs::rename(lab.at("usb"), lab.at("away")).unwrap();
    let before = lab.listing();
    lab.dir().tidy().unwrap();
    assert_eq!(lab.listing(), before, "it may be the only one");
    // Given up, the old one counts again.
    assert!(!lab.dir().discard().unwrap());
    assert_eq!(lab.location(), StoreLocation::new(StorePlace::DEFAULT));
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");

    // An older version has used it since.
    let lab = moved_from_default();
    fs::remove_dir_all(lab.at("state/alpha/store")).unwrap();
    leave_earlier(&lab.at("state/alpha"), b"theirs");
    lab.dir().tidy().unwrap();
    lab.assert_refused(
        || lab.attach(),
        &["/state/alpha", "/usb/alpha", "store.other"],
    );
}

#[test]
fn an_old_place_that_is_not_this_hosts_is_not_touched() {
    type Change = fn(&Lab);
    let changes: [(&str, Change, bool, bool); 4] = [
        // What is done, whether files stay, and whether the entry does.
        ("nothing", |_| {}, false, false),
        (
            "no marker",
            |lab| remove_marker(&lab.at("disk/alpha")).unwrap(),
            true,
            false,
        ),
        (
            "no volume",
            |lab| fs::rename(lab.at("disk"), lab.at("away")).unwrap(),
            false,
            true,
        ),
        (
            "used by an older version",
            |lab| fs::write(lab.at("disk/alpha").join(LOCK_FILE), "").unwrap(),
            true,
            false,
        ),
    ];
    for (what, change, stays, is_remembered) in changes {
        let lab = Lab::new();
        lab.choose("disk");
        leave_edit(&lab.dir(), b"old");
        let old = lab.location().current;
        fs::remove_file(lab.at("state/alpha").join(STORE_LOCATION_FILE)).unwrap();
        lab.choose("usb");
        leave_edit(&lab.dir(), b"mine");
        remember_leftover(&lab, old);
        change(&lab);
        lab.dir().tidy().unwrap();
        assert_eq!(
            lab.at("disk/alpha/store/store.json").exists(),
            stays,
            "{what}"
        );
        assert_eq!(lab.dir().has_leftover(), is_remembered, "{what}");
        assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine", "{what}");
    }
}

#[test]
fn a_takeover_is_finished_dropped_or_waited_for() {
    let interrupted = || {
        let lab = Lab::new();
        leave_earlier(&lab.at("usb/alpha"), b"theirs");
        let mut location = StoreLocation::new(StorePlace::DEFAULT);
        let place = ChosenPlace {
            path: text_of(&lab.at("usb/alpha")).unwrap(),
            place_id: new_place_id().unwrap(),
        };
        write_marker(&place).unwrap();
        location.takeover = Some(StorePlace::Chosen(place));
        lab.dir().write_location(&location).unwrap();
        lab
    };
    // Row 6, and an attach without a setting: it would create a store otherwise.
    for wish in [|lab: &Lab| lab.wish(Some("usb")), Lab::attach] {
        let lab = interrupted();
        assert!(wish(&lab).unwrap().taken_over);
        assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs");
        assert_eq!(lab.location().takeover, None);
    }
    // Row 7: another setting. What was there can be taken over again.
    let lab = interrupted();
    lab.choose("disk");
    assert_eq!(lab.location().takeover, None);
    assert!(lab.at("usb/alpha/store/store.json").exists());
    assert!(lab.wish(Some("usb")).unwrap().taken_over);
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs");
    // Its disk is away.
    let lab = interrupted();
    fs::rename(lab.at("usb"), lab.at("away")).unwrap();
    let before = lab.listing();
    assert!(lab.wish(Some("usb")).is_err() && lab.attach().is_err());
    assert_eq!(lab.listing(), before);
    fs::rename(lab.at("away"), lab.at("usb")).unwrap();
    assert!(lab.attach().unwrap().taken_over);
}

#[test]
fn a_store_that_is_given_up_is_not_deleted_if_it_is_missing() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    fs::rename(lab.at("usb"), lab.at("away")).unwrap();
    assert!(!lab.dir().discard().unwrap());
    assert_eq!(lab.location(), StoreLocation::new(StorePlace::DEFAULT));
    assert!(!lab.dir().has_store() && lab.at("away/alpha/store/store.json").exists());

    // One that is there is deleted, and its place stays chosen.
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    assert!(lab.dir().discard().unwrap());
    assert!(!lab.dir().has_store() && lab.wish(Some("usb")).unwrap().agrees());
}

/// Have a child process do `what`, and end or fail at a step of it.
pub(super) fn run_with_setting(
    what: &str,
    lab: &Lab,
    name: &str,
    (variable, step): (&str, u64),
) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "local_store::tests::crash_child"])
        .env(CHILD_VAR, format!("{what}:{}", lab.state().display()))
        .env(SETTING_VAR, lab.at(name))
        .env(variable, step.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
}

/// What a child process does: settle with the setting that it is given.
pub(super) fn settle_child(dir: &StoreDir) {
    let setting = std::env::var_os(SETTING_VAR).map(PathBuf::from);
    let setting = Setting::Is(setting.as_deref());
    dir.settle(Wish {
        setting,
        is_open: false,
    })
    .unwrap();
}

/// Kill the process that settles on `name` at every step. Each time, `check` sees what is left,
/// and then the same settling has to complete.
fn at_every_settling(name: &str, prepare: impl Fn(&Lab), check: impl Fn(&Lab, u64)) -> u64 {
    at_every_step_of("settle", name, prepare, check)
}

/// The same for any work of a child process, which gets the directory `name` as the setting.
pub(super) fn at_every_step_of(
    what: &str,
    name: &str,
    prepare: impl Fn(&Lab),
    check: impl Fn(&Lab, u64),
) -> u64 {
    use std::os::unix::process::ExitStatusExt;
    for step in 1.. {
        let lab = Lab::new();
        prepare(&lab);
        let ended = run_with_setting(what, &lab, name, (CRASH_AT_VAR, step));
        if ended.success() {
            return step - 1;
        }
        assert_eq!(ended.signal(), Some(9), "step {step}: {ended}");
        check(&lab, step);
    }
    0
}

#[test]
fn a_crash_while_an_empty_place_is_chosen_leaves_nothing_behind() {
    for before in [None, Some("disk")] {
        let prepare = |lab: &Lab| match before {
            Some(name) => lab.choose(name),
            None => drop(lab.wish(None).unwrap()),
        };
        let check = |lab: &Lab, step| {
            assert!(!lab.dir().has_store(), "after a crash at {step}");
            // An attach without a setting goes on with whatever counts.
            let place = lab.attach().unwrap().place;
            assert_eq!(lab.location().leftover, None, "after a crash at {step}");
            lab.choose("usb");
            assert!(!lab.at("disk/alpha").exists(), "after a crash at {step}");
            assert!(place.exists() || place != lab.at("usb/alpha"));
            leave_edit(&lab.dir(), b"later");
            assert_eq!(read_edit(&lab.dir()).unwrap(), b"later");
        };
        let steps = at_every_settling("usb", prepare, check);
        assert!(steps >= 4, "{steps} steps");
    }
}

#[test]
fn a_crash_while_a_store_is_taken_over_loses_neither_edits_nor_marks() {
    let prepare = |lab: &Lab| {
        lab.choose("disk");
        let theirs = lab.at("usb/alpha");
        leave_earlier(&theirs, b"theirs");
        fs::write(theirs.join(LEASE_MARKS_FILE), marks_of(ID, 7, 'a')).unwrap();
        fs::write(theirs.join(ACCESS_FILE), "theirs").unwrap();
        fs::write(
            lab.at("state/alpha").join(LEASE_MARKS_FILE),
            marks_of(ID, 5, 'b'),
        )
        .unwrap();
    };
    for (again, may_choose_another) in [(Some("usb"), false), (None, true)] {
        let check = |lab: &Lab, step| {
            assert!(
                lab.at("usb/alpha/store/store.json").exists(),
                "crash at {step}"
            );
            if may_choose_another {
                // An attach creates no store beside one that is being taken over.
                let was_recorded = lab.location().takeover.is_some();
                let settled = lab.attach().unwrap();
                assert_eq!(settled.taken_over, was_recorded, "crash at {step}");
            }
            let settled = lab.wish(Some(again.unwrap_or("usb"))).unwrap();
            assert!(settled.agrees() && settled.has_store, "crash at {step}");
            assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs", "crash at {step}");
            let own = lab.at("state/alpha");
            let marks = fs::read_to_string(own.join(LEASE_MARKS_FILE)).unwrap();
            assert!(marks.contains("\"epoch\":7") && marks.contains("\"epoch\":5"));
            assert_eq!(fs::read_to_string(own.join(ACCESS_FILE)).unwrap(), "theirs");
            assert!(!lab.at("disk/alpha").exists(), "crash at {step}");
        };
        let steps = at_every_settling("usb", prepare, check);
        assert!(steps >= 8, "{steps} steps");
    }
}

#[test]
fn a_crash_while_an_old_store_is_deleted_leaves_the_new_one() {
    let prepare = |lab: &Lab| {
        lab.choose("usb");
        leave_edit(&lab.dir(), b"mine");
        let status = Command::new("cp")
            .arg("-Rp")
            .args([lab.at("usb/alpha/store"), lab.at("state/alpha/store")])
            .status();
        assert!(status.unwrap().success());
        remember_leftover(lab, StorePlace::DEFAULT);
    };
    let steps = at_every_settling("usb", prepare, |lab, step| {
        assert!(lab.attach().unwrap().has_store, "after a crash at {step}");
        assert!(
            !lab.at("state/alpha/store").exists(),
            "after a crash at {step}"
        );
        assert_eq!(
            read_edit(&lab.dir()).unwrap(),
            b"mine",
            "after a crash at {step}"
        );
        assert!(!lab.dir().has_leftover());
    });
    assert!(steps >= 4, "{steps} steps");
}

/// A takeover that a crash has interrupted once the record named the place.
fn interrupted_takeover(marker: bool) -> Lab {
    let lab = Lab::new();
    leave_earlier(&lab.at("usb/alpha"), b"theirs");
    let place = ChosenPlace {
        path: text_of(&lab.at("usb/alpha")).unwrap(),
        place_id: new_place_id().unwrap(),
    };
    if marker {
        write_marker(&place).unwrap();
    }
    let mut location = StoreLocation::new(StorePlace::DEFAULT);
    location.takeover = Some(StorePlace::Chosen(place));
    lab.dir().write_location(&location).unwrap();
    lab
}

#[test]
fn another_disk_at_the_path_of_a_takeover_is_not_taken_over() {
    type Swap = fn(&Lab);
    let swaps: [(&str, Swap); 4] = [
        ("the place of another host", |lab| {
            let place = ChosenPlace {
                path: text_of(&lab.at("usb/alpha")).unwrap(),
                place_id: new_place_id().unwrap(),
            };
            leave_earlier(&lab.at("usb/alpha"), b"another");
            write_marker(&place).unwrap();
        }),
        ("files of somebody", |lab| {
            private(&lab.at("usb/alpha"));
            fs::write(lab.at("usb/alpha/notes"), "").unwrap();
        }),
        ("an empty directory", |lab| private(&lab.at("usb/alpha"))),
        ("a symbolic link", |lab| {
            symlink(lab.at("away"), lab.at("usb/alpha")).unwrap();
        }),
    ];
    for (what, swap) in swaps {
        for marker in [true, false] {
            let lab = interrupted_takeover(marker);
            fs::rename(lab.at("usb/alpha"), lab.at("away")).unwrap();
            swap(&lab);
            for wish in [|lab: &Lab| lab.wish(Some("usb")), Lab::attach] {
                lab.assert_refused(|| wish(&lab), &["/usb/alpha"]);
            }
            // With the right disk again, it is finished.
            fs::rename(lab.at("usb/alpha"), lab.at("other")).unwrap();
            fs::rename(lab.at("away"), lab.at("usb/alpha")).unwrap();
            assert!(lab.attach().unwrap().taken_over, "{what}");
            assert_eq!(read_edit(&lab.dir()).unwrap(), b"theirs", "{what}");
        }
    }
}

#[test]
fn a_disk_at_the_path_of_another_recorded_place_is_followed() {
    for is_leftover in [true, false] {
        let lab = Lab::new();
        lab.choose("usb");
        leave_edit(&lab.dir(), b"mine");
        let other = StorePlace::Chosen(ChosenPlace {
            path: text_of(&lab.at("disk/alpha")).unwrap(),
            place_id: new_place_id().unwrap(),
        });
        let mut location = lab.location();
        if is_leftover {
            location.leftover = Some(other);
        } else {
            location.takeover = Some(other);
        }
        lab.dir().write_location(&location).unwrap();
        // The disk with the store is now where the other one was.
        fs::rename(lab.at("usb/alpha"), lab.at("disk/alpha")).unwrap();
        let settled = lab.wish(Some("disk")).unwrap();
        assert!(settled.agrees() && settled.has_store);
        assert_eq!(lab.location(), StoreLocation::new(lab.location().current));
        assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
    }
}

#[test]
fn files_of_somebody_are_not_taken_for_what_is_left_of_a_store() {
    let lab = Lab::new();
    lab.wish(None).unwrap();
    let place = lab.at("usb/alpha");
    private(&place);
    fs::create_dir(place.join("store")).unwrap();
    fs::write(place.join("store/orders.csv"), "1").unwrap();
    lab.assert_refused(
        || lab.wish(Some("usb")),
        &["not empty", "'store/orders.csv'"],
    );
    // The place of a Space with the name "store" is there too.
    fs::remove_file(place.join("store/orders.csv")).unwrap();
    fs::write(place.join("store").join(STORE_PLACE_FILE), "{}").unwrap();
    lab.assert_refused(|| lab.wish(Some("usb")), &["not empty", STORE_PLACE_FILE]);
    fs::remove_file(place.join("store").join(STORE_PLACE_FILE)).unwrap();
    // What an interrupted creation or deletion leaves.
    fs::create_dir(place.join("store/upper")).unwrap();
    fs::write(place.join("store/meta.redb"), "").unwrap();
    assert!(lab.wish(Some("usb")).unwrap().taken_over);
    leave_edit(&lab.dir(), b"mine");
}

/// The daemon of the Space that has them knows only its own store.
#[test]
fn a_place_is_not_made_among_the_host_files_of_any_space() {
    let lab = Lab::new();
    lab.choose("usb");
    let space = format!("cache/kleya/workspaces/{}", "0f".repeat(32));
    private(&lab.at(&space).join("main/pnpm"));
    symlink(lab.at(&space), lab.at("link")).unwrap();
    let among = [
        space.clone(),
        format!("{space}/main/pnpm"),
        "link/main".into(),
    ];
    let why = "among the host files";
    for dir in &among {
        lab.assert_refused(|| lab.wish(Some(dir)), &[why]);
    }
    leave_edit(&lab.dir(), b"mine");
    for dir in &among {
        let moved = lab
            .dir()
            .transfer(Some(&lab.at(dir)), &Progress::new(String::new()));
        assert!(moved.unwrap_err().to_string().contains(why), "{dir}");
    }
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");

    // Nothing is ever deleted in these.
    for dir in [
        "cache/kleya".to_owned(),
        format!("cache/kleya/workspaces/{}", "0f".repeat(31)),
        format!("cache/workspaces/{}", "0f".repeat(32)),
    ] {
        let lab = Lab::new();
        private(&lab.at(&dir));
        lab.choose(&dir);
    }
}

#[test]
fn a_place_is_not_made_inside_another_one() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    let inner = StoreDir::new(&lab.state(), &SpaceName::new("store").unwrap());
    let before = lab.listing();
    for dir in ["usb/alpha", "usb/alpha/store"] {
        let dir = lab.at(dir);
        let setting = Setting::Is(Some(dir.as_path()));
        let is_open = false;
        let said = inner.settle(Wish { setting, is_open }).unwrap_err();
        assert!(
            said.to_string().contains("place of a local store"),
            "{said}"
        );
        assert_eq!(lab.listing(), before);
    }
}

#[test]
fn a_store_that_counts_only_at_the_next_mount_is_not_hidden() {
    let lab = Lab::new();
    lab.choose("usb");
    assert!(!lab.dir().has_store() && lab.dir().record().unwrap().is_none());
    // An older version makes one at the default place.
    leave_earlier(&lab.at("state/alpha"), b"theirs");
    assert!(lab.dir().has_store(), "an unmount says that it is kept");
    assert!(lab.dir().record().unwrap().is_some());
    assert!(lab.attach().unwrap().has_store);
}

#[test]
fn a_store_of_an_older_daemon_is_not_deleted_while_that_runs() {
    let lab = Lab::new();
    leave_earlier(&lab.at("usb/alpha"), b"theirs");
    assert!(lab.wish(Some("usb")).unwrap().taken_over);
    let older = crate::run::lock_in(&lab.at("usb/alpha")).unwrap();
    let before = lab.listing();
    let said = lab.dir().discard().unwrap_err().to_string();
    assert!(said.contains("earlier version still uses"), "{said}");
    lab.assert_refused(|| lab.wish(Some("usb")), &["earlier version still uses"]);
    assert_eq!(lab.listing(), before);
    drop(older);
    assert!(lab.dir().discard().unwrap() && !lab.dir().has_store());
}

#[test]
fn a_default_place_is_known_by_its_path_without_links() {
    let lab = Lab::new();
    symlink(lab.at("state"), lab.at("link")).unwrap();
    let dir = dir_in(&lab.at("link"));
    assert_eq!(dir.place(), lab.at("link/alpha"));
    // A mountpoint has no links either when it is compared.
    assert_eq!(dir.resolved_place(), lab.at("state/alpha"));
    lab.choose("usb");
    assert_eq!(dir.resolved_place(), lab.at("usb/alpha"));
}

#[test]
fn an_open_store_is_deleted_only_where_it_was_opened() {
    let lab = Lab::new();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"mine");
    let local = open(&lab.dir()).local;
    local.seal().unwrap();
    // Whatever changes the record meanwhile, the store that counts then is another one.
    lab.dir()
        .write_location(&StoreLocation::new(StorePlace::DEFAULT))
        .unwrap();
    leave_edit(&lab.dir(), b"later");
    assert!(local.delete().is_err());
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"later");
    assert!(lab.at("usb/alpha/store/store.json").exists());
}

#[test]
fn an_old_chosen_store_stays_while_the_new_one_is_missing() {
    let lab = Lab::new();
    lab.choose("disk");
    leave_edit(&lab.dir(), b"mine");
    let old = lab.location().current;
    fs::remove_file(lab.at("state/alpha").join(STORE_LOCATION_FILE)).unwrap();
    lab.choose("usb");
    leave_edit(&lab.dir(), b"new");
    remember_leftover(&lab, old);
    fs::rename(lab.at("usb"), lab.at("away")).unwrap();
    let before = lab.listing();
    lab.dir().tidy().unwrap();
    assert!(lab.attach().is_err() && lab.wish(Some("usb")).is_err());
    assert_eq!(lab.listing(), before, "it may be the only one");
    assert!(!lab.dir().discard().unwrap());
    assert_eq!(read_edit(&lab.dir()).unwrap(), b"mine");
}

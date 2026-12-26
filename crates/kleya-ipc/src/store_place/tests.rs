#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    os::unix::fs::{symlink, PermissionsExt as _},
    time::Instant,
};

struct Lab {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

fn id(byte: u8) -> Blake3Digest {
    Blake3Digest::from_bytes(&[byte; 32])
}

fn mkdir(path: &Path, mode: u32) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl Lab {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // As it is recorded: `/tmp` is a symbolic link on macOS.
        let root = fs::canonicalize(tmp.path()).unwrap();
        mkdir(&root.join("state/work"), 0o700);
        mkdir(&root.join("usb/work"), 0o700);
        let lab = Self { _tmp: tmp, root };
        lab.mark(1);
        lab
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn place(&self) -> PathBuf {
        self.root.join("usb/work")
    }

    fn mark(&self, byte: u8) {
        let marker = serde_json::to_vec(&StorePlaceMarker::new(id(byte))).unwrap();
        fs::write(self.place().join(STORE_PLACE_FILE), marker).unwrap();
    }

    fn chosen(&self) -> ChosenPlace {
        ChosenPlace {
            path: self.place().display().to_string(),
            place_id: id(1),
        }
    }

    fn record(&self, location: &StoreLocation) {
        let raw = serde_json::to_vec(location).unwrap();
        fs::write(self.state().join("work").join(STORE_LOCATION_FILE), raw).unwrap();
    }

    fn put_store(place: &Path) {
        fs::create_dir_all(store_in(place)).unwrap();
        fs::write(store_in(place).join(STORE_RECORD_FILE), "{}").unwrap();
    }
}

#[test]
fn the_record_says_where_the_store_is() {
    let lab = Lab::new();
    let at = store_place(&lab.state(), "work").unwrap();
    assert_eq!(
        (at.place, at.is_recorded),
        (lab.state().join("work"), false)
    );
    assert!(!has_local_store(&lab.state(), "work"));

    lab.record(&StoreLocation::new(StorePlace::Chosen(lab.chosen())));
    let at = store_place(&lab.state(), "work").unwrap();
    assert_eq!(at.store(), lab.place().join("store"));
    assert!(at.is_recorded && !has_local_store(&lab.state(), "work"));
    Lab::put_store(&lab.place());
    assert!(has_local_store(&lab.state(), "work"));
}

#[test]
fn whatever_may_be_a_store_counts_as_one() {
    let lab = Lab::new();
    let is_kept = || has_local_store(&lab.state(), "work");
    let mut location = StoreLocation::new(StorePlace::DEFAULT);
    lab.record(&location);
    assert!(!is_kept());
    location.takeover = Some(StorePlace::Chosen(lab.chosen()));
    lab.record(&location);
    assert!(is_kept(), "an earlier version may have left one there");

    lab.record(&StoreLocation::new(StorePlace::Chosen(lab.chosen())));
    assert!(!is_kept());
    Lab::put_store(&lab.state().join("work"));
    assert!(
        is_kept(),
        "an earlier version has made one at the default place"
    );
    fs::remove_dir_all(lab.state().join("work/store")).unwrap();
    fs::remove_dir_all(lab.place()).unwrap();
    assert!(is_kept(), "the place is missing");
    fs::write(lab.state().join("work").join(STORE_LOCATION_FILE), "{").unwrap();
    assert!(is_kept(), "the record is damaged");
}

#[test]
fn a_place_that_is_not_as_it_was_made_is_missing() {
    type Change = fn(&Lab);
    let changes: [(&str, Change); 8] = [
        ("nothing", |lab| fs::remove_dir_all(lab.place()).unwrap()),
        ("no volume", |lab| {
            fs::remove_dir_all(lab.root.join("usb")).unwrap();
        }),
        ("an empty mountpoint", |lab| {
            fs::remove_file(lab.place().join(STORE_PLACE_FILE)).unwrap();
        }),
        ("another marker", |lab| lab.mark(2)),
        ("another version", |lab| {
            let marker = format!(r#"{{"version":2,"place_id":"{}"}}"#, id(1));
            fs::write(lab.place().join(STORE_PLACE_FILE), marker).unwrap();
        }),
        ("a symbolic link", |lab| {
            fs::rename(lab.root.join("usb"), lab.root.join("other")).unwrap();
            symlink(lab.root.join("other"), lab.root.join("usb")).unwrap();
        }),
        ("a mode for others", |lab| mkdir(&lab.place(), 0o750)),
        ("a file", |lab| {
            fs::remove_dir_all(lab.place()).unwrap();
            fs::write(lab.place(), "").unwrap();
        }),
    ];
    for (what, change) in changes {
        let lab = Lab::new();
        Lab::put_store(&lab.place());
        lab.record(&StoreLocation::new(StorePlace::Chosen(lab.chosen())));
        assert_eq!(lab.chosen().look(), Ok(true), "{what}");
        change(&lab);
        assert!(lab.chosen().look().is_err(), "{what}");
        let said = store_place(&lab.state(), "work").unwrap_err();
        assert!(matches!(said, Error::ConfigInvalid { .. }));
        let said = said.to_string();
        for part in [&quoted(&lab.place()), "Nothing was changed", "--discard"] {
            assert!(said.contains(part), "{what}: {said}");
        }
        assert!(has_local_store(&lab.state(), "work"), "{what}");
    }
}

#[test]
fn a_volume_that_does_not_answer_is_not_waited_for() {
    let limit = Duration::from_millis(300);
    let after = |wait| {
        answer_within(limit, move || {
            std::thread::sleep(wait);
            1
        })
    };
    assert_eq!(after(Duration::ZERO), Some(1));
    assert_eq!(after(limit / 3), Some(1));
    let since = Instant::now();
    assert_eq!(after(limit * 10), None);
    assert!(since.elapsed() >= limit && since.elapsed() < limit * 9);
    let said = Missing::Silent.message("work", Path::new("/usb/work"));
    assert!(said.contains("within 5 s"), "{said}");
}

#[test]
fn a_record_of_the_wrong_size_or_version_is_refused() {
    let lab = Lab::new();
    let path = lab.state().join("work").join(STORE_LOCATION_FILE);
    let read = |raw: &[u8]| {
        fs::write(&path, raw).unwrap();
        StoreLocation::read(&lab.state(), "work").map(Option::unwrap)
    };
    let good = StoreLocation::new(StorePlace::Chosen(lab.chosen()));
    let raw = serde_json::to_string(&good).unwrap();
    for (bytes, is_read) in [
        (STORE_LOCATION_BYTES_MAX - 1, true),
        (STORE_LOCATION_BYTES_MAX, true),
        (STORE_LOCATION_BYTES_MAX + 1, false),
    ] {
        let mut padded = raw.clone().into_bytes();
        padded.resize(bytes, b' ');
        assert_eq!(read(&padded).is_ok(), is_read, "{bytes}");
    }
    let place = serde_json::to_string(&lab.chosen()).unwrap();
    for bad in [
        String::new(),
        "{".into(),
        raw.replace("\"version\":1", "\"version\":2"),
        raw.replace("\"version\"", "\"other\":1,\"version\""),
        raw.replace("\"place_id\"", "\"other\":1,\"place_id\""),
        r#"{"version":1}"#.into(),
        r#"{"version":1,"current":"other"}"#.into(),
        r#"{"version":1,"current":"default","leftover":"default"}"#.into(),
        format!(r#"{{"version":1,"current":{place},"takeover":{place}}}"#),
        raw.replace("/usb/work", "/usb/docs"),
        raw.replace(&lab.root.display().to_string(), "relative"),
        raw.replace("/usb/", "/us\\nb/"),
    ] {
        let said = read(bad.as_bytes()).unwrap_err().to_string();
        assert!(said.contains(STORE_LOCATION_FILE), "{bad}: {said}");
        // It never stands for the default place.
        assert!(store_place(&lab.state(), "work").is_err(), "{bad}");
    }
    fs::remove_file(&path).unwrap();
    symlink("/dev/null", &path).unwrap();
    assert!(StoreLocation::read(&lab.state(), "work").is_err());
}

#[test]
fn three_of_the_longest_paths_fit_into_a_record() {
    let place = |bytes: usize, byte| {
        // Quotes need the most room.
        let dir = "\"".repeat(bytes - "//work".len() - 1);
        ChosenPlace {
            path: format!("/{}{dir}/work", char::from(byte)),
            place_id: id(byte),
        }
    };
    for (bytes, fits) in [
        (STORE_PATH_BYTES_MAX - 1, true),
        (STORE_PATH_BYTES_MAX, true),
        (STORE_PATH_BYTES_MAX + 1, false),
    ] {
        let mut location = StoreLocation::new(StorePlace::Chosen(place(bytes, b'a')));
        location.leftover = Some(StorePlace::Chosen(place(bytes, b'b')));
        location.takeover = Some(StorePlace::Chosen(place(bytes, b'c')));
        assert_eq!(place(bytes, b'a').path.len(), bytes);
        assert_eq!(location.validate("work").is_ok(), fits, "{bytes}");
        let lab = Lab::new();
        lab.record(&location);
        let read = StoreLocation::read(&lab.state(), "work");
        assert_eq!(read.ok().flatten(), fits.then_some(location));
    }
}

#[test]
fn a_setting_is_compared_by_its_directory() {
    let lab = Lab::new();
    let (state, usb) = (lab.state(), lab.root.join("usb"));
    let link = lab.root.join("link");
    symlink(&usb, &link).unwrap();
    let chosen = StorePlace::Chosen(lab.chosen());
    let agrees = |dir: &Path, place| names_place(Some(dir), &state, place);
    for same in [usb.clone(), link, usb.join(""), usb.join("../usb")] {
        assert!(agrees(&same, &chosen), "{}", same.display());
        assert!(!agrees(&same, &StorePlace::DEFAULT));
    }
    assert!(agrees(&state, &StorePlace::DEFAULT));
    assert!(names_place(None, &state, &StorePlace::DEFAULT));
    assert!(!names_place(None, &state, &chosen));
    assert!(!agrees(&lab.place(), &chosen), "the place itself");
    fs::remove_dir_all(&usb).unwrap();
    assert!(!agrees(&usb, &chosen), "one that is not there");
}

#[test]
fn a_path_is_one_word_for_a_shell() {
    let odd = Path::new("/a b/it's $HOME");
    let script = format!("printf %s {}", quoted(odd));
    let mut shell = std::process::Command::new("sh");
    shell.arg("-c").arg(script);
    assert_eq!(
        shell.output().unwrap().stdout,
        odd.display().to_string().as_bytes()
    );
}

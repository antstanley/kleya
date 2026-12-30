//! What a report says, and what the store keeps, in the cases that no other test tells apart.

use super::super::{
    places::Places,
    record::{FileRecord, Source},
};
use super::*;
use node_core::library::harness::{FileSource, RenderedFile};
use std::rc::Rc;

fn record_of(store: &LibraryStore<'_>) -> Record {
    store.attached().unwrap().unwrap()
}

#[test]
fn stored_contents_have_a_name_that_every_report_can_show() {
    let node = Node::new();
    let library = first();
    node.attach(&library);
    let digest = library.digest();
    let record = node.with(record_of);
    let home = node.home("");
    let name_at = |state: &Path| {
        fs::create_dir_all(state).unwrap();
        fs::set_permissions(state, Permissions::from_mode(0o700)).unwrap();
        let store = LibraryStore::open(&home, state).unwrap();
        store.contents_item(&record)
    };
    // What is added to the state directory below the home directory.
    let added = format!("/library/{digest}").len();
    let below = |length: usize| {
        // Three names, because one name has at most 255 bytes.
        let rest = length - added;
        let third = rest / 3;
        let last = "c".repeat(rest - 2 * third - 2);
        format!("{}/{}/{last}", "a".repeat(third), "b".repeat(third))
    };
    let hidden = format!("library/{digest}");
    for (state, is_shown) in [
        (".local/a state".to_owned(), true),
        (below(LIBRARY_REPORT_ITEM_BYTES_MAX - 1), true),
        (below(LIBRARY_REPORT_ITEM_BYTES_MAX), true),
        (below(LIBRARY_REPORT_ITEM_BYTES_MAX + 1), false),
        (".local/st\u{e4}te".to_owned(), false),
        (".local/st\nate".to_owned(), false),
    ] {
        let shown = format!("{state}/library/{digest}");
        let expected = if is_shown { &shown } else { &hidden };
        assert_eq!(name_at(&home.join(&state)), *expected);
    }
    // Outside the home directory.
    assert_eq!(name_at(&node.root.path().join("state")), hidden);
}

#[test]
fn a_change_that_cannot_begin_leaves_no_contents() {
    let mut node = Node::with_settings();
    node.attach(&first());
    let (before, files) = (node.stored(), node.snapshot());
    // The new contents are complete, and the journal cannot be written.
    node.hook = Some(Rc::new(|_, path| {
        if path.contains("pending-library.json") {
            return Err(Error::Io(std::io::ErrorKind::StorageFull.into()));
        }
        Ok(())
    }));
    node.try_attach(&second(), Options::default()).unwrap_err();
    assert_eq!(node.stored(), before);
    assert_eq!(node.snapshot(), files);
}

#[test]
fn a_dry_run_does_not_miss_programs_that_the_library_brings() {
    let node = Node::new();
    let plan = node.try_attach(&with_plugin(false), DRY_RUN).unwrap();
    assert_eq!(plan.outcome, LibraryOutcome::Planned);
    assert_eq!(plan.missing_commands, []);
    let servers = json!({ "absent": { "command": "absent" } });
    let plan = node.try_attach(&library("team", &[], servers), DRY_RUN);
    let missing = plan.unwrap().missing_commands;
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].as_str(), "absent");
}

#[test]
fn what_is_attached_and_what_was_going_to_be_are_told_apart() {
    let node = Node::new();
    assert_eq!(
        node.with(|store| store.attached_or_pending().unwrap().len()),
        0
    );
    node.attach(&first());
    let names = |node: &Node| {
        node.with(|store| {
            let attached = store.attached_or_pending().unwrap();
            let names = attached.iter().map(|attached| attached.name().to_string());
            names.collect::<Vec<_>>()
        })
    };
    assert_eq!(names(&node), ["team"]);
    node.with(|store| {
        let attached = store.attached_or_pending().unwrap();
        let paths: Vec<_> = attached[0].paths().collect();
        assert!(
            paths.contains(&SKILL) && paths.contains(&CODEX),
            "{paths:?}"
        );
        assert_eq!(
            attached[0].harnesses().unwrap(),
            first().index().harnesses.clone()
        );
    });
    // Once the contents are gone, it can be any of them.
    fs::remove_dir_all(node.state().join("library")).unwrap();
    node.with(|store| {
        let attached = store.attached_or_pending().unwrap();
        assert_eq!(attached[0].harnesses().unwrap(), HarnessId::ALL);
    });
    assert!(!node.with(|store| store.is_interrupted().unwrap()));
    let record = fs::read_to_string(node.state().join("library.json")).unwrap();
    let next = record.replace("\"team\"", "\"next\"");
    let journal = json!({
        "version": 1,
        "next": serde_json::from_str::<Value>(&next).unwrap(),
        "seen": { "files": {}, "entries": {} },
    });
    let path = node.state().join("pending-library.json");
    fs::write(&path, journal.to_string()).unwrap();
    assert!(node.with(|store| store.is_interrupted().unwrap()));
    assert_eq!(names(&node), ["team", "next"]);
    // A journal that nobody can read counts too, and is an error for who has to know it.
    fs::write(&path, "x").unwrap();
    assert!(node.with(|store| store.is_interrupted().unwrap()));
    node.with(|store| store.attached_or_pending().map(|_| ()).unwrap_err());
}

#[test]
fn each_difference_from_the_record_makes_it_stale() {
    let node = Node::with_settings();
    let library = first();
    node.attach(&library);
    let record = node.with(record_of);
    let is_same = |change: fn(&mut Record)| {
        let mut record = record.clone();
        change(&mut record);
        node.with(|store| {
            let rendered = render(&library, &store.node_paths().unwrap()).unwrap();
            is_rendered(&library, &rendered, &record).unwrap()
        })
    };
    assert!(is_same(|_| {}));
    assert!(!is_same(|record| {
        record.files.pop_last();
    }));
    assert!(!is_same(|record| {
        let (path, file) = record.files.pop_last().unwrap();
        record.files.insert(format!("{path}x"), file);
    }));
    assert!(!is_same(|record| {
        let file = record.files.values_mut().next().unwrap();
        file.mode ^= 0o100;
    }));
    assert!(!is_same(|record| {
        record.configs.pop_last();
    }));
    assert!(!is_same(|record| {
        let config = record.configs.values_mut().next().unwrap();
        config.entries.pop_last();
    }));
}

#[test]
fn the_size_of_a_generated_file_is_bounded() {
    for (length, is_valid) in [
        (LIBRARY_CONFIG_BYTES_MAX - 1, true),
        (LIBRARY_CONFIG_BYTES_MAX, true),
        (LIBRARY_CONFIG_BYTES_MAX + 1, false),
    ] {
        let file = RenderedFile {
            source: FileSource::Generated("x".repeat(length)),
            executable: false,
        };
        let rendered = Rendered {
            files: BTreeMap::from([("file".to_owned(), file)]),
            ..Rendered::default()
        };
        assert_eq!(
            plan::files(&first(), &rendered, &Places::default()).is_ok(),
            is_valid
        );
    }
}

#[test]
fn the_mode_of_a_stored_file_counts() {
    let node = Node::new();
    let library = with_plugin(false);
    node.attach(&library);
    let contents = format!(".local/state/library/{}", library.digest());
    let program = node.home(&format!("{contents}/plugins/deploy/bin/serve"));
    fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        states(&node.status()),
        [(contents.as_str(), State::Modified)]
    );
}

#[test]
fn text_that_does_not_fit_its_digest_is_never_written() {
    let node = Node::new();
    node.attach(&first());
    let record = node.with(record_of);
    let mut file = FileRecord {
        blake3: record::digest(b"text"),
        mode: FILE_MODE,
        source: Source::Text("text".into()),
    };
    let bytes = |file: &FileRecord| node.with(|store| store.contents().bytes(file, &record));
    assert_eq!(bytes(&file).unwrap(), b"text");
    file.source = Source::Text("other".into());
    bytes(&file).unwrap_err();
}

#[test]
fn a_configuration_file_that_is_gone_keeps_its_name_in_the_report() {
    let node = Node::with_settings();
    node.attach(&first());
    fs::remove_file(node.home(OPENCODE)).unwrap();
    let status = node.status();
    let prefix = format!("{OPENCODE}#mcp.");
    assert_eq!(status.items_total, 2);
    for (item, state) in states(&status) {
        assert!(
            item.starts_with(&prefix) && state == State::Missing,
            "{item}"
        );
    }
}

#[test]
fn a_repair_keeps_the_contents_that_servers_may_still_use() {
    let node = Node::new();
    node.attach(&first());
    node.attach(&second());
    let stored = node.stored();
    node.write(SKILL, "mine");
    let repaired = node.try_attach(&second(), FORCE).unwrap();
    assert_eq!(repaired.outcome, LibraryOutcome::Changed);
    assert_eq!(
        node.with(record_of).previous.as_ref(),
        Some(first().digest())
    );
    assert_eq!(node.stored(), stored);
}

#[test]
fn a_stored_file_with_other_bytes_of_the_same_size_is_modified() {
    let node = Node::new();
    let library = with_plugin(false);
    node.attach(&library);
    let program = format!("library/{}/plugins/deploy/bin/serve", library.digest());
    let program = node.state().join(program);
    assert_eq!(fs::read_to_string(&program).unwrap(), "#!/bin/sh\n");
    fs::write(&program, "#!/bin/zz\n").unwrap();
    let status = node.status();
    assert_eq!(status.items_total, 1);
    assert_eq!(status.items[0].state, State::Modified);
}

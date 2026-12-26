use super::*;

fn name(text: &str) -> QuarantineName {
    text.parse().unwrap()
}

fn id(epoch: u64) -> QuarantineId {
    QuarantineId {
        name: name(&format!("dev@epoch-{epoch}")),
        host: IrohEndpointId::from_bytes([7; 32]),
    }
}

fn info(epoch: u64, problem: Option<String>) -> QuarantineInfo {
    QuarantineInfo {
        id: id(epoch),
        is_own: true,
        is_local: true,
        stored: None,
        files: Some(1),
        bytes: Some(2),
        edited: None,
        has_contribution: false,
        content: QuarantineContent::Unknown,
        problem,
    }
}

#[test]
fn a_name_has_one_form() {
    let read = name("dev-1@epoch-12");
    assert_eq!((read.workspace.as_str(), read.epoch), ("dev-1", 12));
    assert_eq!(read.to_string(), "dev-1@epoch-12");
    let largest = format!("dev@epoch-{}", u64::MAX);
    assert_eq!(name(&largest).to_string(), largest);
    let json = serde_json::to_string(&read).unwrap();
    assert_eq!(json, "\"dev-1@epoch-12\"");
    assert_eq!(serde_json::from_str::<QuarantineName>(&json).unwrap(), read);
    for refused in [
        "",
        "dev",
        "dev@epoch-",
        "dev@epoch-0",
        "dev@epoch-01",
        "dev@epoch-+1",
        "dev@epoch--1",
        "dev@epoch-1 ",
        "dev@epoch-1@epoch-1",
        "dev@epoch-18446744073709551616",
        "dev@epoch-1/a",
        "@epoch-1",
        "../dev@epoch-1",
        "Dev@epoch-1",
        "shared@epoch-1",
    ] {
        assert!(refused.parse::<QuarantineName>().is_err(), "{refused}");
    }
}

#[test]
fn names_are_ordered_by_number_and_not_by_digits() {
    assert!(name("dev@epoch-9") < name("dev@epoch-10"));
    assert!(name("a@epoch-10") < name("b@epoch-9"));
}

#[test]
fn a_page_ends_before_what_it_has_no_room_for() {
    let empty = json_bytes(&info(1, Some(String::new())));
    let filled = |bytes: usize| Some("x".repeat(bytes - empty));
    for (extra, fits) in [(0, true), (1, false)] {
        let mut page = QuarantinePage::default();
        let half = QUARANTINE_PAGE_BYTES_MAX / 2;
        assert!(page.push(info(1, filled(half))));
        assert_eq!(page.push(info(2, filled(half + extra))), fits);
        assert_eq!(page.more, !fits);
        assert_eq!(page.quarantines.len(), 1 + usize::from(fits));
    }
}

#[test]
fn a_report_counts_what_it_has_no_room_for() {
    let mut report = RestoreReport::default();
    let file = |number: u32| RestoredFile {
        path: format!("{number:0>1000}"),
        result: RestoreOutcome::Written,
    };
    for number in 0..100 {
        report.add(file(number));
    }
    report.add(RestoredFile {
        path: "a".into(),
        result: RestoreOutcome::Kept,
    });
    assert_eq!((report.written, report.kept, report.total()), (100, 1, 101));
    assert!(report.files.len() < 100 && report.files.len() > 20);
    let bytes: usize = report.files.iter().map(json_bytes).sum();
    assert!(bytes <= RESTORED_PATHS_BYTES_MAX);
    report.validate().unwrap();
    report.written = 0;
    report.validate().unwrap_err();
}

#[test]
fn a_file_can_turn_out_to_be_beside_another() {
    let mut report = RestoreReport::default();
    for path in ["a", "b"] {
        report.add(RestoredFile {
            path: path.into(),
            result: RestoreOutcome::Written,
        });
    }
    report.put_beside("b", "b.conflict-01020304".into());
    assert_eq!((report.written, report.beside, report.total()), (1, 1, 2));
    let paths: Vec<&str> = report.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(paths, ["b", "a"]);
    let bytes: usize = report.files.iter().map(json_bytes).sum();
    assert_eq!(report.bytes, bytes);
    // Longer names need not have room.
    while report.files.len() as u64 == report.total() {
        report.add(RestoredFile {
            path: format!("{:0>1000}", report.total()),
            result: RestoreOutcome::Written,
        });
    }
    let (total, last) = (report.total(), report.files[2].path.clone());
    report.put_beside(&last, "c".repeat(RESTORED_PATHS_BYTES_MAX));
    assert_eq!((report.beside, report.total()), (2, total));
    assert!(report.files.iter().all(|file| file.path != last));
    assert!(report.bytes <= RESTORED_PATHS_BYTES_MAX);
}

#[test]
fn a_report_that_only_names_deleted_files_changes_nothing() {
    let mut report = RestoreReport::default();
    assert!(report.changes_nothing());
    report.add(RestoredFile {
        path: "a".into(),
        result: RestoreOutcome::Kept,
    });
    report.add(RestoredFile {
        path: "gone".into(),
        result: RestoreOutcome::Missing,
    });
    assert!(report.changes_nothing());
    assert_eq!((report.kept, report.missing, report.total()), (1, 1, 2));
    report.add(RestoredFile {
        path: "b".into(),
        result: RestoreOutcome::Beside {
            copy: "b.conflict-01020304".into(),
        },
    });
    assert!(!report.changes_nothing());
}

#[test]
fn a_reason_is_cut_between_characters() {
    let max = QUARANTINE_REASON_CHARS_MAX;
    for (len, expected) in [(max - 1, max - 1), (max, max), (max + 1, max)] {
        assert_eq!(short_reason(&"é".repeat(len)).chars().count(), expected);
    }
}

#[test]
fn as_many_unrestored_quarantines_are_named_as_there_is_room_for() {
    let max = UNRESTORED_QUARANTINES_MAX as u64;
    for count in [0, max - 1, max, max + 1] {
        let all = (1..=count).map(|epoch| id(epoch).name).collect();
        let unrestored = UnrestoredQuarantines::of(all);
        assert_eq!(unrestored.count, count);
        assert_eq!(unrestored.names.len() as u64, count.min(max));
        unrestored.validate().unwrap();
    }
}

#[test]
fn a_wrong_count_of_unrestored_quarantines_is_refused() {
    let names = |count| (1..=count).map(|epoch| id(epoch).name).collect();
    let max = UNRESTORED_QUARANTINES_MAX as u64;
    for (named, count, is_valid) in [
        (0, 0, true),
        (1, 1, true),
        (1, 9, true),
        (1, 0, false),
        (0, 1, false),
        (max, max, true),
        (max + 1, max + 1, false),
    ] {
        let said = UnrestoredQuarantines {
            names: names(named),
            count,
        };
        assert_eq!(said.validate().is_ok(), is_valid, "{named} of {count}");
    }
}

#[test]
fn a_restore_is_complete_if_nothing_is_missing_unstored_or_hidden() {
    let commits = |problem: Option<&str>| {
        Some(ShownCommits {
            refs: "refs/".into(),
            problem: problem.map(Into::into),
        })
    };
    let complete = RestoreReport {
        commits: commits(None),
        ..RestoreReport::default()
    };
    assert!(complete.is_complete() && RestoreReport::default().is_complete());
    for incomplete in [
        RestoreReport {
            missing: 1,
            ..complete.clone()
        },
        RestoreReport {
            not_stored: Some("offline".into()),
            ..complete.clone()
        },
        RestoreReport {
            commits: commits(Some("not mounted")),
            ..complete
        },
    ] {
        assert!(!incomplete.is_complete(), "{incomplete:?}");
    }
}

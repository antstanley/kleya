use super::*;
use space_core::model::{IrohEndpointId, StoredQuarantine};

fn one(host: u8, is_own: bool) -> QuarantineInfo {
    QuarantineInfo {
        id: QuarantineId {
            name: "main@epoch-3".parse().unwrap(),
            host: IrohEndpointId::from_bytes([host; 32]),
        },
        is_own,
        is_local: is_own,
        stored: Some(StoredQuarantine {
            snapshot: Blake3Digest::hash(&[host]),
            winning_epoch: 4,
            created_at: 1_760_000_000,
        }),
        files: Some(7),
        bytes: Some(900),
        edited: Some(2),
        has_contribution: true,
        content: QuarantineContent::Complete,
        problem: None,
    }
}

fn found(quarantines: Vec<QuarantineInfo>) -> Found {
    Found {
        quarantines,
        ..Found::default()
    }
}

fn space() -> SpaceName {
    SpaceName::new("demo").unwrap()
}

/// First byte of the host whose quarantine is selected.
fn selected(found: &Found, host: Option<&str>, may_be_foreign: bool) -> Result<u8> {
    let name = "main@epoch-3".parse().unwrap();
    let one = select(&space(), &name, found, host, may_be_foreign)?;
    Ok(one.id.host.as_bytes()[0])
}

#[test]
fn the_quarantine_of_another_host_is_meant_only_if_that_is_clear() {
    let none = found(Vec::new());
    let own = found(vec![one(1, true), one(2, false)]);
    let foreign = found(vec![one(2, false)]);
    let two = found(vec![one(2, false), one(3, false)]);
    for may_be_foreign in [true, false] {
        assert_eq!(selected(&own, None, may_be_foreign).unwrap(), 1);
        let named = selected(&own, Some("02020202"), may_be_foreign);
        assert_eq!(named.unwrap(), 2);
        let missing = selected(&none, None, may_be_foreign).unwrap_err();
        assert!(matches!(missing, Error::InstanceNotFound { .. }));
        let unclear = selected(&two, None, may_be_foreign)
            .unwrap_err()
            .to_string();
        assert!(unclear.contains("--host"), "{unclear}");
        let hosts = [2, 3].map(|host| IrohEndpointId::from_bytes([host; 32]).to_hex());
        assert!(hosts.iter().all(|host| unclear.contains(host)), "{unclear}");
        selected(&two, Some("04040404"), may_be_foreign).unwrap_err();
    }
    assert_eq!(selected(&foreign, None, true).unwrap(), 2);
    let refused = selected(&foreign, None, false).unwrap_err().to_string();
    assert!(refused.contains("--host"), "{refused}");
}

#[test]
fn a_prefix_has_to_name_one_host() {
    for (given, prefix) in [
        ("0202020", None),
        ("02020202", Some("02020202")),
        ("020202020", Some("020202020")),
        ("ABCDEF01", Some("abcdef01")),
        ("0202020g", None),
        ("", None),
        ("this-host", None),
    ] {
        assert_eq!(host_prefix(given).ok().as_deref(), prefix, "{given}");
    }
    let mut bytes = [2; 32];
    bytes[31] = 0;
    let mut near = one(2, false);
    near.id.host = IrohEndpointId::from_bytes(bytes);
    let both = found(vec![one(2, false), near]);
    selected(&both, Some("02020202"), true).unwrap_err();
    let whole = IrohEndpointId::from_bytes(bytes).to_hex();
    assert_eq!(selected(&both, Some(&whole), false).unwrap(), 2);
}

#[test]
fn the_question_says_what_is_lost_and_where() {
    let mut mine = one(1, true);
    let text = question(&space(), &mine);
    for part in [
        "delete quarantine 'main@epoch-3' of space 'demo'",
        "this host (01010101)",
        "workspace 'main' in epoch 3",
        "7 files, 900 bytes, 2 of them edited, and commits, branches or artifacts",
        "here and in the bucket, with the ignored files",
        "is lost",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let theirs = question(&space(), &one(2, false));
    assert!(theirs.contains("host 02020202") && !theirs.contains("this host"));
    assert!(theirs.contains("may still have a copy"), "{theirs}");
    mine.stored = None;
    (mine.edited, mine.has_contribution) = (None, false);
    let last = question(&space(), &mine);
    assert!(last.contains("may be the last copy") && !last.contains("edited."));
    assert!(last.contains("7 files, 900 bytes. "), "{last}");
    mine.files = None;
    assert!(question(&space(), &mine).contains("cannot be read"));
}

#[test]
fn a_daemon_of_an_earlier_version_does_not_say_which_quarantines_there_are() {
    let space = SpaceName::new("demo").unwrap();
    let status = |areas: Option<Vec<UnpublishedArea>>, quarantines| SpaceIpcResponse::Status {
        space_name: space.clone(),
        space_id: space_core::model::SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
        mounted: true,
        mountpoint: None,
        leased_workspaces: Vec::new(),
        online_peers: 0,
        store_retained: false,
        durability: areas.map(|unpublished_areas| space_core::model::DurabilityStatus {
            unpublished_areas,
            ..space_core::model::DurabilityStatus::default()
        }),
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines,
        manifest_missing: false,
    };
    let quarantine = || Some(vec![UnpublishedArea::Repo, UnpublishedArea::Quarantine]);
    let lines = Unrestored::of(&status(quarantine(), None)).unwrap();
    let lines = lines.lines(&space, None);
    let expected = "space 'demo' has edits in quarantine, in ws/.quarantine/ and not in their \
                    workspace. `kleya space quarantine list demo` shows them, and `kleya space \
                    quarantine restore demo <QUARANTINE>` brings them back";
    assert_eq!(lines, [expected]);

    // A daemon that knows them is believed: all that are there may be restored.
    let none = Some(space_core::model::UnrestoredQuarantines::default());
    for nothing in [
        status(quarantine(), none),
        status(Some(vec![UnpublishedArea::Repo]), None),
        status(None, None),
        SpaceIpcResponse::Ok,
    ] {
        assert!(Unrestored::of(&nothing).is_none(), "{nothing:?}");
    }
}

#[test]
fn a_host_with_a_local_copy_is_not_told_to_restore_there() {
    let mut unrestored = Unrestored {
        names: vec!["main@epoch-3".parse().unwrap()],
        count: Some(1),
        held: vec![WorkspaceName::new("main").unwrap()],
        is_copy: true,
    };
    let lines = unrestored.lines(&space(), None);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("not restored: 'main@epoch-3'"));
    assert_eq!(
        lines[1],
        "a local copy cannot take them back; run `kleya space quarantine list demo` and `kleya \
         space quarantine restore demo <QUARANTINE> --host <ID>` on a host that mounts the Space"
    );
    unrestored.is_copy = false;
    let lines = unrestored.lines(&space(), None);
    let back = "to bring 'main@epoch-3' back: `kleya space quarantine restore demo main@epoch-3`";
    assert_eq!(lines[1], back);
}

#[test]
fn a_restore_says_how_far_it_is_after_five_seconds_and_not_before() {
    use RestoreState::{Copying, Reading, Storing};
    let begun = Instant::now();
    let id = one(1, true).id;
    let workspace = WorkspaceName::new("main").unwrap();
    let mut reporter = Reporter::new(&id, &workspace, begun);
    let first = format!("copying 300 MiB of quarantine {id} to workspace 'main'");
    let steps = [
        (0, Reading, 0, None),
        (4_999, Reading, 0, None),
        (
            5_000,
            Reading,
            0,
            Some("looking for what the workspace needs"),
        ),
        (5_100, Copying, 0, Some(first.as_str())),
        (10_099, Copying, 100, None),
        (10_100, Copying, 100, Some("copied 100 of 300 MiB")),
        (
            10_200,
            Storing,
            300,
            Some("storing the workspace in the bucket"),
        ),
        (15_199, Storing, 300, None),
        (
            15_200,
            Storing,
            300,
            Some("still storing the workspace, for 5 s"),
        ),
    ];
    for (ms, state, done, line) in steps {
        let at = begun + Duration::from_millis(ms);
        let shown = reporter.line(state, (done << 20, 300 << 20), at);
        assert_eq!(shown.as_deref(), line, "{state:?} at {ms}");
    }
}

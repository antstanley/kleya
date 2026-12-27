#![allow(clippy::unwrap_used)]

use super::*;

fn setting(file: Option<&str>, needs_option: bool) -> Setting {
    Setting {
        dir: Some("/usb".into()),
        key: Some("spaces.store_dir".into()),
        file: file.map(PathBuf::from),
        needs_option,
    }
}

fn work() -> SpaceName {
    SpaceName::new("work").unwrap()
}

#[test]
fn a_message_names_the_setting_and_repeats_the_option() {
    let set = setting(Some("/it's/config.toml"), true);
    assert_eq!(
        set.source(),
        r"(spaces.store_dir in '/it'\''s/config.toml')"
    );
    assert_eq!(
        set.command("store move work"),
        r"kleya --config '/it'\''s/config.toml' space store move work"
    );
    let mut usual = setting(Some("/config.toml"), false);
    assert_eq!(usual.command("gc work"), "kleya space gc work");
    usual.key = None;
    assert_eq!(usual.source(), "(no store_dir in '/config.toml')");
    usual.file = None;
    assert_eq!(usual.source(), "(no configuration file)");
    assert!(usual.file_to_edit().ends_with(".config/kleya/config.toml"));
}

#[test]
fn a_difference_says_what_a_store_that_is_open_needs_first() {
    let places = ("/home/kleya/work", "/usb/work");
    let set = setting(Some("/config.toml"), false);
    let say = |open| difference(&work(), &set, places, open);
    let closed = say(None);
    assert!(closed.contains("\nto move it there:      kleya space store move work\n"));
    assert!(closed.ends_with("set spaces.work.store_dir to '/home/kleya'"));
    assert!(closed.contains(" Nothing was mounted or changed.\n"));
    let mounted = say(Some(Open::Mounted));
    assert!(mounted.contains(" stays mounted with it, and only its grant is renewed.\n"));
    assert!(!mounted.contains("Nothing was"));
    let copied = say(Some(Open::Copied));
    assert!(copied.contains(" The local copy goes on with it, and only its grant is renewed.\n"));
    assert!(!copied.contains("without a mount") && !copied.contains("Nothing was"));
    let without_mount = say(Some(Open::WithoutMount {
        grant_ends: Some(1_760_000_000),
    }));
    assert!(without_mount.contains(" Nothing was mounted or changed.\n"));
    let state = "the Space is attached without a mount, and its grant ends 2025-10-09T08:53:20Z\n";
    assert!(without_mount.contains(state));
    let suspended = say(Some(Open::Suspended));
    assert!(suspended.contains(" Nothing was mounted or changed.\n"));
    assert!(suspended.contains("the Space is suspended\n"));
    for open in [mounted, copied, without_mount, suspended] {
        let steps = "  kleya space unmount work --offline\n  kleya space store move work\n";
        assert!(open.contains(steps), "{open}");
    }
}

#[test]
fn a_status_says_how_the_store_is_open() {
    let status = |changes: serde_json::Value| {
        let mut status = serde_json::json!({
            "kind": "status", "space_name": "work", "space_id": "SPACE", "mounted": false,
            "leased_workspaces": [], "online_peers": 0, "store_retained": false,
        });
        status["space_id"] = serde_json::to_value(space_core::model::SpaceId::from_raw_pubkeys(
            &[1; 1952], &[2; 32],
        ))
        .unwrap();
        let fields = status.as_object_mut().unwrap();
        fields.extend(changes.as_object().unwrap().clone());
        Open::of(&serde_json::from_value(status).unwrap())
    };
    let hydration = serde_json::json!({
        "sources": [], "policy_blocked_reads": 0,
        "cache": {"used_bytes": 0, "limit_bytes": 0, "evicted_chunks": 0, "uncached_chunks": 0},
    });
    let suspended = |mounted: bool| {
        serde_json::json!({
            "store_retained": true, "hydration": hydration, "mounted": mounted,
        })
    };
    assert_eq!(
        status(serde_json::json!({"mounted": true})),
        Some(Open::Mounted)
    );
    let without_mount = Open::WithoutMount { grant_ends: None };
    assert_eq!(status(serde_json::json!({})), Some(without_mount));
    // The mount outlives the grant for as long as the last writes take.
    for mounted in [false, true] {
        assert_eq!(status(suspended(mounted)), Some(Open::Suspended));
    }
    let with_copy = |state: &str, is_attached: bool| {
        let copy = serde_json::json!({
            "path": "/work", "state": state, "copying": [], "failed": [], "files": 0, "bytes": 0,
            "files_total": 0, "bytes_total": 0, "problem_count": 0, "problems": [],
        });
        let mut changes = serde_json::json!({ "copy": copy });
        if is_attached {
            changes["hydration"] = hydration.clone();
        }
        status(changes)
    };
    for state in ["copying", "ready", "failing", "failed", "ending", "kept"] {
        assert_eq!(with_copy(state, true), Some(Open::Copied), "{state}");
    }
    assert_eq!(with_copy("left", true), Some(without_mount));
    // Files of a copy whose daemon has ended, and no store.
    assert_eq!(with_copy("left", false), None);
    // Only found on the disk.
    assert_eq!(status(serde_json::json!({"store_retained": true})), None);
    let failed = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::NotFound,
        reason: "not attached".into(),
    };
    assert_eq!(Open::of(&failed), None);
}

#[test]
fn a_size_has_the_largest_unit_that_fits() {
    const KIB: u64 = 1024;
    for (bytes, text) in [
        (0, "0 bytes"),
        (KIB - 1, "1023 bytes"),
        (KIB, "1.0 KiB"),
        (100 * KIB - 1, "99.9 KiB"),
        (100 * KIB, "100 KiB"),
        (KIB.pow(3) - 1, "1023 MiB"),
        (KIB.pow(3) * 25 / 2, "12.5 GiB"),
        (u64::MAX, "16777215 TiB"),
    ] {
        assert_eq!(size(bytes), text);
    }
}

#[test]
fn a_volume_is_described_with_its_room() {
    let volume = StoreVolume {
        mountpoint: "/Volumes/usb disk".into(),
        file_system: "apfs".into(),
        available_bytes: 212 << 30,
        ignores_owners: true,
    };
    assert_eq!(
        describe(&volume),
        "volume '/Volumes/usb disk', apfs, 212 GiB free"
    );
}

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

/// The decision that is still open. `a_difference_stops_a_mount_that_only_renews_a_grant` tests
/// what it means for a command.
#[test]
fn a_renewal_stops_at_a_difference() {
    assert!(!renewal_goes_on());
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
    let mounted = say(Some(Open {
        is_mounted: true,
        grant_ends: Some(1_760_000_000),
    }));
    assert!(mounted.contains("stays mounted, and its grant ends 2025-10-09T08:53:20Z\n"));
    let suspended = say(Some(Open {
        is_mounted: false,
        grant_ends: None,
    }));
    assert!(suspended.contains("the Space is suspended\n"));
    for open in [mounted, suspended] {
        let steps = "  kleya space unmount work --offline\n  kleya space store move work\n";
        assert!(open.contains(steps), "{open}");
    }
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

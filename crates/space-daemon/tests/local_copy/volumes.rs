//! Volumes that are full, and volumes inside a workspace. Each test mounts its own, which needs a
//! name space of mounts:
//!
//! ```console
//! unshare --map-root-user --mount cargo nextest run -p space-daemon \
//!     --run-ignored only -E 'test(needs_a_mount)'
//! ```

use super::local_copy_support::*;
use nix::mount::{mount, umount, MsFlags};
use space_core::{local_copy::CopyProblemReason, SpaceError};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

fn mount_memory(at: &Path, options: &str) {
    let kind = Some("tmpfs");
    mount(Some("test"), at, kind, MsFlags::empty(), Some(options)).unwrap();
}

/// Write until the volume of `path` is full.
fn fill(path: &Path) {
    let mut file = File::create(path).unwrap();
    let mut piece = vec![1_u8; 1 << 20];
    while !piece.is_empty() {
        if file.write_all(&piece).is_err() {
            piece.truncate(piece.len() / 2);
        }
    }
}

/// Bytes that do not get smaller.
fn noise(seed: u64, bytes: usize) -> Vec<u8> {
    let mut data = vec![0; bytes];
    let mut hasher = blake3::Hasher::new();
    hasher
        .update(&seed.to_le_bytes())
        .finalize_xof()
        .fill(&mut data);
    data
}

#[test]
#[ignore = "mounts file systems"]
fn needs_a_mount_what_is_mounted_in_a_workspace_is_named_and_left_alone() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/covered/stored", "1");
    copy.write("ws/dev/other", "1");
    copy.settled_pass();
    let covered = copy.at("ws/dev/covered");
    mount_memory(&covered, "size=1m");
    fs::write(covered.join("not ours"), "x").unwrap();
    fs::remove_file(copy.at("ws/dev/other")).unwrap();

    let report = copy.pass();
    let expected = [(CopyProblemReason::OtherMount, "ws/dev/covered")];
    assert_eq!(problems(&report), expected);
    let stored = copy.stored(&dev());
    assert_eq!(stored["covered/stored"], Stored::text("1"));
    assert!(!stored.contains_key("covered/not ours"));
    assert!(!stored.contains_key("other"));

    // The end can delete neither what is mounted nor the directory below it.
    let ended = copy.runtime.block_on(copy.vfs.store().synced());
    ended.unwrap();
    let place = copy.trees.remove(&dev()).unwrap();
    let ended = space_daemon::local_copy::end::end_tree(&copy.vfs, &copy.disk(), &dev(), &place);
    let left = copy.at(".kleya/ended/ws/dev/covered");
    let left = if left.exists() { left } else { covered };
    assert_eq!(fs::read(left.join("not ours")).unwrap(), b"x", "{ended:?}");
    umount(&left).unwrap();
}

#[test]
#[ignore = "mounts file systems"]
fn needs_a_mount_a_program_that_fills_the_volume_costs_no_content() {
    let dir = disk_dir();
    mount_memory(dir.path(), "size=256m");
    let mut copy = Copy::with_repository(dir.path());
    for i in 0..20_u64 {
        copy.write(&format!("ws/dev/file{i}"), noise(i, 200_000));
    }
    copy.settled_pass();
    let before = copy.stored(&dev());

    for i in 0..20_u64 {
        copy.write(&format!("ws/dev/file{i}"), noise(100 + i, 200_000));
        fs::rename(
            copy.at(&format!("ws/dev/file{i}")),
            copy.at(&format!("ws/dev/new{i}")),
        )
        .unwrap();
    }
    let on_disk = copy.on_disk(&dev());
    fill(&copy.at("full"));
    let mut failures = 0;
    for _ in 0..3 {
        let ended = copy.try_pass(space_core::local_copy::PassPurpose::Awaited);
        failures += u32::from(ended.is_err());
        // Each file is there as it was or as it is, under its old name or its new one.
        let stored = copy.stored(&dev());
        for i in 0..20 {
            let old = stored.get(&format!("file{i}"));
            let new = stored.get(&format!("new{i}"));
            let is_old = old == before.get(&format!("file{i}"));
            assert!(is_old || new == on_disk.get(&format!("new{i}")), "file{i}");
        }
    }
    assert!(failures > 0, "the volume was not full");
    fs::remove_file(copy.at("full")).unwrap();
    copy.settled_pass();
    copy.assert_same();
    drop(copy);
    umount(dir.path()).unwrap();
}

#[test]
#[ignore = "mounts file systems"]
fn needs_a_mount_copying_in_to_a_volume_that_fills_up_shows_no_part() {
    let dir = disk_dir();
    mount_memory(dir.path(), "size=256m");
    let mut copy = Copy::new(dir.path());
    copy.place(&dev()).unwrap();
    for i in 0..10_u64 {
        copy.write(&format!("ws/dev/file{i}"), noise(i, 1 << 20));
    }
    copy.settled_pass();
    let before = copy.on_disk(&dev());
    assert_eq!(copy.end(&dev()), [""; 0]);

    fill(&copy.at("full"));
    let err = copy.place(&dev()).unwrap_err();
    assert!(
        matches!(err, SpaceError::Io(_) | SpaceError::Storage { .. }),
        "{err:?}"
    );
    assert!(!copy.at("ws/dev").exists());
    fs::remove_file(copy.at("full")).unwrap();
    copy.place(&dev()).unwrap();
    assert_eq!(copy.on_disk(&dev()), before);
    copy.settled_pass();
    drop(copy);
    umount(dir.path()).unwrap();
}

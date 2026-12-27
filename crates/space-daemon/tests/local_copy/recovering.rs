//! What becomes of each tree that a daemon has left, by its state and the places where it is.

use super::local_copy_support::{dev, disk_dir, Copy, Stored};
use space_core::{
    local_copy::TreeState,
    model::{LocalCopyRecord, WorkspaceName},
    Result, SpaceError,
};
use space_daemon::local_copy::{
    place::with_open_dir,
    recover::{recover, HeldEpochs},
};
use space_nfs::DiskTree;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const EPOCH: u64 = 4;
const LOST: &str = "ws/.quarantine/dev@epoch-4";
const ENDED: &str = ".kleya/ended/ws/dev";
const NEW: &str = ".kleya/new/ws/dev";

/// A copy whose workspace has the file `a` in the store, and an edit that no pass has read.
struct Left {
    dir: super::disk_support::DiskDir,
    copy: Copy,
}

impl Left {
    fn new() -> Self {
        let dir = disk_dir();
        let mut copy = Copy::new(dir.path());
        copy.place(&dev()).unwrap();
        copy.write("ws/dev/a", "stored");
        copy.settled_pass();
        copy.write("ws/dev/edit", "edit");
        Self { dir, copy }
    }

    /// Note `states` one after the other, as the daemon does.
    fn with(states: &[Option<TreeState>]) -> Self {
        let left = Self::new();
        for state in states {
            left.copy.vfs.set_disk_tree(&dev(), *state).unwrap();
        }
        left
    }

    /// Move a directory of the copy, for which its owner opens those around it.
    fn rename(&self, from: &str, to: &str) {
        let disk = self.copy.disk();
        for (end, _) in to.match_indices('/') {
            let made = with_open_dir(&disk, "", || {
                with_open_dir(&disk, "ws", || disk.ensure_dir(&to[..end]))
            });
            made.unwrap();
        }
        with_open_dir(&disk, "ws", || disk.rename(from, to)).unwrap();
    }

    fn record(&self) -> LocalCopyRecord {
        LocalCopyRecord::read(self.dir.path()).unwrap().unwrap()
    }

    fn recover_with(&self, held: &HeldEpochs) -> Result<Option<BTreeMap<DiskTree, String>>> {
        recover(&self.copy.vfs, self.dir.path(), &self.record(), held)
    }

    fn recover(&self) -> Result<Option<BTreeMap<DiskTree, String>>> {
        self.recover_with(&held())
    }

    fn at(&self, path: &str) -> PathBuf {
        self.copy.at(path)
    }

    /// The edit is among the files that were set aside, and the file that the store has is gone.
    fn assert_only_edit_is_kept(&self) {
        assert!(is_edit(&self.at(".kleya/ended/kept-1/edit")));
        assert!(!self.at("ws/dev").exists() && !self.at(ENDED).exists());
        assert!(!self.at(".kleya/ended/kept-1/a").exists(), "it is stored");
    }
}

fn held() -> HeldEpochs {
    HeldEpochs::from([(WorkspaceName::new("dev").unwrap(), EPOCH)])
}

fn only(path: &str) -> BTreeMap<DiskTree, String> {
    BTreeMap::from([(dev(), path.to_owned())])
}

fn nothing() -> BTreeMap<DiskTree, String> {
    BTreeMap::new()
}

const PLACED: Option<TreeState> = Some(TreeState::Placed);
const LOST_STATE: Option<TreeState> = Some(TreeState::Lost);
const ENDED_STATE: Option<TreeState> = Some(TreeState::Ended);

#[test]
fn files_that_are_in_their_place_are_read_from_there() {
    let left = Left::new();
    assert_eq!(left.recover().unwrap(), Some(only("ws/dev")));
    assert_eq!(left.copy.state(&dev()), PLACED);
    assert_eq!(fs::read(left.at("ws/dev/edit")).unwrap(), b"edit");
}

#[test]
fn files_that_were_not_yet_in_their_place_are_written_again() {
    let left = Left::with(&[ENDED_STATE, None, Some(TreeState::New)]);
    left.rename("ws/dev", NEW);
    assert_eq!(left.recover().unwrap(), Some(nothing()));
    assert_eq!(left.copy.state(&dev()), None);
    assert!(!left.at(NEW).exists());
    assert_eq!(left.copy.stored(&dev())["a"], Stored::text("stored"));
}

#[test]
fn a_rename_that_was_the_last_step_is_noted() {
    let left = Left::with(&[ENDED_STATE, None, Some(TreeState::New)]);
    assert_eq!(left.recover().unwrap(), Some(only("ws/dev")));
    assert_eq!(left.copy.state(&dev()), PLACED);
}

#[test]
fn a_lost_workspace_goes_to_quarantine_and_is_read_there() {
    let left = Left::with(&[LOST_STATE]);
    assert_eq!(left.recover().unwrap(), Some(only(LOST)));
    assert!(!left.at("ws/dev").exists());
    // The next daemon finds it there.
    assert_eq!(left.recover().unwrap(), Some(only(LOST)));
    assert_eq!(fs::read(left.at(LOST).join("edit")).unwrap(), b"edit");
    assert_eq!(left.copy.state(&dev()), LOST_STATE);
}

#[test]
fn a_workspace_that_this_host_does_not_hold_any_more_ends() {
    for states in [&[][..], &[LOST_STATE], &[ENDED_STATE]] {
        let left = Left::with(states);
        assert_eq!(
            left.recover_with(&HeldEpochs::new()).unwrap(),
            Some(nothing())
        );
        left.assert_only_edit_is_kept();
        assert_eq!(left.copy.state(&dev()), None);
    }
}

#[test]
fn an_end_that_was_cut_short_goes_on_from_each_place() {
    for place in ["ws/dev", LOST, ENDED] {
        let left = Left::with(&[ENDED_STATE]);
        if place != "ws/dev" {
            left.rename("ws/dev", place);
        }
        assert_eq!(left.recover().unwrap(), Some(nothing()), "{place}");
        left.assert_only_edit_is_kept();
        assert_eq!(left.copy.state(&dev()), None);
    }
    // Only the note was still to be removed.
    let left = Left::with(&[ENDED_STATE]);
    left.rename("ws/dev", "ws/other");
    assert_eq!(left.recover().unwrap(), Some(nothing()));
    assert_eq!(left.copy.state(&dev()), None);
}

#[test]
fn files_that_were_deleted_meanwhile_delete_nothing_from_the_store() {
    for states in [&[][..], &[LOST_STATE]] {
        let left = Left::with(states);
        left.rename("ws/dev", "ws/other");
        assert_eq!(left.recover().unwrap(), Some(nothing()));
        assert_eq!(left.copy.state(&dev()), None);
        assert_eq!(left.copy.stored(&dev())["a"], Stored::text("stored"));
    }
}

#[test]
fn a_workspace_in_two_places_is_not_touched() {
    let left = Left::new();
    left.rename("ws/dev", LOST);
    with_open_dir(&left.copy.disk(), "ws", || {
        fs::create_dir(left.at("ws/dev"))
    })
    .unwrap();
    let refused = left.recover().unwrap_err();
    assert!(
        matches!(&refused, SpaceError::Validation { reason } if reason.contains("'ws/dev'")),
        "{refused}"
    );
    assert_eq!(left.copy.state(&dev()), PLACED);
    assert_eq!(fs::read(left.at(LOST).join("edit")).unwrap(), b"edit");
    // It goes on once the user has moved one of them away.
    fs::remove_dir(left.at("ws/dev")).unwrap_err();
    with_open_dir(&left.copy.disk(), "ws", || {
        fs::remove_dir(left.at("ws/dev"))
    })
    .unwrap();
    left.rename(LOST, "ws/dev");
    assert_eq!(left.recover().unwrap(), Some(only("ws/dev")));
}

#[test]
fn after_another_boot_every_tree_is_copied_in_anew_and_what_differs_stays() {
    for (states, place) in [
        (&[][..], "ws/dev"),
        (&[ENDED_STATE, None, Some(TreeState::New)], "ws/dev"),
        (&[LOST_STATE], LOST),
        (&[ENDED_STATE], ENDED),
    ] {
        let left = Left::with(states);
        if place != "ws/dev" {
            left.rename("ws/dev", place);
        }
        let was = left.record();
        let boot_id = "00000000-0000-4000-8000-000000000000".to_owned();
        let old = LocalCopyRecord {
            boot_id,
            ..was.clone()
        };
        let found = recover(&left.copy.vfs, left.dir.path(), &old, &held());
        assert_eq!(found.unwrap(), Some(nothing()), "{place}");
        assert!(is_edit(&left.at(".kleya/ended/kept-1/edit")));
        assert!(!left.at("ws/dev").exists());
        assert_eq!(left.copy.state(&dev()), None);
        assert_eq!(left.record(), was, "only its boot is another one");
    }
}

#[test]
fn a_copy_that_was_deleted_is_forgotten() {
    let left = Left::with(&[LOST_STATE]);
    let record = left.record();
    let away = left.dir.path().join("away");
    fs::rename(&record.path, &away).unwrap();
    assert_eq!(left.recover().unwrap(), None);
    assert_eq!(left.copy.state(&dev()), None);
    assert!(LocalCopyRecord::read(left.dir.path()).unwrap().is_none());
    assert!(is_edit(&away.join("ws/dev/edit")));
    assert_eq!(left.copy.stored(&dev())["a"], Stored::text("stored"));
}

fn is_edit(path: &Path) -> bool {
    fs::read(path).is_ok_and(|found| found == b"edit")
}

#[test]
fn a_directory_of_workspaces_that_is_gone_is_made_again() {
    let left = Left::with(&[ENDED_STATE]);
    left.rename("ws/dev", ENDED);
    with_open_dir(&left.copy.disk(), "", || fs::remove_dir(left.at("ws"))).unwrap();
    assert_eq!(left.recover().unwrap(), Some(nothing()));
    let mode = fs::metadata(left.at("ws")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
}

/// The daemon opens a directory for each step of its own, and can end before it closes it.
#[test]
fn directories_that_were_left_open_are_closed_again() {
    let left = Left::with(&[LOST_STATE]);
    left.rename("ws/dev", LOST);
    let mode = |path: &str| {
        let found = fs::metadata(left.at(path)).unwrap();
        found.permissions().mode() & 0o777
    };
    let dirs = [("", 0o500), ("ws", 0o555), ("ws/.quarantine", 0o555)];
    for (dir, closed) in dirs {
        let open = fs::Permissions::from_mode(closed | 0o200);
        fs::set_permissions(left.at(dir), open).unwrap();
    }
    assert_eq!(left.recover().unwrap(), Some(only(LOST)));
    for (dir, closed) in dirs {
        assert_eq!(mode(dir), closed, "'{dir}'");
    }
}

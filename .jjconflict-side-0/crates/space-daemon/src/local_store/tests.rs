#![allow(clippy::unwrap_used)]

use super::*;
use space_core::model::{Blake3Digest, KeyId, WorkspaceName};
use space_nfs::{
    crash::CRASH_AT_VAR,
    storage::{EditMark, Room},
    ChunkOrigin,
};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

const CACHE_BYTES: u64 = 1024 * 1024;
const ID: SpaceId = SpaceId::from_digest(Blake3Digest::from_bytes([1; 32]));
const OTHER_ID: SpaceId = SpaceId::from_digest(Blake3Digest::from_bytes([2; 32]));

fn keys(seed: u8) -> SpaceDomainKeys {
    SpaceDomainKeys::derive_from_master(&[seed; 32], KeyId::FIRST)
}

fn dir_in(state: &Path) -> StoreDir {
    StoreDir::new(state, &SpaceName::new("alpha").unwrap())
}

fn open(dir: &StoreDir) -> OpenedStore {
    dir.open(ID, &keys(7), CACHE_BYTES).unwrap()
}

fn refusal(opened: Result<OpenedStore>) -> String {
    opened.map(|opened| opened.is_new).unwrap_err().to_string()
}

/// Make the store hold something, as a file system that has been mounted would.
fn use_store(local: &LocalStore) {
    local.begin_use().unwrap();
    let mut tx = local.store().begin(Room::Free).unwrap();
    let root = space_nfs::storage::StoredInode::new(
        space_nfs::storage::ROOT_INO,
        space_nfs::proto::FType3::Dir,
        0o755,
        (0, 0),
        1,
    );
    tx.put_inode(&root).unwrap();
    tx.commit().unwrap();
}

fn edit(local: &LocalStore, value: &[u8]) {
    let mark = EditMark::Workspace(WorkspaceName::new("dev").unwrap());
    let mut tx = local.store().begin(Room::Free).unwrap();
    tx.put_meta("edit", value).unwrap();
    tx.update_edits(|edits| edits.mark(&mark)).unwrap();
    tx.commit().unwrap();
}

/// Everything below `path`, to see that nothing has been touched. The reserved space holds
/// nothing, and any opening may use it.
fn content(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![path.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if !path.ends_with("reserve") {
                found.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    found
}

#[test]
fn a_store_goes_on_with_its_edits_and_its_salt() {
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    assert!(!dir.has_store());
    assert_eq!(dir.record().unwrap(), None);
    let first = open(&dir);
    assert!(first.is_new);
    use_store(&first.local);
    edit(&first.local, b"unsaved");
    let record = dir.record().unwrap().unwrap();
    assert!(!record.flushed && record.space_id == ID);
    drop(first);

    let again = open(&dir);
    assert!(!again.is_new);
    let edit = again.local.store().get_meta("edit").unwrap();
    assert_eq!(edit.as_deref(), Some(&b"unsaved"[..]));
    assert_eq!(dir.record().unwrap().unwrap(), record);
    drop(again);

    // A new store has another salt, so it never uses a key again.
    dir.delete().unwrap();
    assert!(!dir.has_store() && !dir.path().exists());
    dir.delete().unwrap();
    use_store(&open(&dir).local);
    let new = dir.record().unwrap().unwrap();
    assert_ne!(new.local_disk_salt_b64, record.local_disk_salt_b64);
}

#[test]
fn what_an_interrupted_creation_or_deletion_leaves_is_no_store() {
    type Leave = fn(&StoreDir);
    let left: [(&str, Leave); 2] = [
        ("an empty directory", |dir| {
            fs::create_dir_all(dir.path()).unwrap();
        }),
        ("a database without a record", |dir| {
            use_store(&open(dir).local);
            fs::remove_file(dir.path().join(LOCAL_STORE_RECORD_FILE)).unwrap();
        }),
    ];
    for (what, make) in left {
        let state = tempfile::tempdir().unwrap();
        let dir = dir_in(state.path());
        make(&dir);
        assert!(!dir.has_store(), "{what}");
        dir.check_space(&OTHER_ID).unwrap();
        let opened = open(&dir);
        assert!(opened.is_new, "{what}");
        assert_eq!(opened.local.store().get_meta("edit").unwrap(), None);
        use_store(&opened.local);
        assert!(dir.has_store(), "{what}");
    }
}

#[test]
fn a_store_that_cannot_be_used_is_left_as_it_is() {
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    let opened = open(&dir);
    use_store(&opened.local);
    edit(&opened.local, b"unsaved");
    opened.local.seal().unwrap();
    drop(opened);
    let path = dir.path().display().to_string();
    let record_path = dir.path().join(LOCAL_STORE_RECORD_FILE);
    let record = fs::read(&record_path).unwrap();

    let before = content(&dir.path());
    let other = refusal(dir.open(OTHER_ID, &keys(7), CACHE_BYTES));
    assert!(other.contains("another Space"), "{other}");
    assert!(dir.check_space(&OTHER_ID).is_err());
    dir.check_space(&ID).unwrap();
    let wrong_key = refusal(dir.open(ID, &keys(8), CACHE_BYTES));
    assert!(wrong_key.contains("the key of this Space"), "{wrong_key}");
    for message in [other, wrong_key] {
        assert!(message.contains(&path), "{message}");
        assert!(message.contains("--discard"), "{message}");
    }
    let text = String::from_utf8(record.clone()).unwrap();
    for damaged in [
        text.replace("\"version\":1", "\"version\":2"),
        text.replace("\"flushed\":false", "\"flushed\":\"no\""),
        text[..text.len() / 2].to_owned(),
        String::new(),
    ] {
        assert_ne!(damaged, text);
        fs::write(&record_path, &damaged).unwrap();
        let message = refusal(dir.open(ID, &keys(7), CACHE_BYTES));
        assert!(message.contains(&path), "{message}");
        assert!(dir.has_store(), "{damaged}");
        assert_eq!(fs::read_to_string(&record_path).unwrap(), damaged);
    }
    fs::write(&record_path, record).unwrap();
    assert_eq!(content(&dir.path()), before);

    // With its own key it is still whole.
    let edit = open(&dir).local.store().get_meta("edit").unwrap();
    assert_eq!(edit.as_deref(), Some(&b"unsaved"[..]));
}

/// `--state-dir` may be a relative path, and nothing need be readable above it.
#[test]
fn the_names_of_a_store_can_be_synced_wherever_it_is() {
    let state = tempfile::tempdir().unwrap();
    sync_names_of(&state.path().join("alpha")).unwrap();
    // Tests run in the directory of their crate.
    sync_names_of(Path::new("tests/collection/store")).unwrap();
    for missing in ["tests/none/store", "none/none/store"] {
        assert!(sync_names_of(Path::new(missing)).is_err());
    }
}

#[test]
fn a_store_without_its_database_is_not_replaced() {
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    use_store(&open(&dir).local);
    for path in content(&dir.path()).into_keys() {
        if path.extension().is_some_and(|kind| kind == "redb") {
            fs::remove_file(path).unwrap();
        }
    }
    let before = content(&dir.path());
    let message = refusal(dir.open(ID, &keys(7), CACHE_BYTES));
    assert!(message.contains("database is missing"), "{message}");
    assert_eq!(content(&dir.path()), before);
    assert!(dir.has_store());
}

#[test]
fn a_damaged_database_is_left_as_it_is() {
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    use_store(&open(&dir).local);
    let databases = content(&dir.path());
    let database = databases.keys().find(|path| path.ends_with("meta.redb"));
    let database = database.unwrap();
    fs::write(database, vec![0x5A; databases[database].len()]).unwrap();
    let before = content(&dir.path());
    let message = refusal(dir.open(ID, &keys(7), CACHE_BYTES));
    assert!(message.contains("--discard"), "{message}");
    assert_eq!(content(&dir.path()), before);
    assert!(dir.has_store());
    dir.delete().unwrap();
    assert!(open(&dir).is_new);
}

/// Edits are deleted with the whole store or not at all, and what is left is no store.
#[test]
fn a_store_that_cannot_be_deleted_says_so() {
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    use_store(&open(&dir).local);
    let upper = dir.path().join("upper");
    fs::write(upper.join("extent"), b"edit").unwrap();
    let allow = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(&dir.path(), 0o500);
    assert!(dir.delete().is_err());
    assert!(dir.has_store() && upper.join("extent").exists());

    allow(&dir.path(), 0o700);
    allow(&upper, 0o500);
    assert!(dir.delete().is_err());
    assert!(!dir.has_store() && upper.exists());

    allow(&upper, 0o700);
    assert!(open(&dir).is_new);
    assert!(!upper.join("extent").exists());
}

#[test]
fn a_locked_store_tells_whether_it_may_hold_unflushed_edits() {
    let state = tempfile::tempdir().unwrap();
    let dir = dir_in(state.path());
    let flushed = || dir.record().unwrap().unwrap().flushed;
    let local = open(&dir).local;
    use_store(&local);
    assert!(!flushed(), "an open store can get edits at any time");
    local.seal().unwrap();
    assert!(flushed() && local.store().is_locked());
    local.seal().unwrap();
    assert!(flushed());

    local.unlock(&keys(7)).unwrap();
    local.begin_use().unwrap();
    assert!(!flushed());
    edit(&local, b"unsaved");
    local.seal().unwrap();
    assert!(!flushed());

    // A commit attestation that waits for its upload is as good as an edit.
    local.unlock(&keys(7)).unwrap();
    let mut tx = local.store().begin(Room::Free).unwrap();
    let dev = WorkspaceName::new("dev").unwrap();
    tx.update_edits(|edits| edits.forget(&dev)).unwrap();
    tx.commit().unwrap();
    local.store().put_journal("commit", b"signature").unwrap();
    local.seal().unwrap();
    assert!(!flushed());
    local.unlock(&keys(7)).unwrap();
    local.store().remove_journal("commit").unwrap();

    // Cached chunks do not stay in a retained store.
    let chunk = Blake3Digest::hash(b"chunk");
    local
        .store()
        .put_cached_chunk(&chunk, b"chunk", ChunkOrigin::Read)
        .unwrap();
    local.seal().unwrap();
    assert!(flushed());
    local.retain();
    assert!(local.unlock(&keys(8)).is_err());
    local.unlock(&keys(7)).unwrap();
    assert_eq!(local.store().get_cached_chunk(&chunk).unwrap(), None);
}

mod moves;
mod places;

const CHILD_VAR: &str = "KLEYA_TEST_STORE_CHILD";

/// Runs in a process of its own. Does nothing in an ordinary test run.
#[test]
fn crash_child() {
    let Ok(work) = std::env::var(CHILD_VAR) else {
        return;
    };
    let (what, state) = work.split_once(':').unwrap();
    let dir = dir_in(Path::new(state));
    match what {
        "create" => use_store(&open(&dir).local),
        "delete" => dir.delete().unwrap(),
        "settle" => places::settle_child(&dir),
        "move" => moves::move_child(&dir),
        "seal" => {
            let local = open(&dir).local;
            local.begin_use().unwrap();
            local.seal().unwrap();
            local.retain();
        }
        other => panic!("nothing to do for '{other}'"),
    }
}

/// Run one piece of work, and end the process with `SIGKILL` at a step of it. Returns whether it
/// got to its end.
fn run_child(what: &str, state: &Path, crash_at: u64) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "local_store::tests::crash_child"])
        .env(CHILD_VAR, format!("{what}:{}", state.display()))
        .env(CRASH_AT_VAR, crash_at.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    let is_killed = ended.signal() == Some(9);
    assert!(ended.success() || is_killed, "{what} {crash_at}: {ended}");
    ended.success()
}

/// Crash at each step of `what` in a state directory made by `prepare`, and look at what is left.
/// Returns the number of steps.
fn at_every_step(what: &str, prepare: impl Fn(&StoreDir), check: impl Fn(&StoreDir, u64)) -> u64 {
    for step in 1.. {
        let state = tempfile::tempdir().unwrap();
        let dir = dir_in(state.path());
        prepare(&dir);
        if run_child(what, state.path(), step) {
            return step - 1;
        }
        check(&dir, step);
    }
    0
}

#[test]
fn a_crash_while_a_store_is_created_leaves_none_or_an_empty_one() {
    let steps = at_every_step(
        "create",
        |_| {},
        |dir, step| {
            let opened = open(dir);
            assert_eq!(opened.local.store().get_meta("edit").unwrap(), None);
            use_store(&opened.local);
            edit(&opened.local, b"later");
            drop(opened);
            assert!(!open(dir).is_new, "after a crash at {step}");
        },
    );
    assert!(steps >= 4, "{steps} steps");
}

#[test]
fn a_crash_while_a_store_is_deleted_leaves_all_of_it_or_none() {
    let prepare = |dir: &StoreDir| {
        let local = open(dir).local;
        use_store(&local);
        edit(&local, b"unsaved");
    };
    let steps = at_every_step("delete", prepare, |dir, step| {
        // The first step is after the record is gone, so nothing counts as a store any more.
        assert!(!dir.has_store(), "after a crash at {step}");
        assert!(open(dir).is_new);
    });
    assert!(steps >= 2, "{steps} steps");
}

#[test]
fn a_crash_while_a_store_is_closed_loses_no_edit_and_no_warning() {
    let prepare = |dir: &StoreDir| {
        let local = open(dir).local;
        use_store(&local);
        edit(&local, b"unsaved");
        local.seal().unwrap();
    };
    let steps = at_every_step("seal", prepare, |dir, step| {
        let record = dir.record().unwrap().unwrap();
        assert!(!record.flushed, "after a crash at {step}");
        let opened = open(dir);
        assert!(!opened.is_new);
        let edit = opened.local.store().get_meta("edit").unwrap();
        assert_eq!(edit.as_deref(), Some(&b"unsaved"[..]), "at {step}");
        let edits = opened.local.store().edits().unwrap();
        assert_eq!(edits.unflushed().count(), 1);
    });
    assert!(steps >= 4, "{steps} steps");
}

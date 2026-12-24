use super::*;
use crate::{
    proto::FType3,
    storage::{
        disk::power::{Dice, Recording, SlowDisk},
        EncryptedLocalStore, Room, StoredInode, DATABASE_FILE, EXTENTS_DIR,
    },
    volume::is_out_of_space,
};
use space_core::limits::LOCAL_EXTENT_BYTES;
use std::{
    collections::VecDeque,
    fs,
    future::Future,
    pin::{pin, Pin},
    sync::atomic::{AtomicU64, Ordering::SeqCst},
    task::{Context, Waker},
};

const KEY: [u8; 32] = [7; 32];
const NEVER: Duration = Duration::from_secs(100_000);
const FILES: u64 = 4;

fn open(dir: &Path) -> EncryptedLocalStore {
    EncryptedLocalStore::open(dir, KEY, 1 << 20).unwrap()
}

/// A store that is synced only when it is asked to be, or when there is much to sync.
fn patient_store(dir: &Path) -> EncryptedLocalStore {
    // A new database has another name until it is complete.
    drop(open(dir));
    let store = open(dir);
    store.stable.state().delay = NEVER;
    store.sync().unwrap();
    store
}

/// Change a file and the number of the last change, in one transaction.
fn write(store: &EncryptedLocalStore, ino: u64, content: &[u8], number: u64) -> Change {
    let mut tx = store.begin(Room::Free).unwrap();
    let mut inode = StoredInode::new(ino, FType3::Reg, 0o644, (0, 0), number);
    inode.has_extents = true;
    inode.size = content.len() as u64;
    tx.put_inode(&inode).unwrap();
    tx.truncate_extents(ino, inode.size).unwrap();
    tx.write_extents(ino, 0, content).unwrap();
    tx.put_meta("number", &number.to_be_bytes()).unwrap();
    tx.commit_unsynced().unwrap()
}

fn remove(store: &EncryptedLocalStore, ino: u64, number: u64) {
    let mut tx = store.begin(Room::Reserve).unwrap();
    tx.delete_inode(ino).unwrap();
    tx.put_meta("number", &number.to_be_bytes()).unwrap();
    tx.commit_unsynced().unwrap();
}

fn number(store: &EncryptedLocalStore) -> u64 {
    let raw = store.get_meta("number").unwrap();
    raw.map_or(0, |raw| u64::from_be_bytes(raw.try_into().unwrap()))
}

fn read(store: &EncryptedLocalStore, ino: u64) -> Option<Vec<u8>> {
    let inode = store.get_inode(ino).unwrap()?;
    let read = store.read_upper_range(ino, 0, usize::MAX, inode.size);
    Some(read.unwrap())
}

fn extent_files(store: &EncryptedLocalStore) -> usize {
    fs::read_dir(store.upper_dir()).unwrap().count()
}

fn record(dir: &Path) -> Recording {
    let extents = fs::read_dir(dir.join(EXTENTS_DIR)).unwrap();
    let mut files: Vec<_> = extents.map(|file| file.unwrap().path()).collect();
    files.push(dir.join(DATABASE_FILE));
    Recording::start(dir, &files)
}

/// Whatever the power failure keeps of what was not synced, the store opens, and it is as some
/// change has left it that is no older than the last one that was promised.
#[test]
fn a_power_failure_loses_whole_changes_from_the_end_and_none_that_was_promised() {
    let dir = tempfile::tempdir().unwrap();
    let mut dice = Dice::new(1);
    let store = Arc::new(patient_store(dir.path()));
    let recording = record(dir.path());
    let mut states = vec![BTreeMap::new()];
    // Snapshots come and go meanwhile.
    let mut pins = VecDeque::new();
    let mut promises = vec![(0, 0)];
    for number in 1..=150 {
        let mut state: BTreeMap<u64, Vec<u8>> = states.last().unwrap().clone();
        let ino = 20 + dice.below(usize::try_from(FILES).unwrap()) as u64;
        if dice.below(5) == 0 {
            remove(&store, ino, number);
            state.remove(&ino);
        } else {
            let content = vec![number.to_le_bytes()[0]; dice.below(2 * LOCAL_EXTENT_BYTES)];
            write(&store, ino, &content, number);
            state.insert(ino, content);
        }
        states.push(state);
        match dice.below(6) {
            0 => pins.push_back(store.pinned_view().unwrap().1),
            1 => drop(pins.pop_front()),
            _ => {}
        }
        if dice.below(4) == 0 {
            store.sync().unwrap();
            promises.push((recording.moment(), number));
        }
    }
    let end = recording.moment();
    let mut lost = 0;
    for _ in 0..300 {
        let moment = dice.below(end + 1);
        let after = tempfile::tempdir().unwrap();
        recording.fail_at(moment, &mut dice, after.path());
        let store = open(after.path());
        let found = number(&store);
        let kept = promises.iter().rev().find(|(at, _)| *at <= moment);
        let kept = kept.unwrap().1;
        assert!(found >= kept, "{found} is older than {kept} at {moment}");
        lost += u64::from(found == kept);
        let state = &states[usize::try_from(found).unwrap()];
        for ino in 20..20 + FILES {
            assert!(
                read(&store, ino) == state.get(&ino).cloned(),
                "{ino} at {moment}"
            );
        }
        let extents = state
            .values()
            .map(|file| file.len().div_ceil(LOCAL_EXTENT_BYTES));
        assert_eq!(extent_files(&store), extents.sum::<usize>());
        // It goes on from there.
        write(&store, 20, b"next", found + 1);
        store.sync().unwrap();
    }
    assert!(lost > 0, "no failure has lost anything");
}

/// The database names its own length, which the disk may write before or after the file has it.
#[test]
fn a_power_failure_while_the_database_grows_or_shrinks_leaves_a_store_that_opens() {
    const VALUE_BYTES: usize = 128 * 1024;
    const VALUES: u64 = 24;
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    let database_bytes = || fs::metadata(dir.path().join(DATABASE_FILE)).unwrap().len();
    let recording = record(dir.path());
    let (mut promises, mut lengths) = (vec![(0, 0)], vec![database_bytes()]);
    for number in 1..=3 * VALUES {
        // It is filled, emptied and filled again.
        let len = if number / VALUES == 1 { 0 } else { VALUE_BYTES };
        let mut tx = store.begin(Room::Free).unwrap();
        let value = vec![number.to_le_bytes()[0]; len];
        tx.put_meta(&format!("value-{}", number % VALUES), &value)
            .unwrap();
        tx.put_meta("number", &number.to_be_bytes()).unwrap();
        tx.commit_unsynced().unwrap();
        store.sync().unwrap();
        promises.push((recording.moment(), number));
        lengths.push(database_bytes());
    }
    let changes = |is_one: fn(&[u64]) -> bool| lengths.windows(2).filter(|two| is_one(two)).count();
    assert!(changes(|two| two[0] < two[1]) >= 2, "{lengths:?}");
    assert!(changes(|two| two[0] > two[1]) >= 1, "{lengths:?}");
    let mut dice = Dice::new(3);
    for _ in 0..200 {
        let moment = dice.below(recording.moment() + 1);
        let after = tempfile::tempdir().unwrap();
        recording.fail_at(moment, &mut dice, after.path());
        let found = number(&open(after.path()));
        let kept = promises.iter().rev().find(|(at, _)| *at <= moment);
        assert!(found >= kept.unwrap().1, "{found} is too old at {moment}");
    }
}

#[test]
fn a_power_failure_keeps_what_each_of_several_writers_was_promised() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    let recording = record(dir.path());
    let promises = Mutex::new(vec![]);
    std::thread::scope(|scope| {
        for ino in 20..20 + FILES {
            let (store, recording, promises) = (&store, &recording, &promises);
            scope.spawn(move || {
                for round in 1..=25_u8 {
                    let change = write(store, ino, &[round; 100], ino);
                    if round % 3 != 0 {
                        store.stable.sync_to(change).unwrap();
                        let promise = (recording.moment(), ino, round);
                        promises.lock().unwrap().push(promise);
                    }
                }
            });
        }
    });
    let (promises, mut dice) = (promises.into_inner().unwrap(), Dice::new(2));
    for _ in 0..200 {
        let moment = dice.below(recording.moment() + 1);
        let after = tempfile::tempdir().unwrap();
        recording.fail_at(moment, &mut dice, after.path());
        let store = open(after.path());
        for ino in 20..20 + FILES {
            let own = promises
                .iter()
                .filter(|(at, of, _)| *of == ino && *at <= moment);
            let kept = own.map(|(_, _, round)| *round).max().unwrap_or(0);
            let found = read(&store, ino).map_or(0, |content| {
                assert_eq!(content, vec![content[0]; 100]);
                content[0]
            });
            assert!(found >= kept, "file {ino}: {found} is older than {kept}");
        }
    }
}

/// A replaced extent goes when no snapshot reads it any more and no durable change names it,
/// whichever comes last.
#[test]
fn an_extent_stays_for_a_snapshot_and_for_the_last_durable_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(patient_store(dir.path()));
    write(&store, 20, b"old", 1);
    store.sync().unwrap();
    let pin = store.pinned_view().unwrap().1;
    write(&store, 20, b"new", 2);
    store.sync().unwrap();
    assert_eq!((extent_files(&store), store.pinned_extents()), (2, 1));
    drop(pin);
    assert_eq!(extent_files(&store), 1, "the change is durable already");

    let pin = store.pinned_view().unwrap().1;
    write(&store, 20, b"newer", 3);
    drop(pin);
    assert_eq!((extent_files(&store), store.pinned_extents()), (2, 0));
    store.sync().unwrap();
    assert_eq!(extent_files(&store), 1);

    // Nothing durable has ever named this one.
    write(&store, 20, b"newest", 4);
    let pin = store.pinned_view().unwrap().1;
    write(&store, 20, b"last", 5);
    assert_eq!(extent_files(&store), 3);
    drop(pin);
    assert_eq!(extent_files(&store), 2);

    // On a full volume the space is free when this returns.
    let _pin = store.pinned_view().unwrap().1;
    write(&store, 20, b"full", 6);
    assert!(store.give_up_pinned());
    assert_eq!(extent_files(&store), 1);
    assert_eq!(read(&store, 20).unwrap(), b"full");
}

#[test]
fn what_no_durable_change_has_named_is_deleted_at_once_and_the_rest_with_the_next_sync() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    write(&store, 20, b"1", 1);
    write(&store, 20, b"2", 2);
    assert_eq!(extent_files(&store), 1);
    store.sync().unwrap();
    assert_eq!(store.sync_stats().extents, 1);

    write(&store, 20, b"3", 3);
    assert_eq!(extent_files(&store), 2, "a power failure can bring 2 back");
    write(&store, 20, b"4", 4);
    assert_eq!(extent_files(&store), 2);
    store.sync().unwrap();
    assert_eq!(extent_files(&store), 1);
    assert_eq!(read(&store, 20).unwrap(), b"4");

    remove(&store, 20, 5);
    assert_eq!(extent_files(&store), 1);
    store.sync().unwrap();
    assert_eq!(extent_files(&store), 0);
    let rounds = store.sync_stats().rounds;
    store.sync().unwrap();
    assert_eq!(
        store.sync_stats().rounds,
        rounds,
        "there was nothing to sync"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn everybody_who_waits_shares_a_round() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(patient_store(dir.path()));
    let before = store.sync_stats();
    let asked = Arc::new(AtomicU64::new(0));
    let mut waiting = tokio::task::JoinSet::new();
    // The first one in turn waits for this, and all others for it.
    let (holding, release) = hold_rounds(&store);
    for number in 1..=20 {
        write(&store, 20 + number, b"x", number);
        let (store, asked) = (Arc::clone(&store), Arc::clone(&asked));
        waiting.spawn(async move {
            asked.fetch_add(1, SeqCst);
            store.synced().await
        });
    }
    while asked.load(SeqCst) < 20 {
        tokio::task::yield_now().await;
    }
    assert!(waiting.try_join_next().is_none());
    release.send(()).unwrap();
    holding.join().unwrap();
    while let Some(done) = waiting.join_next().await {
        done.unwrap().unwrap();
    }
    let after = store.sync_stats();
    assert_eq!(after.changes - before.changes, 20);
    assert!(after.rounds - before.rounds <= 2, "{after:?}");
    store.synced().await.unwrap();
    assert_eq!(store.sync_stats().rounds, after.rounds);
}

/// Let no round begin until the sender is used.
fn hold_rounds(store: &Arc<EncryptedLocalStore>) -> (JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let (release, released) = std::sync::mpsc::channel();
    let (held, is_held) = std::sync::mpsc::channel();
    let store = Arc::clone(store);
    let holding = std::thread::spawn(move || {
        let _rounds = store.stable.rounds.lock().unwrap();
        held.send(()).unwrap();
        released.recv().unwrap();
    });
    is_held.recv().unwrap();
    (holding, release)
}

fn wait_for_a_round(store: &EncryptedLocalStore, before: u64) {
    let started = Instant::now();
    while store.sync_stats().rounds == before {
        assert!(started.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whoever needs the space waits for a round that is about to free it.
#[test]
fn space_is_free_when_the_round_that_frees_it_belongs_to_somebody_else() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(patient_store(dir.path()));
    write(&store, 20, b"old", 1);
    store.sync().unwrap();
    assert!(!store.free_replaced(), "nothing is replaced");
    write(&store, 20, b"new", 2);
    let before = store.sync_stats().rounds;
    // The round is stopped by a reader just before it deletes the extent.
    let reading = store.extents_in_use.read().unwrap();
    let syncing = Arc::clone(&store);
    let syncing = std::thread::spawn(move || syncing.sync().unwrap());
    wait_for_a_round(&store, before);
    assert_eq!(extent_files(&store), 2);
    let freeing = Arc::clone(&store);
    let freeing = std::thread::spawn(move || (freeing.free_replaced(), extent_files(&freeing)));
    std::thread::sleep(Duration::from_millis(20));
    drop(reading);
    assert_eq!(freeing.join().unwrap(), (true, 1));
    syncing.join().unwrap();
    assert!(!store.free_replaced());
}

#[test]
fn a_change_that_nobody_waits_for_is_synced_after_the_delay() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    let before = store.sync_stats().rounds;
    store.stable.state().delay = Duration::from_millis(1);
    write(&store, 20, b"x", 1);
    wait_for_a_round(&store, before);
    assert!(!store.stable.is_behind());
    assert_eq!(store.stable.state().waiting_since, None);
}

#[test]
fn many_changes_are_synced_without_a_delay() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    let before = store.sync_stats().rounds;
    for _ in 1..STORE_SYNC_AT_CHANGES {
        store.begin(Room::Free).unwrap().commit_unsynced().unwrap();
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(store.sync_stats().rounds, before);
    store.begin(Room::Free).unwrap().commit_unsynced().unwrap();
    wait_for_a_round(&store, before);
}

#[test]
fn a_backlog_begins_at_either_limit() {
    let state = |committed, fresh: usize, replaced: usize| State {
        committed: 7 + committed,
        durable: 7,
        fresh: (0..fresh).map(|n| (n.to_string().into(), false)).collect(),
        replaced: vec![PathBuf::new(); replaced],
        ..State::default()
    };
    for (changes, extents) in [
        (STORE_SYNC_AT_CHANGES, STORE_SYNC_AT_EXTENTS),
        (STORE_BACKLOG_CHANGES_MAX, STORE_BACKLOG_EXTENTS_MAX),
    ] {
        let has = |state: &State| state.has_backlog(changes, extents);
        assert!(!has(&state(changes - 1, 3, extents - 4)));
        assert!(has(&state(changes, 0, 0)) && has(&state(changes + 1, 0, 0)));
        assert!(has(&state(0, 3, extents - 3)) && has(&state(0, extents + 1, 0)));
    }
}

/// The disk is only once asked for a sync that has failed: it can have dropped the data.
#[tokio::test]
async fn after_a_failed_sync_nothing_is_promised_until_the_store_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    write(&store, 20, b"stable", 1);
    store.sync().unwrap();
    write(&store, 20, b"unsynced", 2);
    let unsynced = store.stable.state().fresh.keys().next().unwrap().clone();
    let content = fs::read(&unsynced).unwrap();
    fs::remove_file(&unsynced).unwrap();
    store.sync().unwrap_err();
    fs::write(&unsynced, content).unwrap();
    store.sync().unwrap_err();
    store.synced().await.unwrap_err();
    assert!(store.begin(Room::Free).is_err());
    assert_eq!(read(&store, 20).unwrap(), b"unsynced");
    drop(store);

    let store = open(dir.path());
    assert_eq!(number(&store), 1);
    assert_eq!(read(&store, 20).unwrap(), b"stable");
    assert_eq!(extent_files(&store), 1);
}

/// The daemon has few threads for all its tasks, most of which change nothing. Here is one.
#[test]
fn tasks_go_on_while_every_change_waits_for_the_disk() {
    const CHANGES: u64 = 4;
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    let runtime = runtime.worker_threads(1).enable_all().build().unwrap();
    for is_answered in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(patient_store(dir.path()));
        let hydrator = Arc::new(crate::OfflineChunkHydrator);
        let name = space_core::model::SpaceName::new("alpha").unwrap();
        let vfs = crate::SpaceVfs::new(name, store, hydrator, crate::ColdReadPolicy::default());
        let vfs = Arc::new(vfs.unwrap());
        let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
        let mkdir = move |vfs: &crate::SpaceVfs, name: &str| {
            let made = vfs.mkdir(shared, name, crate::proto::SAttr3::default());
            made.unwrap();
        };
        let (told, begun) = std::sync::mpsc::channel();
        let wait = || begun.recv_timeout(Duration::from_secs(20)).unwrap();

        let disk = SlowDisk::new(&dir.path().join(DATABASE_FILE));
        let syncing = Arc::clone(&vfs);
        let first = runtime.spawn(async move {
            if is_answered {
                // As a call of a program, which holds nothing meanwhile.
                mkdir(&syncing, "first");
                syncing.store().synced().await.unwrap();
            } else {
                // As the daemon, which has locked the metadata.
                syncing.seed_remote_dir("shared/first", 0o755).unwrap();
            }
        });
        disk.wait_for_sync();
        let changes = (0..CHANGES).map(|number| {
            let (vfs, told) = (Arc::clone(&vfs), told.clone());
            runtime.spawn(async move {
                told.send(()).unwrap();
                mkdir(&vfs, &number.to_string());
            })
        });
        let changes: Vec<_> = changes.collect();
        // Each of these needs a thread that the ones before it do not keep.
        (0..CHANGES).for_each(|_| wait());
        runtime.spawn(async move { told.send(()).unwrap() });
        wait();
        assert!(changes.iter().all(|change| !change.is_finished()));

        drop(disk);
        for done in changes.into_iter().chain([first]) {
            runtime.block_on(done).unwrap();
        }
        let entries = vfs.store().get_dirents(shared).unwrap();
        assert_eq!(entries.len() as u64, CHANGES + 1);
    }
}

/// Whoever waits for a change of its own could not undo it, and what is not synced when the store
/// is closed is lost.
#[test]
fn a_full_volume_fails_neither_a_change_that_was_made_nor_the_last_sync() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let (path, extents) = (dir.path().join(DATABASE_FILE), dir.path().join(EXTENTS_DIR));
    let (disk, db) = Disk::open(&path, extents, false).unwrap();
    let db = Arc::new(db);
    let full = |_| Err(SpaceError::Io(io::ErrorKind::StorageFull.into()));
    let stable = Stable::start(Arc::clone(&db), disk, Arc::default(), Box::new(full)).unwrap();
    stable.state().delay = NEVER;
    let table = redb::TableDefinition::<u64, u64>::new("test");
    let change = || {
        let mut tx = db.begin_write().unwrap();
        tx.set_durability(Durability::None);
        tx.open_table(table).unwrap().insert(1, 2).unwrap();
        let change = stable.note(Vec::new());
        tx.commit().unwrap();
        change
    };
    let first = change();
    assert!(is_out_of_space(&stable.sync().unwrap_err()));
    stable.check().unwrap();
    assert!(!stable.is_durable(first));
    stable.sync_to(first).unwrap();
    assert!(stable.is_durable(first));
    let last = change();
    let end = Arc::clone(&stable.core);
    drop(stable);
    assert!(end.is_durable(last));
    assert_eq!(end.holding_up.borrow().now, 0);
}

/// Others who never leave a pause between their rounds do not keep a change from its turn.
#[test]
fn a_change_waits_for_no_more_than_one_round_before_it_begins() {
    fn has_ended(wait: Pin<&mut impl Future<Output = ()>>) -> bool {
        wait.poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    }
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    assert!(has_ended(pin!(store.until_free())));
    let first = HoldsUp::new(&store.stable);
    let mut waiting = pin!(store.until_free());
    assert!(!has_ended(waiting.as_mut()));
    let second = HoldsUp::new(&store.stable);
    assert!(!has_ended(waiting.as_mut()));
    drop(first);
    assert!(has_ended(waiting.as_mut()));
    assert!(!has_ended(pin!(store.until_free())));
    drop(second);
    assert!(has_ended(pin!(store.until_free())));
}

#[test]
fn closing_a_store_keeps_every_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = patient_store(dir.path());
    write(&store, 20, &vec![1; 2 * LOCAL_EXTENT_BYTES], 1);
    drop(store);
    let store = open(dir.path());
    assert_eq!(number(&store), 1);
    assert_eq!(read(&store, 20).unwrap(), vec![1; 2 * LOCAL_EXTENT_BYTES]);
}

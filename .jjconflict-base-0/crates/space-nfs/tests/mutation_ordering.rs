//! Changes of a file while its remote content is on the way, and changes that meet each other.
//!
//! Requests are polled by hand, so each test decides in which order they go on.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use async_trait::async_trait;
use space_core::{
    crypto::random_bytes,
    merkle::build_file_entry,
    model::{Blake3Digest, SpaceName, WorkspaceName},
    Result,
};
use space_nfs::{
    limits::CREATE_ATTEMPTS_MAX,
    proto::{CreateHow3, FAttr3, NfsStat3, NfsTime3, SAttr3},
    vfs::Staged,
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, NfsServer, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    future::{poll_fn, Future},
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier, Mutex,
    },
    task::{Context, Poll, Waker},
    thread::JoinHandle,
    time::Duration,
};
use support::{endpoints, private_dir, Attrs, RpcClient};
use tokio::sync::Semaphore;

const PATH: &str = "ws/dev/data.bin";
/// Longest wait for something that has to happen.
const PATIENCE: Duration = Duration::from_secs(20);

/// Chunk source that answers one fetch for each permit, in the order in which they were asked.
struct GatedHydrator {
    chunks: Mutex<BTreeMap<Blake3Digest, Vec<u8>>>,
    gate: Semaphore,
    asked: AtomicUsize,
}

#[async_trait]
impl ChunkHydrator for GatedHydrator {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        Ok(self.chunks.lock().unwrap().get(digest).cloned())
    }
}

/// A Space whose leased workspace `dev` holds remote files.
struct Fixture {
    _dir: tempfile::TempDir,
    source: Arc<GatedHydrator>,
    vfs: Arc<SpaceVfs>,
    workspace: WorkspaceName,
}

/// Bytes of a file that is stored as one chunk. Each `seed` gives others.
fn content(seed: u8) -> Vec<u8> {
    let mut bytes = vec![0; 40_000];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

impl Fixture {
    fn new() -> Self {
        let dir = private_dir();
        let state = dir.path().join("state");
        let store = EncryptedLocalStore::open(&state, random_bytes().unwrap(), 1 << 20).unwrap();
        let source = Arc::new(GatedHydrator {
            chunks: Mutex::new(BTreeMap::new()),
            gate: Semaphore::new(0),
            asked: AtomicUsize::new(0),
        });
        let hydrator = Arc::clone(&source) as Arc<dyn ChunkHydrator>;
        let name = SpaceName::new("docs").unwrap();
        // A fetch that finds nothing is not tried again.
        let policy = ColdReadPolicy {
            jukebox_window: PATIENCE,
            timeout_window: PATIENCE,
        };
        let vfs = Arc::new(SpaceVfs::new(name, Arc::new(store), hydrator, policy).unwrap());
        let workspace = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&workspace).unwrap();
        Self {
            _dir: dir,
            source,
            vfs,
            workspace,
        }
    }

    /// Put a remote file at [`PATH`], in place of the one that is there.
    fn seed(&self, seed: u8) -> u64 {
        self.seed_bytes(&content(seed))
    }

    /// Store extents of a file without changing its inode.
    fn leave_extents(&self, ino: u64, content: &[u8]) {
        let mut tx = self
            .vfs
            .store()
            .begin(space_nfs::storage::Room::Free)
            .unwrap();
        tx.write_extents(ino, 0, content).unwrap();
        tx.commit().unwrap();
    }

    fn seed_bytes(&self, bytes: &[u8]) -> u64 {
        let built = build_file_entry("data.bin", 0o644, 1, bytes).unwrap();
        self.source.chunks.lock().unwrap().extend(built.chunks);
        let (size, payload) = (bytes.len() as u64, built.entry.payload);
        let refs = built.manifest.map(|(_, refs)| refs);
        let seeded = self
            .vfs
            .seed_remote_file(PATH, 0o644, size, payload, refs, false);
        seeded.unwrap()
    }

    fn answer_fetches(&self, count: usize) {
        self.source.gate.add_permits(count);
    }

    fn ino(&self, path: &str) -> u64 {
        self.vfs.lookup_rel_path(path).unwrap().unwrap()
    }

    /// Attributes and content, with every fetch answered.
    async fn read(&self, ino: u64) -> (FAttr3, Vec<u8>) {
        self.answer_fetches(1);
        let read = self.vfs.read(ino, 0, 1 << 20).await.unwrap();
        (read.attr, read.data)
    }

    /// Number of files that hold local extents, once the disk has everything.
    fn extents(&self) -> usize {
        self.vfs.store().sync().unwrap();
        std::fs::read_dir(self.vfs.store().upper_dir())
            .unwrap()
            .count()
    }

    /// One change of the file, by its result alone.
    async fn change(&self, change: Change, ino: u64) -> std::result::Result<(), NfsStat3> {
        match change {
            Change::Write => {
                let written = self.vfs.write(ino, 0, b"late").await;
                written.map(drop).map_err(|(stat, _)| stat)
            }
            Change::SetSize => {
                let set = self.vfs.setattr(ino, sized(50_000), None).await;
                set.map(drop).map_err(|(stat, _)| stat)
            }
            Change::Create => self.create(50_000).await.map(drop),
        }
    }

    /// `UNCHECKED` create of [`PATH`] with a size.
    async fn create(&self, size: u64) -> std::result::Result<u64, NfsStat3> {
        let how = CreateHow3::Unchecked(sized(size));
        let created = self.vfs.create(self.ino("ws/dev"), "data.bin", how).await;
        created.map(|entry| entry.ino).map_err(|(stat, _)| stat)
    }

    fn assert_no_lock_is_left(&self) {
        assert_eq!(self.vfs.inode_locks().in_use(), 0);
    }
}

fn sized(size: u64) -> SAttr3 {
    SAttr3 {
        size: Some(size),
        ..SAttr3::default()
    }
}

/// The changes that need the remote content of a file.
#[derive(Debug, Clone, Copy)]
enum Change {
    Write,
    SetSize,
    Create,
}

const CHANGES: [Change; 3] = [Change::Write, Change::SetSize, Change::Create];

/// More steps than the task of a flight needs between its start, its answer and its end.
const FLIGHT_STEPS: usize = 32;

/// Let `future`, and the flights it waits for, go on until they have to wait. Returns its result
/// if it ends.
async fn advance<F: Future>(mut future: Pin<&mut F>) -> Option<F::Output> {
    for _ in 0..FLIGHT_STEPS {
        let step = poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Ready(output) => Poll::Ready(Some(output)),
            Poll::Pending => Poll::Ready(None),
        });
        let ended = step.await;
        if ended.is_some() {
            return ended;
        }
        tokio::task::yield_now().await;
    }
    None
}

#[tokio::test]
async fn two_first_writes_to_a_remote_file_both_survive() {
    let space = Fixture::new();
    let ino = space.seed(1);
    let mut first = pin!(space.vfs.write(ino, 0, b"first"));
    let mut second = pin!(space.vfs.write(ino, 10, b"second"));
    assert!(advance(first.as_mut()).await.is_none());
    assert!(advance(second.as_mut()).await.is_none());

    space.answer_fetches(1);
    let first = first.await.unwrap();
    space.answer_fetches(1);
    let second = second.await.unwrap();
    // The second write starts from what the first one left.
    let before = second.file_wcc.before.unwrap();
    assert_eq!(before.ctime, first.file_wcc.after.unwrap().ctime);
    let mut expected = content(1);
    expected[..5].copy_from_slice(b"first");
    expected[10..16].copy_from_slice(b"second");
    assert_eq!(space.read(ino).await.1, expected);
    assert_eq!(space.source.asked.load(Ordering::SeqCst), 1);
    space.assert_no_lock_is_left();
}

#[tokio::test]
async fn a_write_and_a_change_of_size_both_survive_in_either_order() {
    let cases = [
        [Change::SetSize, Change::Write],
        [Change::Write, Change::SetSize],
        [Change::Create, Change::Write],
        [Change::Write, Change::Create],
    ];
    for [first, second] in cases {
        let space = Fixture::new();
        let ino = space.seed(1);
        let mut one = pin!(space.change(first, ino));
        let mut other = pin!(space.change(second, ino));
        assert!(advance(one.as_mut()).await.is_none());
        assert!(advance(other.as_mut()).await.is_none());
        space.answer_fetches(1);
        one.await.unwrap();
        space.answer_fetches(1);
        other.await.unwrap();

        let mut expected = content(1);
        expected.resize(50_000, 0);
        expected[..4].copy_from_slice(b"late");
        let both = space.read(ino).await.1 == expected;
        assert!(both, "{first:?}, then {second:?}");
        space.assert_no_lock_is_left();
    }
}

#[tokio::test]
async fn a_change_that_waits_for_content_holds_up_neither_readers_nor_other_files() {
    let space = Fixture::new();
    let cold = space.seed(1);
    let how = CreateHow3::Unchecked(SAttr3::default());
    let other = space.vfs.create(space.ino("ws/dev"), "other", how).await;
    let mut write = pin!(space.vfs.write(cold, 0, b"late"));
    assert!(advance(write.as_mut()).await.is_none());

    let mut warm = pin!(space.vfs.write(other.unwrap().ino, 0, b"warm"));
    assert!(advance(warm.as_mut()).await.unwrap().is_ok());
    assert!(space.vfs.getattr(cold).is_ok());
    assert!(space.vfs.inode_locks().try_shared(cold).is_none());
    // A reader does not wait for the lock, and shares the fetch.
    let mut read = pin!(space.vfs.read(cold, 0, 4));
    assert!(advance(read.as_mut()).await.is_none());
    assert_eq!(space.source.asked.load(Ordering::SeqCst), 1);
    space.answer_fetches(1);
    write.await.unwrap();
    assert_eq!(read.await.unwrap().data, content(1)[..4]);
    space.assert_no_lock_is_left();
}

#[tokio::test]
async fn a_file_whose_workspace_is_replaced_while_content_is_on_the_way_is_not_changed() {
    for quarantined in [true, false] {
        for change in CHANGES {
            let space = Fixture::new();
            let ino = space.seed(1);
            let before = space.vfs.getattr(ino).unwrap();
            let mut late = pin!(space.change(change, ino));
            assert!(advance(late.as_mut()).await.is_none());
            let empty = Staged::dir(0o755, BTreeMap::new());
            let gone = if quarantined {
                let moved = space.vfs.quarantine_workspace(
                    &space.workspace,
                    "dev@epoch-1",
                    Some(empty),
                    |_| Ok(()),
                );
                moved.unwrap();
                NfsStat3::RoFs
            } else {
                space
                    .vfs
                    .publish_workspace(empty, &space.workspace, |_| Ok(()))
                    .unwrap();
                NfsStat3::Stale
            };
            space.answer_fetches(1);
            let result = late.await;
            if quarantined {
                assert_eq!(result, Err(gone), "{change:?}");
                assert_eq!(space.read(ino).await, (before, content(1)));
            } else if matches!(change, Change::Create) {
                // The name is free in the new workspace, which is writable.
                assert_eq!(result, Ok(()));
                assert_ne!(space.ino(PATH), ino);
            } else {
                assert_eq!(result, Err(gone), "{change:?}");
            }
            assert_eq!(space.extents(), 0);
            space.assert_no_lock_is_left();
        }
    }
}

#[tokio::test]
async fn what_a_failed_change_left_beyond_the_end_never_shows() {
    let grow = [Change::Write, Change::SetSize, Change::Create];
    for (remote, change) in grow.iter().flat_map(|it| [(false, *it), (true, *it)]) {
        let space = Fixture::new();
        let ino = if remote {
            space.seed_bytes(b"")
        } else {
            let how = CreateHow3::Unchecked(SAttr3::default());
            let made = space.vfs.create(space.ino("ws/dev"), "data.bin", how).await;
            made.unwrap().ino
        };
        // Extents of a longer write that the inode does not know of.
        let junk = vec![b'x'; 200_000];
        space.leave_extents(ino, &junk);

        if matches!(change, Change::Write) {
            space.vfs.write(ino, 150_000, b"end").await.unwrap();
        } else {
            // First without content, for which nothing is fetched.
            space.vfs.setattr(ino, sized(0), None).await.unwrap();
            space.leave_extents(ino, &junk);
            space.change(change, ino).await.unwrap();
        }
        let (attr, bytes) = space.read(ino).await;
        let zeros = if matches!(change, Change::Write) {
            150_000
        } else {
            50_000
        };
        assert!(attr.size >= zeros as u64);
        assert!(
            bytes[..zeros].iter().all(|byte| *byte == 0),
            "{remote} {change:?}"
        );
    }
}

#[tokio::test]
async fn a_copy_replaces_whatever_a_failed_change_left() {
    let space = Fixture::new();
    let ino = space.seed(1);
    let junk = vec![b'x'; 200_000];
    space.leave_extents(ino, &junk);
    assert_eq!(space.read(ino).await.1, content(1));
    space.vfs.write(ino, 0, b"late").await.unwrap();
    let mut expected = content(1);
    expected[..4].copy_from_slice(b"late");
    assert_eq!(space.read(ino).await.1, expected);
    assert_eq!(space.extents(), 1);
}

#[tokio::test]
async fn an_inode_that_is_still_there_vouches_for_the_extents_read_before() {
    let space = Fixture::new();
    let dir = space.ino("ws/dev");
    for round in 0..10_u8 {
        let how = CreateHow3::Unchecked(SAttr3::default());
        let ino = space.vfs.create(dir, "data.bin", how).await.unwrap().ino;
        space.vfs.write(ino, 0, b"edited").await.unwrap();
        let other = space.vfs.create(dir, "other", how).await.unwrap().ino;
        assert_ne!(other, ino);
        let vfs = Arc::clone(&space.vfs);
        let reader = std::thread::spawn(move || loop {
            let read = vfs.store().read_upper_range(ino, 0, 6, 6).unwrap();
            if vfs.store().get_inode(ino).unwrap().is_none() {
                break;
            }
            assert_eq!(read, b"edited");
        });
        // The last name goes away by a removal, or because another file takes it.
        if round % 2 == 0 {
            space.vfs.remove(dir, "data.bin").await.unwrap();
        } else {
            space.vfs.rename(dir, "other", dir, "data.bin").unwrap();
        }
        reader.join().unwrap();
    }
}

/// Read all of a file again and again in threads. Each returns the status with which it ends, or
/// `None` once the file is empty.
fn read_in_threads(vfs: &Arc<SpaceVfs>, ino: u64) -> Vec<JoinHandle<Option<NfsStat3>>> {
    const READERS: usize = 4;
    let begun = Arc::new(Barrier::new(READERS + 1));
    let threads = (0..READERS).map(|_| {
        let (vfs, begun) = (Arc::clone(vfs), Arc::clone(&begun));
        std::thread::spawn(move || {
            begun.wait();
            loop {
                let mut read = pin!(vfs.read(ino, 0, 1024 * 1024));
                let read = read.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                let Poll::Ready(read) = read else {
                    panic!("a local file needs no waiting");
                };
                match read {
                    Ok(read) if read.data.is_empty() => return None,
                    Ok(read) => assert!(read.data.iter().all(|byte| *byte == 7), "zeros"),
                    Err((status, _)) => return Some(status),
                }
            }
        })
    });
    let threads = threads.collect();
    begun.wait();
    std::thread::sleep(Duration::from_millis(5));
    threads
}

#[tokio::test]
async fn a_read_that_meets_a_removal_or_a_shorter_size_never_returns_zeros() {
    let space = Fixture::new();
    let dir = space.ino("ws/dev");
    let how = CreateHow3::Unchecked(SAttr3::default());
    let content = vec![7; 512 * 1024];
    for round in 0..20 {
        let ino = space.vfs.create(dir, "local", how).await.unwrap().ino;
        space.vfs.write(ino, 0, &content).await.unwrap();
        let readers = read_in_threads(&space.vfs, ino);
        let is_removed = round % 2 == 0;
        if is_removed {
            space.vfs.remove(dir, "local").await.unwrap();
        } else {
            let empty = SAttr3 {
                size: Some(0),
                ..SAttr3::default()
            };
            space.vfs.setattr(ino, empty, None).await.unwrap();
        }
        for reader in readers {
            let end = reader.join().unwrap();
            assert_eq!(end, is_removed.then_some(NfsStat3::Stale));
        }
    }
}

#[tokio::test]
async fn a_file_removed_while_its_content_is_on_the_way_is_not_changed() {
    for change in [Change::Write, Change::SetSize] {
        let space = Fixture::new();
        let ino = space.seed(1);
        let mut late = pin!(space.change(change, ino));
        assert!(advance(late.as_mut()).await.is_none());
        space
            .vfs
            .remove(space.ino("ws/dev"), "data.bin")
            .await
            .unwrap();
        space.answer_fetches(1);
        assert_eq!(late.await, Err(NfsStat3::Stale), "{change:?}");

        assert_eq!(space.vfs.getattr(ino).unwrap_err(), NfsStat3::Stale);
        assert_eq!(space.vfs.lookup_rel_path(PATH).unwrap(), None);
        assert_eq!(space.extents(), 0);
        space.assert_no_lock_is_left();
    }
}

#[tokio::test]
async fn a_workspace_fenced_while_content_is_on_the_way_is_not_changed() {
    for change in CHANGES {
        let space = Fixture::new();
        let ino = space.seed(1);
        let before = space.vfs.getattr(ino).unwrap();
        let mut late = pin!(space.change(change, ino));
        assert!(advance(late.as_mut()).await.is_none());
        space.vfs.fence_workspace(&space.workspace);
        space.answer_fetches(1);
        assert_eq!(late.await, Err(NfsStat3::RoFs), "{change:?}");

        assert_eq!(space.extents(), 0);
        let inode = space.vfs.store().get_inode(ino).unwrap().unwrap();
        assert!(inode.is_remote());
        assert_eq!(space.read(ino).await, (before, content(1)));
        space.assert_no_lock_is_left();
    }
}

#[tokio::test]
async fn a_file_published_while_its_content_is_on_the_way_is_not_changed() {
    let space = Fixture::new();
    let ino = space.seed(1);
    let mut late = pin!(space.change(Change::Write, ino));
    assert!(advance(late.as_mut()).await.is_none());
    let (from, to) = (space.ino("ws/dev"), space.ino("artifacts"));
    space.vfs.rename(from, "data.bin", to, "data.bin").unwrap();
    space.answer_fetches(1);
    assert_eq!(late.await, Err(NfsStat3::RoFs));
    assert_eq!(space.read(ino).await.1, content(1));
    assert_eq!(space.extents(), 0);
}

#[tokio::test]
async fn a_directory_that_replaces_another_is_counted_once() {
    let space = Fixture::new();
    let links = |path: &str| space.vfs.getattr(space.ino(path)).unwrap().nlink;
    let make = |parent: &str, name: &str| {
        let parent = space.ino(parent);
        space.vfs.mkdir(parent, name, SAttr3::default()).unwrap();
    };
    let empty = links("ws/dev");
    for name in ["a", "b", "c"] {
        make("ws/dev", name);
    }
    make("ws/dev/a", "below");
    assert_eq!((links("ws/dev"), links("ws/dev/a")), (empty + 3, 3));

    let dev = space.ino("ws/dev");
    space.vfs.rename(dev, "b", dev, "c").unwrap();
    assert_eq!(links("ws/dev"), empty + 2);
    let a = space.ino("ws/dev/a");
    space.vfs.rename(dev, "c", a, "below").unwrap();
    assert_eq!((links("ws/dev"), links("ws/dev/a")), (empty + 1, 3));
}

#[tokio::test]
async fn a_guarded_setattr_looks_at_the_ctime_again_after_it_has_waited() {
    let space = Fixture::new();
    let ino = space.seed(1);
    let guard = space.vfs.getattr(ino).unwrap().ctime;
    let mut late = pin!(space.vfs.setattr(ino, sized(9), Some(guard)));
    assert!(advance(late.as_mut()).await.is_none());
    space.vfs.link(ino, space.ino("ws/dev"), "second").unwrap();
    let linked = space.vfs.getattr(ino).unwrap();
    assert_ne!(linked.ctime, guard);
    space.answer_fetches(1);
    let (stat, wcc) = late.await.unwrap_err();
    assert_eq!(stat, NfsStat3::NotSync);
    assert_eq!(wcc.after, Some(linked));
    assert_eq!(space.read(ino).await, (linked, content(1)));

    // A guard that still holds lets the change through.
    let guard: NfsTime3 = linked.ctime;
    space.vfs.setattr(ino, sized(9), Some(guard)).await.unwrap();
    assert_eq!(space.read(ino).await.1, content(1)[..9]);
}

#[tokio::test]
async fn a_change_whose_content_cannot_be_fetched_changes_nothing() {
    for change in CHANGES {
        let space = Fixture::new();
        let ino = space.seed(1);
        let before = space.vfs.getattr(ino).unwrap();
        let chunks = std::mem::take(&mut *space.source.chunks.lock().unwrap());
        space.answer_fetches(1);
        let failed = space.change(change, ino).await;
        assert_eq!(failed, Err(NfsStat3::Jukebox), "{change:?}");
        assert_eq!(space.extents(), 0);
        space.assert_no_lock_is_left();

        *space.source.chunks.lock().unwrap() = chunks;
        assert_eq!(space.read(ino).await, (before, content(1)));
        space.change(change, ino).await.unwrap();
        assert_ne!(space.read(ino).await, (before, content(1)));
    }
}

#[tokio::test]
async fn a_create_acts_on_the_file_that_has_the_name_in_the_end() {
    let space = Fixture::new();
    let first = space.seed(1);
    let mut create = pin!(space.create(9));
    assert!(advance(create.as_mut()).await.is_none());
    let second = space.seed(2);
    space.answer_fetches(1);
    assert!(advance(create.as_mut()).await.is_none());
    space.answer_fetches(1);
    assert_eq!(create.await, Ok(second));
    assert_eq!(space.read(second).await.1, content(2)[..9]);
    let replaced = space.vfs.store().get_inode(first).unwrap().unwrap();
    assert!(replaced.is_remote());
    assert_eq!(space.extents(), 1);

    // The same if the file goes while the create waits for the lock and has not looked at it.
    let space = Fixture::new();
    let removed = space.seed(1);
    let mut write = pin!(space.vfs.write(removed, 0, b"late"));
    let mut create = pin!(space.create(9));
    assert!(advance(write.as_mut()).await.is_none());
    assert!(advance(create.as_mut()).await.is_none());
    space
        .vfs
        .remove(space.ino("ws/dev"), "data.bin")
        .await
        .unwrap();
    space.answer_fetches(1);
    assert_eq!(write.await.unwrap_err().0, NfsStat3::Stale);
    let created = create.await.unwrap();
    assert_eq!(space.ino(PATH), created);
    assert_eq!(space.read(created).await.1, [0; 9]);
    space.assert_no_lock_is_left();

    // Without a file of that name, it creates one.
    let space = Fixture::new();
    let removed = space.seed(1);
    let mut create = pin!(space.create(9));
    assert!(advance(create.as_mut()).await.is_none());
    space
        .vfs
        .remove(space.ino("ws/dev"), "data.bin")
        .await
        .unwrap();
    space.answer_fetches(1);
    let created = create.await.unwrap();
    assert_ne!(created, removed);
    assert_eq!(space.ino(PATH), created);
    assert_eq!(space.read(created).await.1, [0; 9]);
    assert_eq!(space.extents(), 0);
    space.assert_no_lock_is_left();
}

#[tokio::test]
async fn a_create_whose_name_keeps_changing_is_put_off() {
    for attempts in CREATE_ATTEMPTS_MAX - 1..=CREATE_ATTEMPTS_MAX + 1 {
        let space = Fixture::new();
        space.seed(0);
        let mut create = pin!(space.create(9));
        let mut result = advance(create.as_mut()).await;
        // Every attempt but the last one finds another file when it has its content.
        for attempt in 1..attempts {
            assert_eq!(result, None);
            space.seed(u8::try_from(attempt).unwrap());
            space.answer_fetches(1);
            result = advance(create.as_mut()).await;
        }
        let ino = space.ino(PATH);
        if attempts <= CREATE_ATTEMPTS_MAX {
            assert_eq!(result, None);
            space.answer_fetches(1);
            assert_eq!(create.await, Ok(ino));
        } else {
            assert_eq!(result, Some(Err(NfsStat3::Jukebox)));
            let last = u8::try_from(attempts - 1).unwrap();
            assert_eq!(space.read(ino).await.1, content(last));
            assert_eq!(space.extents(), 0);
        }
        space.assert_no_lock_is_left();
    }
}

#[tokio::test]
async fn a_change_that_is_given_up_while_it_waits_leaves_nothing_behind() {
    let space = Fixture::new();
    let ino = space.seed(1);
    let before = space.vfs.getattr(ino).unwrap();
    {
        let mut fetching = pin!(space.vfs.write(ino, 0, b"first"));
        let mut queued = pin!(space.vfs.write(ino, 0, b"second"));
        assert!(advance(fetching.as_mut()).await.is_none());
        assert!(advance(queued.as_mut()).await.is_none());
        assert_eq!(space.vfs.inode_locks().in_use(), 1);
    }
    space.assert_no_lock_is_left();
    assert_eq!(space.extents(), 0);
    assert_eq!(space.read(ino).await, (before, content(1)));
}

/// A client of its own connection, with a handle of the file at [`PATH`].
async fn client(server: &space_nfs::NfsServerHandle, root: &[u8]) -> (RpcClient, Vec<u8>) {
    let mut client = RpcClient::connect(server.address()).await;
    let mut handle = root.to_vec();
    for name in PATH.split('/') {
        handle = client.lookup(&handle, name).await.1.unwrap();
    }
    (client, handle)
}

#[tokio::test]
async fn a_shutdown_ends_changes_that_wait_and_changes_nothing() {
    let dir = private_dir();
    for endpoint in endpoints(dir.path()) {
        let space = Fixture::new();
        let ino = space.seed(1);
        let before = space.vfs.getattr(ino).unwrap();
        let server = NfsServer::bind(endpoint, Arc::clone(&space.vfs)).await;
        let server = server.unwrap();
        let mut mounting = RpcClient::connect(server.address()).await;
        let root = mounting.mount("docs", &server).await;
        let (mut first, file) = client(&server, &root).await;
        let (mut second, _) = client(&server, &root).await;

        let resize = Attrs {
            size: Some(9),
            ..Attrs::default()
        };
        let write = async { first.write_file(&file, 0, b"late").await.0 };
        let set_size = async { second.setattr(&file, &resize).await };
        let shutdown = async {
            // One of them fetches, and the other one waits for the lock.
            while space.vfs.inode_locks().users(ino) < 2 {
                tokio::task::yield_now().await;
            }
            server.shutdown().await;
        };
        let all = async { tokio::join!(write, set_size, shutdown) };
        let (write, set_size, ()) = tokio::time::timeout(PATIENCE, all).await.unwrap();
        let stale = NfsStat3::Stale as u32;
        assert_eq!((write, set_size), (stale, stale));
        assert_eq!(space.vfs.getattr(ino).unwrap(), before);
        assert_eq!(space.extents(), 0);
        space.assert_no_lock_is_left();
    }
}

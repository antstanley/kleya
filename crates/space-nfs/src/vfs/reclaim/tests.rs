use super::*;
use crate::{
    flights::{ChunkHydrator, ColdReadPolicy, FetchIntent},
    proto::{CreateHow3, SAttr3},
    storage::EncryptedLocalStore,
    HeldFile,
};
use space_core::{limits::LOCAL_EXTENT_BYTES, model::SpaceName};
use std::{path::Path, time::Duration};
use tokio::{sync::Notify, time::timeout};

const DEV: &str = "ws/dev";
const SECOND_NS: u64 = 1_000_000_000;

/// Finds every chunk but the ones in it.
#[derive(Default)]
struct Bucket {
    lacks: Mutex<BTreeSet<Blake3Digest>>,
}

#[async_trait::async_trait]
impl ChunkHydrator for Bucket {
    async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        unreachable!("nothing is read from the bucket")
    }

    fn can_find(&self, digest: &Blake3Digest) -> bool {
        !self.lacks.lock().unwrap().contains(digest)
    }
}

fn dev() -> WorkspaceName {
    WorkspaceName::new("dev").unwrap()
}

fn mount(dir: &Path) -> (SpaceVfs, Arc<Bucket>) {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 24).unwrap();
    let (space, bucket) = (SpaceName::new("work").unwrap(), Arc::<Bucket>::default());
    let hydrator = Arc::clone(&bucket) as Arc<dyn ChunkHydrator>;
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
    vfs.activate_workspace_lease(&dev()).unwrap();
    (vfs, bucket)
}

async fn create(vfs: &SpaceVfs, name: &str, content: &[u8]) -> u64 {
    let dir = vfs.lookup_rel_path(DEV).unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let _ = vfs.create(dir, name, how).await.unwrap();
    let ino = vfs.lookup_rel_path(&format!("{DEV}/{name}"));
    let ino = ino.unwrap().unwrap();
    let _ = vfs.write(ino, 0, content).await.unwrap();
    ino
}

fn inode(vfs: &SpaceVfs, ino: u64) -> StoredInode {
    vfs.store.get_inode(ino).unwrap().unwrap()
}

async fn read(vfs: &SpaceVfs, ino: u64) -> Vec<u8> {
    let count = u32::try_from(inode(vfs, ino).size).unwrap();
    vfs.read(ino, 0, count).await.unwrap().data
}

/// How a snapshot stores the current content of a file as one chunk.
fn flushed(vfs: &SpaceVfs, ino: u64, content: &[u8]) -> FlushedFile {
    let blake3 = Blake3Digest::hash(content);
    FlushedFile {
        ino,
        content_ns: inode(vfs, ino).content_ns,
        payload: InodePayload::SingleChunk { blake3 },
        manifest: None,
    }
}

fn carry(vfs: &SpaceVfs, contents: &[&[u8]]) -> Arc<BTreeSet<Blake3Digest>> {
    let chunks = contents.iter().map(|content| Blake3Digest::hash(content));
    let chunks = Arc::new(chunks.collect());
    vfs.carry_chunks(&dev(), Arc::clone(&chunks));
    chunks
}

#[tokio::test]
async fn a_flushed_file_is_reclaimed_after_the_quiet_period_and_reads_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let content: &[u8] = &vec![5; 70_000];
    let (ino, edited) = (
        create(&vfs, "a", content).await,
        create(&vfs, "b", content).await,
    );
    carry(&vfs, &[content]);
    vfs.record_flushed(&[flushed(&vfs, ino, content)]).unwrap();
    let due = inode(&vfs, ino).ctime_ns + QUIET_NS;
    assert_eq!(QUIET_NS, RECLAIM_QUIET_SECONDS * SECOND_NS);
    for early in [0, due - SECOND_NS, due - 1] {
        let kept = vfs.reclaim_quiet(early, || false).unwrap();
        assert_eq!(kept, Reclaimed::default());
    }
    assert!(inode(&vfs, ino).has_extents);
    let stopped = vfs.reclaim_quiet(due, || true).unwrap();
    assert_eq!(stopped, Reclaimed::default());

    let done = vfs.reclaim_quiet(due, || false).unwrap();
    assert_eq!((done.files, done.bytes), (1, 70_000));
    assert!(!inode(&vfs, ino).has_extents);
    assert_eq!(vfs.store.view().unwrap().extents(ino).unwrap(), []);
    assert_eq!(read(&vfs, ino).await, content);
    // The file that no snapshot contains stays, however long it is quiet.
    let much_later = due + 1_000 * QUIET_NS;
    let kept = vfs.reclaim_quiet(much_later, || false).unwrap();
    assert_eq!(kept, Reclaimed::default());
    assert!(inode(&vfs, edited).has_extents);

    // It can be written to like any other remote file.
    let _ = vfs.write(ino, 1, &[6]).await.unwrap();
    let after = inode(&vfs, ino);
    assert!(after.has_extents && after.remote_payload.is_none());
    assert_eq!(read(&vfs, ino).await[..3], [5, 6, 5]);
}

/// Chunks do not begin where extents do, so each is cut out of the extents that have it.
#[tokio::test]
async fn a_file_of_many_chunks_reads_the_same_after_it_is_reclaimed() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let chunks = [
        vec![1; 100_000],
        vec![2; 70_001],
        vec![3; 1],
        vec![4; 90_000],
    ];
    let content = chunks.concat();
    let ino = create(&vfs, "a", &content).await;
    let chunks: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
    carry(&vfs, &chunks);
    let (mut manifest, mut offset) = (Vec::new(), 0);
    for chunk in chunks {
        let (len, blake3) = (chunk.len(), Blake3Digest::hash(chunk));
        let len = u32::try_from(len).unwrap();
        manifest.push(ChunkRef {
            offset,
            len,
            blake3,
        });
        offset += u64::from(len);
    }
    let manifest_blake3 = Blake3Digest::hash(b"manifest");
    let file = FlushedFile {
        payload: InodePayload::Chunked { manifest_blake3 },
        manifest: Some(Arc::new(manifest)),
        ..flushed(&vfs, ino, &content)
    };
    vfs.record_flushed(&[file]).unwrap();
    let due = inode(&vfs, ino).ctime_ns + QUIET_NS;
    assert_eq!(vfs.reclaim_quiet(due, || false).unwrap().files, 1);
    assert!(!inode(&vfs, ino).has_extents);
    assert!(read(&vfs, ino).await == content);
}

#[tokio::test]
async fn any_change_begins_the_wait_again_and_a_new_content_is_not_flushed() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let (old, new): (&[u8], &[u8]) = (&[1; 600], &[2; 600]);
    let ino = create(&vfs, "a", old).await;
    carry(&vfs, &[old, new]);
    let snapshot = flushed(&vfs, ino, old);
    vfs.record_flushed(std::slice::from_ref(&snapshot)).unwrap();
    let first_due = inode(&vfs, ino).ctime_ns + QUIET_NS;

    let mode = Some(0o600);
    let sattr = SAttr3 {
        mode,
        ..SAttr3::default()
    };
    let _ = vfs.setattr(ino, sattr, None).await.unwrap();
    let due = inode(&vfs, ino).ctime_ns + QUIET_NS;
    assert!(due > first_due && inode(&vfs, ino).is_flushed());
    assert_eq!(vfs.reclaim_quiet(due - 1, || false).unwrap().files, 0);

    let _ = vfs.write(ino, 0, new).await.unwrap();
    let much_later = due + QUIET_NS;
    assert_eq!(vfs.reclaim_quiet(much_later, || false).unwrap().files, 0);
    // The snapshot was read before the write, and is recorded after it.
    vfs.record_flushed(&[snapshot]).unwrap();
    assert!(!inode(&vfs, ino).is_flushed());
    assert_eq!(vfs.reclaim_quiet(much_later, || false).unwrap().files, 0);
    assert_eq!(read(&vfs, ino).await, new);

    vfs.record_flushed(&[flushed(&vfs, ino, new)]).unwrap();
    assert_eq!(vfs.reclaim_quiet(much_later, || false).unwrap().files, 1);
    assert_eq!(read(&vfs, ino).await, new);
}

#[tokio::test]
async fn a_file_with_a_chunk_that_may_be_lost_keeps_its_extents() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, bucket) = mount(dir.path());
    let content: &[u8] = &[3; 600];
    let ino = create(&vfs, "a", content).await;
    vfs.record_flushed(&[flushed(&vfs, ino, content)]).unwrap();
    let mut now_ns = inode(&vfs, ino).ctime_ns;
    let mut reclaimed = || {
        // One that was looked at in vain waits again.
        now_ns = now_ns.max(vfs.store.next_monotonic_ns()) + QUIET_NS;
        vfs.reclaim_quiet(now_ns, || false).unwrap().files
    };
    assert!(!vfs.is_carrying(&dev()));
    assert_eq!(reclaimed(), 0, "no workspace carries its chunk");

    carry(&vfs, &[content]);
    let digest = Blake3Digest::hash(content);
    bucket.lacks.lock().unwrap().insert(digest);
    assert_eq!(reclaimed(), 0, "nobody knows where its chunk is");
    bucket.lacks.lock().unwrap().clear();
    assert!(inode(&vfs, ino).has_extents);
    assert_eq!(reclaimed(), 1);
}

#[tokio::test]
async fn a_restart_goes_on_waiting_for_flushed_files() {
    let dir = tempfile::tempdir().unwrap();
    let content: &[u8] = &[4; 600];
    let ino = {
        let (vfs, _) = mount(dir.path());
        let ino = create(&vfs, "a", content).await;
        vfs.record_flushed(&[flushed(&vfs, ino, content)]).unwrap();
        ino
    };
    let (vfs, _) = mount(dir.path());
    carry(&vfs, &[content]);
    let due = inode(&vfs, ino).ctime_ns + QUIET_NS;
    assert_eq!(vfs.reclaim_quiet(due - 1, || false).unwrap().files, 0);
    assert_eq!(vfs.reclaim_quiet(due, || false).unwrap().files, 1);
    assert_eq!(read(&vfs, ino).await, content);
}

#[tokio::test]
async fn a_damaged_file_is_never_replaced_by_its_remote_content() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let content: &[u8] = &[5; 600];
    let ino = create(&vfs, "a", content).await;
    carry(&vfs, &[content, b"other"]);
    // As if the disk had changed the content after it was flushed.
    vfs.record_flushed(&[flushed(&vfs, ino, b"other")]).unwrap();
    let due = inode(&vfs, ino).ctime_ns + QUIET_NS;
    assert_eq!(vfs.reclaim_quiet(due, || false).unwrap().files, 0);
    assert!(inode(&vfs, ino).has_extents);
}

/// `cargo` links what it builds from `target/debug/deps` into `target/debug`.
#[tokio::test]
async fn a_tree_with_hard_links_can_be_renamed_out_of_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let root = vfs.lookup_rel_path(DEV).unwrap().unwrap();
    let mut parent = root;
    for name in ["target", "debug", "deps"] {
        let _ = vfs.mkdir(parent, name, SAttr3::default()).unwrap();
        parent = vfs.lookup(parent, name).unwrap().0;
    }
    let debug = vfs.lookup_rel_path("ws/dev/target/debug").unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let file = vfs.create(parent, "kleya-1", how).await.unwrap().ino;
    let _ = vfs.write(file, 0, b"binary").await.unwrap();
    // One name comes before the directory with the other, and one after it.
    for name in ["a", "kleya"] {
        let _ = vfs.link(file, debug, name).unwrap();
    }
    let built_ns = inode(&vfs, file).content_ns;

    let _ = vfs.rename(root, "target", root, "out").unwrap();
    let moved = inode(&vfs, file);
    assert!(moved.has_extents && moved.content_ns > built_ns);
    assert_eq!(moved.nlink, 3);
    for path in ["debug/a", "debug/kleya", "debug/deps/kleya-1"] {
        let at = vfs.lookup_rel_path(&format!("ws/dev/out/{path}")).unwrap();
        assert_eq!(at, Some(file), "{path}");
    }
    assert_eq!(read(&vfs, file).await, b"binary");
}

#[test]
fn chunks_leave_once_no_workspace_carries_them() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let other = WorkspaceName::new("other").unwrap();
    let set = |names: &[&str]| -> Arc<BTreeSet<Blake3Digest>> {
        let digests = names.iter().map(|name| Blake3Digest::hash(name.as_bytes()));
        Arc::new(digests.collect())
    };
    vfs.carry_chunks(&dev(), set(&["a", "b", "c"]));
    vfs.carry_chunks(&other, set(&["b"]));
    let before = set(&["a", "b", "c"]);
    let leaving = vfs.stop_carrying(&dev(), &before, Some(set(&["c"])));
    assert_eq!(leaving, *set(&["a"]));
    assert!(vfs.is_carrying(&dev()));
    let leaving = vfs.stop_carrying(&other, &set(&["b"]), None);
    assert_eq!(leaving, *set(&["b"]), "the first one gave it up before");
    assert_eq!(vfs.stop_carrying(&dev(), &before, None), *before);
    assert!(!vfs.is_carrying(&dev()) && !vfs.is_carrying(&other));
}

/// Files in the directory of the store that hold extents.
fn extent_files(dir: &Path) -> usize {
    let mut waiting = vec![dir.join("upper")];
    let mut files = 0;
    while let Some(dir) = waiting.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                waiting.push(entry.path());
            } else {
                files += 1;
            }
        }
    }
    files
}

#[tokio::test]
async fn a_snapshot_contains_the_files_as_they_were_when_it_was_begun() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let extent = u64::try_from(LOCAL_EXTENT_BYTES).unwrap();
    let old = vec![1; 3 * LOCAL_EXTENT_BYTES];
    let inos = [
        create(&vfs, "written", &old).await,
        create(&vfs, "cut", &old).await,
        create(&vfs, "gone", &old).await,
    ];
    assert!(vfs.edit_times(&dev(), false).is_some());
    let captures = [
        vfs.begin_capture(&dev(), false).unwrap(),
        vfs.begin_capture(&dev(), false).unwrap(),
    ];
    assert_eq!(vfs.edit_times(&dev(), false), None);
    let files_before = extent_files(dir.path());

    let _ = vfs.write(inos[0], extent + 1, b"new").await.unwrap();
    let size = Some(5);
    let sattr = SAttr3 {
        size,
        ..SAttr3::default()
    };
    let _ = vfs.setattr(inos[1], sattr, None).await.unwrap();
    let parent = vfs.lookup_rel_path(DEV).unwrap().unwrap();
    let _ = vfs.remove(parent, "gone").await.unwrap();
    // Written after the snapshots began, so that nothing of it is kept.
    let late = create(&vfs, "late", &old).await;
    let _ = vfs.write(late, 0, &old).await.unwrap();
    assert_eq!(vfs.store.pinned_extents(), 1 + 3 + 3);

    for (round, capture) in captures.into_iter().enumerate() {
        assert_eq!(capture.view.inode(late).unwrap(), None);
        capture.pin.narrow(BTreeSet::from(inos));
        for (done, ino) in inos.into_iter().enumerate() {
            assert_eq!(capture.view.inode(ino).unwrap().unwrap().size, 3 * extent);
            let extents = capture.view.extents(ino).unwrap();
            let len = old.len();
            let content = vfs.store.read_extents(ino, &extents, 0, len).unwrap();
            assert_eq!(content.as_ref(), Some(&old));
            capture.pin.release(ino);
            // What one has read, the other still needs.
            let left = if round == 0 { 7 } else { [6, 3, 0][done] };
            assert_eq!(vfs.store.pinned_extents(), left);
        }
    }
    // A sync may have come between, and what the disk knows goes only after the next one.
    vfs.store.sync().unwrap();
    // The three of "gone" and two of "cut" are away, and three new ones are there.
    assert_eq!(extent_files(dir.path()), files_before - 3 - 2 + 3);
    assert_eq!(read(&vfs, inos[1]).await, [1; 5]);
}

#[tokio::test]
async fn what_a_dead_process_kept_for_a_snapshot_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let ino = create(&vfs, "a", &[1; 600]).await;
    let files = extent_files(dir.path());
    let capture = vfs.begin_capture(&dev(), false).unwrap();
    let _ = vfs.write(ino, 0, &[2; 600]).await.unwrap();
    vfs.store.sync().unwrap();
    assert_eq!(extent_files(dir.path()), files + 1);
    // A copy of what the disk has now, as a killed process leaves it.
    let copy = tempfile::tempdir().unwrap();
    let from = format!("{}/.", dir.path().display());
    let mut command = std::process::Command::new("cp");
    let copied = command.arg("-a").arg(from).arg(copy.path()).status();
    assert!(copied.unwrap().success());
    drop(capture);
    assert_eq!(extent_files(dir.path()), files);

    let (vfs, _) = mount(copy.path());
    assert_eq!(extent_files(copy.path()), files);
    assert_eq!(read(&vfs, ino).await, [2; 600]);
    assert_eq!(vfs.unflushed_content(&dev()).unwrap().files, 1);
}

#[tokio::test]
async fn a_file_whose_old_content_was_given_up_is_held_while_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let ino = create(&vfs, "a", &[1; 600]).await;
    assert!(!vfs.store.give_up_pinned(), "nothing is kept");
    let capture = vfs.begin_capture(&dev(), false).unwrap();
    let extents = capture.view.extents(ino).unwrap();
    let _ = vfs.write(ino, 0, &[2; 600]).await.unwrap();
    assert!(vfs.store.give_up_pinned() && !vfs.store.give_up_pinned());
    let gone = vfs.store.read_extents(ino, &extents, 0, 600).unwrap();
    assert_eq!(gone, None);
    // Nothing is kept for this snapshot any more.
    let _ = vfs.write(ino, 0, &[3; 600]).await.unwrap();
    assert_eq!(vfs.store.pinned_extents(), 0);

    let held: HeldFile = vfs.hold_file(ino).await.unwrap().unwrap();
    let now = vfs.store.read_extents(ino, &held.extents, 0, 600).unwrap();
    assert_eq!(now.unwrap(), [3; 600]);
    let write = vfs.write(ino, 0, &[4; 600]);
    tokio::pin!(write);
    let waits = timeout(Duration::from_millis(50), &mut write).await;
    assert!(waits.is_err(), "nobody changes it meanwhile");
    drop(held);
    let _ = write.await.unwrap();
    assert!(vfs.hold_file(ino + 1_000).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn only_the_first_edit_after_a_snapshot_is_signalled() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, _) = mount(dir.path());
    let signal = Arc::new(Notify::new());
    vfs.signal_edits(Arc::clone(&signal), Arc::default());
    let ino = create(&vfs, "a", &[1; 10]).await;
    let first = vfs.edit_times(&dev(), false).unwrap();
    signal.notified().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    let _ = vfs.write(ino, 0, &[2; 10]).await.unwrap();
    let both = vfs.edit_times(&dev(), false).unwrap();
    assert_eq!(both.first, first.first);
    assert_eq!(both.last - first.last, Duration::from_secs(5));
    let mut again = Box::pin(signal.notified());
    assert!(timeout(Duration::from_secs(1), &mut again).await.is_err());

    drop(vfs.begin_capture(&dev(), false).unwrap());
    assert_eq!(vfs.edit_times(&dev(), false), None);
    let _ = vfs.write(ino, 0, &[3; 10]).await.unwrap();
    timeout(Duration::from_secs(1), again).await.unwrap();
}

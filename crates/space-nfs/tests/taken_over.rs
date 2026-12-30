//! Files on a disk that are taken over into the local store, with the decisions of `space-core`
//! about what a pass does.
//!
//! Programs change real files, and the same is done by the calls of an `NFSv3` client in another
//! Space. After each pass both stores have to say the same.
//!
//! Only Linux has local copies. Links have other modes on macOS, and its `touch` other options.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "taken_over/disk.rs"]
mod disk;
#[path = "taken_over/mount.rs"]
mod mount;
mod support;

use async_trait::async_trait;
use disk::Copy;
use mount::Mount;
use space_core::{
    limits::LOCAL_EXTENT_BYTES,
    local_copy::{DiskKind, DiskState, DiskTime, Noted, PassPurpose, TreeState},
    merkle::hash_manifest,
    model::{Blake3Digest, ChunkRef, InodePayload, SpaceName, WorkspaceName},
    vcs::is_worktree_exclude_link,
    Result,
};
use space_nfs::{
    is_out_of_space,
    limits::{STORE_RESERVE_FILE_BYTES, TAKEN_BATCH_FILES},
    proto::{CreateHow3, FType3, SAttr3},
    ChunkHydrator, ColdReadPolicy, DiskFile, DiskTree, EncryptedLocalStore, FetchIntent,
    FlushedFile, LeaseGate, OfflineChunkHydrator, OnDiskAs, Room, SpaceVfs, TakeOver, TakenOver,
    Writes,
};
use std::{collections::BTreeMap, io::Cursor, path::Path, sync::Arc, time::Duration};
use support::{
    gate::Switch,
    private_dir,
    volume::{fill, Volume},
};

/// Numbers that look random and are the same for the same seed.
pub(crate) struct Random(u64);

impl Random {
    pub fn below(&mut self, end: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from((self.0 >> 33) % end as u64).unwrap()
    }

    fn pick<'a, T>(&mut self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }
}

/// What a program does. Paths are relative to the Space.
#[derive(Debug, Clone)]
pub(crate) enum Op {
    Write { path: String, data: Vec<u8> },
    Mkdir(String),
    Symlink { path: String, target: String },
    Link { from: String, to: String },
    Rename { from: String, to: String },
    Remove(String),
    Rmdir(String),
    Chmod { path: String, mode: u32 },
    Touch(String),
}

fn dev() -> DiskTree {
    DiskTree::Workspace(WorkspaceName::new("dev").unwrap())
}

fn open(dir: &Path) -> SpaceVfs {
    open_with(dir, Arc::new(OfflineChunkHydrator))
}

fn place(vfs: &SpaceVfs) {
    for state in [TreeState::New, TreeState::Placed] {
        vfs.set_disk_tree(&dev(), Some(state)).unwrap();
    }
}

fn open_with(dir: &Path, hydrator: Arc<dyn ChunkHydrator>) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
    let name = SpaceName::new("work").unwrap();
    let vfs = SpaceVfs::new(name, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap();
    vfs.activate_workspace_lease(&WorkspaceName::new("dev").unwrap())
        .unwrap();
    vfs
}

/// Say that a snapshot has all edits of the workspace.
fn confirm(vfs: &SpaceVfs) {
    let ws = WorkspaceName::new("dev").unwrap();
    let until = vfs.begin_capture(&ws, false).unwrap().until_ns;
    let mut tx = vfs.store().begin(Room::Reserve).unwrap();
    tx.update_edits(|edits| {
        edits.confirm(&ws, until);
        true
    })
    .unwrap();
    tx.commit().unwrap();
}

/// Type, mode, modification time, and content. The time is 0 for a directory, and for the link in
/// a worktree that each side has made at its own time.
type Entry = (String, u32, u64, blake3::Hash);

/// Everything below `root` as the store has it.
fn stored(vfs: &SpaceVfs, root: &str) -> BTreeMap<String, Entry> {
    let store = vfs.store();
    let mut found = BTreeMap::new();
    let mut waiting = vec![(vfs.lookup_rel_path(root).unwrap().unwrap(), root.to_owned())];
    while let Some((ino, path)) = waiting.pop() {
        let inode = store.get_inode(ino).unwrap().unwrap();
        let names = store.get_dirents(ino).unwrap();
        let is_dir = |ino: &u64| store.get_inode(*ino).unwrap().unwrap().ftype == inode.ftype;
        if inode.ftype == FType3::Dir {
            let dirs = names.values().filter(|ino| is_dir(ino)).count();
            assert_eq!(inode.nlink as usize, 2 + dirs, "{path}");
        }
        let below = names.into_iter();
        waiting.extend(below.map(|(name, ino)| (ino, format!("{path}/{name}"))));
        let size = usize::try_from(inode.size).unwrap();
        let data = store.read_upper_range(ino, 0, size, inode.size).unwrap();
        let data = inode
            .symlink_target
            .clone()
            .map_or(data, String::into_bytes);
        let target = inode.symlink_target.as_deref();
        let is_made_here = target.is_some_and(|target| is_worktree_exclude_link(&path, target));
        let mtime = if inode.ftype == FType3::Dir || is_made_here {
            0
        } else {
            inode.mtime_ns
        };
        let entry = (
            format!("{:?}", inode.ftype),
            inode.mode,
            mtime,
            blake3::hash(&data),
        );
        found.insert(path, entry);
    }
    found
}

/// Names in one directory that has other names in it too.
const NAMES: [&str; 5] = ["a", "b", "c", "d", "target"];

fn some_path(random: &mut Random) -> String {
    let roots = [
        "ws/dev",
        "ws/dev",
        "ws/dev",
        "repo/.git/refs/heads",
        "repo/.git/objects",
        "repo/.git/worktrees/dev",
        "repo/.git/info",
    ];
    let mut path = (*random.pick(&roots)).to_owned();
    for _ in 0..=*random.pick(&[0, 0, 0, 1, 1, 2]) {
        path = format!("{path}/{}", random.pick(&NAMES));
    }
    path
}

fn some_op(random: &mut Random, number: usize) -> Op {
    let path = some_path(random);
    let to = some_path(random);
    match random.below(16) {
        0..=5 => {
            let sizes = [0, 1, 900, 70_000, 1_200_000];
            let len = *random.pick(&sizes);
            let data = number.to_le_bytes().into_iter().cycle().take(len);
            Op::Write {
                path,
                data: data.collect(),
            }
        }
        6 | 7 => Op::Mkdir(path),
        8 => Op::Symlink {
            path,
            target: format!("to-{number}"),
        },
        9 => Op::Link { from: path, to },
        10 | 11 => Op::Rename { from: path, to },
        12 => Op::Remove(path),
        13 => Op::Rmdir(path),
        14 => Op::Chmod {
            path,
            mode: *random.pick(&[0o700, 0o711, 0o750, 0o755]),
        },
        _ => Op::Touch(path),
    }
}

/// Whether a mount refuses what the disk allows, or keeps what a pass does not look at.
fn is_comparable(op: &Op) -> bool {
    let parts = |path: &str| {
        let part = path.split('/').take(3).collect::<Vec<_>>().join("/");
        let is_ignored = path.starts_with("ws/") && path.split('/').any(|name| name == "target");
        (part, is_ignored)
    };
    match op {
        // The slices of a mount are file systems of their own for a hard link.
        Op::Link { from, to } => {
            parts(from) == parts(to) && from.starts_with("ws/") && !parts(from).1
        }
        _ => true,
    }
}

/// How much the histories have tried, so that they cannot become empty unnoticed.
#[derive(Default)]
struct Tried {
    done: usize,
    edited: usize,
}

/// Numbers of operations in one history.
const OPS: usize = 160;

/// One history. A pass runs after some operations and sees what they have left together.
async fn run_history(seed: u64) -> Tried {
    let mut tried = Tried::default();
    let mut random = Random(seed);
    let mount_dir = private_dir();
    let mount = Mount::new(open(mount_dir.path())).await;
    let mut copy = Copy::new();
    for number in 0..OPS {
        let op = some_op(&mut random, number);
        if !is_comparable(&op) {
            continue;
        }
        let on_disk = copy.apply(&op, number);
        let on_mount = mount.apply(&op, number).await;
        assert_eq!(on_disk, on_mount, "seed {seed}, {number}: {op:?}");
        tried.done += usize::from(on_disk);
        if random.below(4) > 0 {
            continue;
        }
        let purpose = *random.pick(&[PassPurpose::Awaited, PassPurpose::Background]);
        tried.edited += copy.pass(purpose).len();
        assert_same(&copy, mount.vfs(), &format!("seed {seed} after {number}"));
        // Nothing has changed since, so nothing is an edit.
        assert_eq!(copy.pass(PassPurpose::Awaited), [""; 0]);
        if random.below(6) == 0 {
            copy = copy.with_new_daemon();
        }
    }
    tried
}

/// After each of many histories, the store has what the same calls over NFS would have left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_leaves_the_store_as_the_same_calls_over_nfs_would() {
    let histories = (0..24).map(|seed| tokio::spawn(run_history(seed)));
    let mut all = Tried::default();
    for history in histories.collect::<Vec<_>>() {
        let tried = history.await.unwrap();
        all.done += tried.done;
        all.edited += tried.edited;
    }
    let Tried { done, edited } = all;
    assert!(done > 900 && edited > 700, "{done} {edited}");
}

fn assert_same(copy: &Copy, mount: &SpaceVfs, when: &str) {
    for root in ["ws/dev", "repo/.git"] {
        let is_kept = |path: &String| {
            // Ignored files never come from the disk.
            root == "repo/.git" || !path.split('/').any(|name| name == "target")
        };
        let [mut found, mut expected] = [copy.vfs(), mount].map(|vfs| stored(vfs, root));
        found.retain(|path, _| is_kept(path));
        expected.retain(|path, _| is_kept(path));
        assert_eq!(found, expected, "{when}: {root}");
    }
    let [found, expected] = [copy.vfs(), mount].map(|vfs| vfs.store().edits().unwrap());
    let ws = WorkspaceName::new("dev").unwrap();
    assert_eq!(found.state(&ws), expected.state(&ws), "{when}");
    assert_eq!(found.unpublished(), expected.unpublished(), "{when}");
}

/// The snapshot is confirmed, so what is flushed can be told from what is edited afterwards.
#[test]
fn only_what_changes_after_a_flush_is_uploaded_again() {
    let mut copy = Copy::new();
    let write = |copy: &mut Copy, path: &str, data: &[u8], number| {
        let (path, data) = (path.to_owned(), data.to_vec());
        assert!(copy.apply(&Op::Write { path, data }, number));
    };
    write(&mut copy, "ws/dev/a", b"one", 1);
    write(&mut copy, "ws/dev/b", b"two", 1);
    assert_eq!(copy.pass(PassPurpose::Awaited), ["ws/dev/a", "ws/dev/b"]);
    let ws = WorkspaceName::new("dev").unwrap();
    let unflushed = |copy: &Copy| copy.vfs().unflushed_content(&ws).unwrap().files;
    assert_eq!(unflushed(&copy), 2);
    confirm(copy.vfs());
    assert_eq!(unflushed(&copy), 0);
    // The same content again, as a build or a checkout writes it, is another file on the disk.
    write(&mut copy, "ws/dev/a", b"one", 1);
    assert_eq!(copy.pass(PassPurpose::Awaited), [""; 0]);
    assert!(!copy.vfs().store().edits().unwrap().is_unflushed(&ws));
    write(&mut copy, "ws/dev/b", b"new", 1);
    assert_eq!(copy.pass(PassPurpose::Awaited), ["ws/dev/b"]);
    assert_eq!(unflushed(&copy), 1);
}

#[test]
fn many_files_are_taken_over_in_several_transactions() {
    for count in [
        TAKEN_BATCH_FILES - 1,
        TAKEN_BATCH_FILES,
        TAKEN_BATCH_FILES + 1,
    ] {
        let mut copy = Copy::new();
        let before = copy.transactions;
        for number in 0..count {
            let path = format!("ws/dev/{number}");
            let data = vec![1];
            assert!(copy.apply(&Op::Write { path, data }, 1));
        }
        assert_eq!(copy.pass(PassPurpose::Background).len(), count);
        let expected = if count > TAKEN_BATCH_FILES { 2 } else { 1 };
        assert_eq!(copy.transactions - before, expected, "{count}");
    }
}

fn file<'v>(vfs: &'v SpaceVfs, path: &str, data: &[u8]) -> Result<DiskFile<'v>> {
    let time = DiskTime {
        seconds: 1,
        nanos: 0,
    };
    let state = DiskState {
        ino: 9,
        kind: DiskKind::File,
        mode: 0o644,
        size: data.len() as u64,
        mtime: time,
        ctime: time,
    };
    let read = vfs.read_from_disk(&dev(), path, &state, &mut Cursor::new(data))?;
    Ok(DiskFile {
        path: path.into(),
        noted: Noted {
            state,
            is_settled: false,
        },
        is: OnDiskAs::File(read),
    })
}

fn take(vfs: &SpaceVfs, path: &str, data: &[u8]) -> Result<TakenOver> {
    let mut change = TakeOver::new(dev());
    change.store(file(vfs, path, data)?);
    vfs.take_over(change)
}

/// A pause holds the calls of clients back, and a pass has to store what they wrote before it.
/// Only a workspace that is not held takes nothing.
#[tokio::test]
async fn a_pause_does_not_stop_a_pass() {
    let dir = private_dir();
    let gate = Arc::new(Switch::default());
    let vfs = open(dir.path()).with_lease_gate(Arc::clone(&gate) as Arc<dyn LeaseGate>);
    place(&vfs);
    let root = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    for (number, writes) in [Writes::Held, Writes::Refused].into_iter().enumerate() {
        gate.set("dev", writes);
        let name = number.to_string();
        assert_eq!(take(&vfs, &name, b"new").unwrap().edited, [name.as_str()]);
    }
    let how = CreateHow3::Unchecked(SAttr3::default());
    assert!(vfs.create(root, "client", how).await.is_err());
    vfs.fence_workspace(&WorkspaceName::new("dev").unwrap());
    assert!(take(&vfs, "0", b"newer").is_err());
}

const MIB: usize = 1024 * 1024;

/// Wait until the store in `volume` keeps space for removing files.
async fn wait_for_reserve(volume: &Path) {
    let file = volume.join("store/reserve");
    let is_kept = || {
        let meta = file.metadata();
        meta.is_ok_and(|meta| meta.len() == STORE_RESERVE_FILE_BYTES)
    };
    for _ in 0..10_000 {
        if is_kept() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no reserve");
}

/// Fill the store in pieces that are each `len` long, until one is refused. Returns how many fit.
fn fill_store(vfs: &SpaceVfs, len: usize) -> usize {
    for number in 0..1_000 {
        let taken = take(vfs, &format!("big-{len}-{number}"), &vec![7; len]);
        if let Err(err) = taken {
            assert!(is_out_of_space(&err), "{err}");
            return number;
        }
    }
    panic!("the volume is never full");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_volume_loses_neither_the_last_version_nor_the_new_one() {
    let volume = Volume::mounted().await;
    let vfs = open(&volume.path().join("store"));
    place(&vfs);
    wait_for_reserve(&volume.path()).await;
    take(&vfs, "small", b"first").unwrap();
    // Both kinds of content: what is held in memory, and what is staged.
    assert!(fill_store(&vfs, 4 * MIB) > 0);
    // How much of the last large file would have fitted differs, so this can be none.
    fill_store(&vfs, MIB / 2);
    let other = volume.path().join("other");
    fill(&other);
    let extents = |vfs: &SpaceVfs| std::fs::read_dir(vfs.store().upper_dir()).unwrap().count();
    vfs.store().sync().unwrap();
    let before = (
        stored(&vfs, "ws/dev"),
        vfs.noted_files(&dev()).unwrap(),
        extents(&vfs),
    );
    for data in [&b"second"[..], &vec![2; 3 * MIB]] {
        let refused = take(&vfs, "small", data).unwrap_err();
        assert!(is_out_of_space(&refused), "{refused}");
        vfs.store().sync().unwrap();
        let after = (
            stored(&vfs, "ws/dev"),
            vfs.noted_files(&dev()).unwrap(),
            extents(&vfs),
        );
        assert!(after == before, "something has changed");
    }
    // Names can go all the same, and make room for what waits.
    let mut change = TakeOver::new(dev());
    let largest = format!("big-{}-0", 4 * MIB);
    change.remove(&largest);
    assert_eq!(vfs.take_over(change).unwrap().edited, [largest]);
    std::fs::remove_file(other).unwrap();
    vfs.store().sync().unwrap();
    take(&vfs, "small", b"second").unwrap();
    drop(vfs);
    let vfs = open(&volume.path().join("store"));
    let small = vfs.lookup_rel_path("ws/dev/small").unwrap().unwrap();
    let read = vfs.store().read_upper_range(small, 0, 6, 6).unwrap();
    assert_eq!(read, b"second");
}

/// Finds the only chunk of the files that [`fill_store`] writes.
struct Sevens;

const PIECE: usize = LOCAL_EXTENT_BYTES * 4;

#[async_trait]
impl ChunkHydrator for Sevens {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        let chunk = vec![7; PIECE];
        Ok((Blake3Digest::hash(&chunk) == *digest).then_some(chunk))
    }

    fn can_find(&self, _: &Blake3Digest) -> bool {
        true
    }
}

/// What the flush of a file with two chunks reports.
fn flushed(vfs: &SpaceVfs, path: &str) -> FlushedFile {
    let ino = vfs.lookup_rel_path(path).unwrap().unwrap();
    let inode = vfs.store().get_inode(ino).unwrap().unwrap();
    let chunk = |offset| ChunkRef {
        offset,
        len: u32::try_from(PIECE).unwrap(),
        blake3: Blake3Digest::hash(&vec![7; PIECE]),
    };
    let manifest = vec![chunk(0), chunk(PIECE as u64)];
    FlushedFile {
        ino,
        content_ns: inode.content_ns,
        payload: InodePayload::Chunked {
            manifest_blake3: hash_manifest(&manifest).unwrap(),
        },
        manifest: Some(Arc::new(manifest)),
    }
}

/// Files that are uploaded give up their space for a pass as they do for a client.
#[tokio::test(flavor = "multi_thread")]
async fn flushed_files_make_room_for_new_ones() {
    let volume = Volume::mounted().await;
    let vfs = open_with(&volume.path().join("store"), Arc::new(Sevens));
    place(&vfs);
    wait_for_reserve(&volume.path()).await;
    let count = fill_store(&vfs, PIECE * 2);
    let chunks = [Blake3Digest::hash(&vec![7; PIECE])];
    vfs.carry_chunks(&WorkspaceName::new("dev").unwrap(), Arc::new(chunks.into()));
    let files =
        (0..count).map(|number| flushed(&vfs, &format!("ws/dev/big-{}-{number}", PIECE * 2)));
    vfs.record_flushed(&files.collect::<Vec<_>>()).unwrap();
    take(&vfs, "new", &vec![1; PIECE * 2]).unwrap();
    let ino = vfs.lookup_rel_path("ws/dev/new").unwrap().unwrap();
    let len = PIECE * 2;
    let read = vfs
        .store()
        .read_upper_range(ino, 0, len, len as u64)
        .unwrap();
    assert!(read == vec![1; len]);
}

//! A Space whose local store is on a full volume.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use async_trait::async_trait;
use space_core::{
    model::{Blake3Digest, ChunkRef, InodePayload, SpaceName, WorkspaceName},
    Result,
};
use space_nfs::{
    limits::{STORE_RESERVE_BYTES, STORE_RESERVE_FILE_BYTES},
    proto::{nfs_proc, CreateHow3, NfsStat3, SAttr3, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, FlushedFile, Kept,
    NfsEndpoint, NfsServer, NfsServerHandle, SpaceVfs, Staged, VolumeSpace,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc,
    },
    time::{Duration, Instant},
};
use support::{
    kernel::{can_mount, is_password_wanted},
    private_dir,
    volume::{fill, is_busy, why_not_attached, Volume, VOLUME_BYTES},
    Attrs, RpcClient,
};

const MIB: u64 = 1024 * 1024;
const NO_SPACE: u32 = NfsStat3::NoSpc as u32;

/// Every file is one chunk that repeats a letter.
struct Letters;

fn letters(letter: u8) -> Vec<u8> {
    vec![letter; 60_000]
}

#[async_trait]
impl ChunkHydrator for Letters {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        let mut chunks = (b'a'..=b'z').map(letters);
        Ok(chunks.find(|chunk| Blake3Digest::hash(chunk) == *digest))
    }

    fn can_find(&self, _: &Blake3Digest) -> bool {
        true
    }
}

async fn volume_space(client: &mut RpcClient, root: &[u8]) -> VolumeSpace {
    let mut w = XdrWriter::new();
    w.write_opaque(root);
    let args = w.into_bytes();
    let reply = client.call(NFS_PROGRAM, nfs_proc::FSSTAT, &args).await;
    let mut r = XdrReader::new(&reply);
    // The status, and the attributes of the root directory.
    for word in 0..(1 + 1 + 21) {
        let value = r.read_u32().unwrap();
        assert!(value == u32::from(word == 1) || word > 1, "{word}: {value}");
    }
    let mut next = || r.read_u64().unwrap();
    VolumeSpace {
        total_bytes: next(),
        free_bytes: next(),
        available_bytes: next(),
        total_files: next(),
        free_files: next(),
        available_files: next(),
    }
}

fn space_on(volume: &Path) -> Arc<SpaceVfs> {
    let store = EncryptedLocalStore::open(&volume.join("store"), [7; 32], 1 << 30).unwrap();
    let name = SpaceName::new("alpha").unwrap();
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(name, Arc::new(store), Arc::new(Letters), policy).unwrap();
    vfs.activate_workspace_lease(&WorkspaceName::new("dev").unwrap())
        .unwrap();
    for letter in b'a'..=b'c' {
        let content = letters(letter);
        let blake3 = Blake3Digest::hash(&content);
        let chunk = InodePayload::SingleChunk { blake3 };
        // A directory for each, so that reading one does not fetch the others too.
        let path = format!("ws/dev/{}/cold", char::from(letter));
        let size = content.len() as u64;
        vfs.seed_remote_file(&path, 0o644, size, chunk, None, false)
            .unwrap();
    }
    Arc::new(vfs)
}

/// Wait until the store in `volume` keeps space for removing files.
async fn wait_for_reserve(volume: &Path) {
    let file = volume.join("store/reserve");
    let started = Instant::now();
    while !file
        .metadata()
        .is_ok_and(|meta| meta.len() == STORE_RESERVE_FILE_BYTES)
    {
        assert!(started.elapsed() < Duration::from_secs(60), "no reserve");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn sized(size: u64) -> Attrs {
    Attrs {
        size: Some(size),
        ..Attrs::default()
    }
}

/// A mounted Space with `ws/dev/{a,b,c}/cold`, whose content is remote, on a volume of its own.
struct Mounted {
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    client: RpcClient,
    root: Vec<u8>,
    dev: Vec<u8>,
    cold: Vec<Vec<u8>>,
    volume: Volume,
    _sockets: tempfile::TempDir,
}

impl Mounted {
    async fn new() -> Self {
        let volume = Volume::mounted().await;
        let vfs = space_on(&volume.path());
        wait_for_reserve(&volume.path()).await;
        let sockets = private_dir();
        let endpoint = NfsEndpoint::UnixSocket(sockets.path().join("nfs.sock"));
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("alpha", &server).await;
        let mut dev = root.clone();
        for name in ["ws", "dev"] {
            dev = client.lookup(&dev, name).await.1.unwrap();
        }
        let mut cold = Vec::new();
        for letter in ["a", "b", "c"] {
            let parent = client.lookup(&dev, letter).await.1.unwrap();
            cold.push(client.lookup(&parent, "cold").await.1.unwrap());
        }
        Self {
            vfs,
            server,
            client,
            root,
            dev,
            cold,
            volume,
            _sockets: sockets,
        }
    }

    async fn space(&mut self) -> VolumeSpace {
        volume_space(&mut self.client, &self.root).await
    }

    /// Let something else take all that is free. Returns its file.
    async fn fill(&mut self, name: &str) -> std::path::PathBuf {
        let path = self.volume.path().join(name);
        fill(&path);
        assert_eq!(self.space().await.available_bytes, 0);
        path
    }

    async fn new_file(&mut self, name: &str, content: &[u8]) -> Vec<u8> {
        let made = self.client.create_unchecked(&self.dev, name).await;
        let file = made.1.unwrap();
        assert_eq!(self.client.write_file(&file, 0, content).await.0, 0);
        file
    }

    async fn assert_cold(&mut self, index: usize, is_cached: bool) {
        let content = letters(b"abc"[index]);
        let digest = Blake3Digest::hash(&content);
        let read = self.client.read_file(&self.cold[index], 0, 60_000).await;
        assert_eq!(read, (0, content));
        assert_eq!(self.vfs.store().has_cached_chunk(&digest), is_cached);
    }
}

#[tokio::test]
async fn on_a_full_volume_writes_fail_as_such_and_remote_files_stay_readable() {
    if !can_mount() {
        return;
    }
    let mut at = Mounted::new().await;
    let before = at.space().await;
    assert!(
        before.total_bytes.abs_diff(VOLUME_BYTES) < 8 * MIB,
        "{before:?}"
    );
    assert!(before.available_bytes <= before.free_bytes - STORE_RESERVE_BYTES);
    assert!(before.available_files > 0, "{before:?}");

    // A file gets what the volume has except for the reserve of the store.
    let block = vec![9; 512 * 1024];
    let large = at.new_file("large", &block).await;
    let mut written = block.len() as u64;
    let refused = loop {
        let status = at.client.write_file(&large, written, &block).await.0;
        if status != 0 {
            break status;
        }
        written += block.len() as u64;
        assert!(written < VOLUME_BYTES);
    };
    assert_eq!(refused, NO_SPACE);
    assert!(
        written.abs_diff(before.available_bytes) < 8 * MIB,
        "{written}, {before:?}"
    );
    assert!(at.space().await.available_bytes < 2 * MIB);
    assert_eq!(at.client.getattr(&large).await.size, written);
    // Chunks and small changes still have room.
    at.assert_cold(0, true).await;
    assert_eq!(at.client.mkdir(&at.dev, "directory").await.0, 0);

    let other = at.fill("other").await;
    let uncached = at.vfs.store().cache_stats().uncached_chunks;
    at.assert_cold(1, false).await;
    assert_eq!(at.vfs.store().cache_stats().uncached_chunks, uncached + 1);
    for file in [&large, &at.cold[1].clone()] {
        assert_eq!(at.client.write_file(file, 0, b"more").await.0, NO_SPACE);
    }
    at.assert_cold(1, false).await;
    assert_eq!(at.client.create_unchecked(&at.dev, "new").await.0, NO_SPACE);
    assert_eq!(at.client.mkdir(&at.dev, "new").await.0, NO_SPACE);
    assert_eq!(at.client.link(&large, &at.dev, "new").await, NO_SPACE);
    assert_eq!(
        at.client.lookup(&at.dev, "new").await.0,
        NfsStat3::NoEnt as u32
    );

    // Nothing has to be opened again once there is room.
    std::fs::remove_file(other).unwrap();
    assert_eq!(at.client.remove(&at.dev, "large").await, 0);
    at.new_file("new", &block).await;
    at.assert_cold(2, true).await;
    at.server.shutdown().await;
}

#[tokio::test]
async fn on_a_full_volume_files_can_be_removed_and_nothing_is_lost_by_what_fails() {
    if !can_mount() {
        return;
    }
    let mut at = Mounted::new().await;
    let long = |letter: u8| vec![letter; 100_000];
    at.new_file("removed", &long(1)).await;
    let shorter = at.new_file("shorter", &long(2)).await;
    let source = at.new_file("source", &long(3)).await;
    let target = at.new_file("target", &long(4)).await;

    // What frees space, or takes none, goes on with the space that the store has kept for it.
    let other = at.fill("other").await;
    assert_eq!(at.client.remove(&at.dev, "removed").await, 0);
    assert_eq!(at.client.setattr(&shorter, &sized(70_000)).await, 0);
    let read = at.client.read_file(&shorter, 0, 100_000).await;
    assert_eq!(read, (0, vec![2; 70_000]));
    assert_eq!(at.client.create_unchecked(&at.dev, "new").await.0, NO_SPACE);

    // Then that is taken as well, and what fails has changed nothing.
    let another = at.fill("another").await;
    assert_eq!(at.client.remove(&at.dev, "target").await, NO_SPACE);
    let renamed = at.client.rename(&at.dev, "source", &at.dev, "target").await;
    assert_eq!(renamed.0, NO_SPACE);
    assert_eq!(at.client.setattr(&target, &sized(10)).await, NO_SPACE);
    let emptied = at.client.create_with(&at.dev, "target", &sized(0)).await;
    assert_eq!(emptied.0, NO_SPACE);
    for (name, file, letter) in [("source", &source, 3), ("target", &target, 4)] {
        let found = at.client.lookup(&at.dev, name).await.1.unwrap();
        assert_eq!(&found, file);
        let content = at.client.read_file(&found, 0, 200_000).await;
        assert_eq!(content, (0, long(letter)), "{name}");
    }

    for file in [other, another] {
        std::fs::remove_file(file).unwrap();
    }
    let renamed = at.client.rename(&at.dev, "source", &at.dev, "target").await;
    assert_eq!(renamed.0, 0);
    assert_eq!(at.client.lookup(&at.dev, "target").await.1.unwrap(), source);
    let content = at.client.read_file(&source, 0, 200_000).await;
    assert_eq!(content, (0, long(3)));
    wait_for_reserve(&at.volume.path()).await;
    at.server.shutdown().await;
}

/// The space that is kept is also enough to open the store, and then to remove files.
#[tokio::test]
async fn a_store_on_a_full_volume_opens_and_files_can_be_removed() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let vfs = space_on(&volume.path());
    wait_for_reserve(&volume.path()).await;
    let dev = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let kept = vfs.create(dev, "kept", how).await.unwrap().ino;
    let content = vec![5; 100_000];
    vfs.write(kept, 0, &content).await.unwrap();
    vfs.create(dev, "removed", how).await.unwrap();
    drop(vfs);
    fill(&volume.path().join("other"));

    let store = EncryptedLocalStore::open(&volume.path().join("store"), [7; 32], 1 << 30).unwrap();
    let policy = ColdReadPolicy::default();
    let name = SpaceName::new("alpha").unwrap();
    let vfs = SpaceVfs::new(name, Arc::new(store), Arc::new(Letters), policy).unwrap();
    vfs.activate_workspace_lease(&WorkspaceName::new("dev").unwrap())
        .unwrap();
    let full = vfs.create(dev, "new", how).await.unwrap_err();
    assert_eq!(full.0, NfsStat3::NoSpc);
    vfs.remove(dev, "removed").await.unwrap();
    assert_eq!(vfs.read(kept, 0, 200_000).await.unwrap().data, content);
}

/// The volume becomes full when the second chunk of a file is fetched for the first time.
struct Filling(std::path::PathBuf, AtomicBool);

#[async_trait]
impl ChunkHydrator for Filling {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        if *digest == Blake3Digest::hash(&letters(b'b')) && !self.1.swap(true, SeqCst) {
            fill(&self.0);
        }
        Letters.fetch_chunk(digest, intent).await
    }
}

/// Content that does not fit leaves no part of itself, although the volume is full.
#[tokio::test]
async fn content_that_cannot_be_stored_gives_its_space_back() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let store = EncryptedLocalStore::open(&volume.path().join("store"), [7; 32], 1 << 30).unwrap();
    let other = volume.path().join("other");
    let (name, hydrator) = (
        SpaceName::new("alpha").unwrap(),
        Filling(other.clone(), AtomicBool::new(false)),
    );
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(name, Arc::new(store), Arc::new(hydrator), policy).unwrap();
    let manifest = [(b'a', 0), (b'b', 60_000)].map(|(letter, offset)| ChunkRef {
        blake3: Blake3Digest::hash(&letters(letter)),
        offset,
        len: 60_000,
    });
    let payload = InodePayload::Chunked {
        manifest_blake3: Blake3Digest::hash(b"manifest"),
    };
    let path = "ws/dev/target/file";
    let file = vfs.seed_remote_file(path, 0o644, 120_000, payload, Some(manifest.into()), false);
    let file = file.unwrap();
    wait_for_reserve(&volume.path()).await;

    let full = vfs.store_content(file).await.unwrap_err();
    assert!(full.to_string().contains("is full"), "{full}");
    let parts = || std::fs::read_dir(vfs.store().upper_dir()).unwrap().count();
    assert_eq!(parts(), 0);
    let read = vfs.read(file, 60_000, 60_000).await.unwrap();
    assert_eq!(read.data, letters(b'b'));

    std::fs::remove_file(other).unwrap();
    assert!(matches!(vfs.store_content(file).await, Ok(Kept::Here)));
    assert_eq!(parts(), 2);
}

/// Write a file of one chunk, and return how a snapshot stores it.
async fn small_file(vfs: &SpaceVfs, dir: u64, name: &str) -> FlushedFile {
    let how = CreateHow3::Unchecked(SAttr3::default());
    let ino = vfs.create(dir, name, how).await.unwrap().ino;
    vfs.write(ino, 0, &letters(b'd')).await.unwrap();
    let blake3 = Blake3Digest::hash(&letters(b'd'));
    FlushedFile {
        ino,
        content_ns: vfs.store().get_inode(ino).unwrap().unwrap().content_ns,
        payload: InodePayload::SingleChunk { blake3 },
        manifest: None,
    }
}

/// Small changes to the database get the space of flushed files as well.
#[tokio::test]
async fn on_a_full_volume_flushed_files_make_room_for_new_names() {
    if !can_mount() {
        return;
    }
    for kind in ["link", "file", "directory", "symlink"] {
        let volume = Volume::mounted().await;
        let vfs = space_on(&volume.path());
        wait_for_reserve(&volume.path()).await;
        let dev = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
        let mut flushed = Vec::new();
        for index in 0..400 {
            flushed.push(small_file(&vfs, dev, &format!("flushed-{index}")).await);
        }
        let workspace = WorkspaceName::new("dev").unwrap();
        let chunk = Blake3Digest::hash(&letters(b'd'));
        vfs.carry_chunks(&workspace, Arc::new([chunk].into()));
        fill(&volume.path().join("other"));

        let (ino, attributes) = (flushed[0].ino, SAttr3::default());
        let change = || async {
            match kind {
                "link" => vfs.link(ino, dev, kind).err().map(|err| err.0),
                "file" => {
                    let how = CreateHow3::Unchecked(attributes);
                    vfs.create(dev, kind, how).await.err().map(|err| err.0)
                }
                "directory" => vfs.mkdir(dev, kind, attributes).err().map(|err| err.0),
                _ => {
                    let made = vfs.symlink(dev, kind, "target", attributes);
                    made.err().map(|err| err.0)
                }
            }
        };
        assert_eq!(change().await, Some(NfsStat3::NoSpc), "{kind}");
        vfs.record_flushed(&flushed).unwrap();
        assert_eq!(change().await, None, "{kind}");
        assert!(vfs.lookup(dev, kind).is_ok());
    }
}

/// Flushed files make room for new edits, the ones that were changed first before the others.
/// What is kept for a snapshot under way comes next. Edits that are not flushed stay.
#[tokio::test]
async fn on_a_full_volume_flushed_files_make_room_for_edits() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let vfs = space_on(&volume.path());
    wait_for_reserve(&volume.path()).await;
    let dev = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    let mut flushed = Vec::new();
    for index in 0..200 {
        flushed.push(small_file(&vfs, dev, &format!("flushed-{index}")).await);
    }
    let with_extents = || {
        let inodes = flushed.iter().map(|file| vfs.store().get_inode(file.ino));
        let kept: Vec<bool> = inodes
            .map(|inode| inode.unwrap().unwrap().has_extents)
            .collect();
        assert!(kept.is_sorted(), "the oldest go first");
        kept.into_iter().filter(|kept| *kept).count()
    };
    let mib = |count: usize, byte: u8| vec![byte; count * 1024 * 1024];
    let how = CreateHow3::Unchecked(SAttr3::default());
    let large = vfs.create(dev, "large", how).await.unwrap().ino;
    let mut end = 0;
    let refused = loop {
        match vfs.write(large, end, &mib(1, 1)).await {
            Ok(_) => end += MIB,
            Err(refused) => break refused,
        }
        assert!(end < VOLUME_BYTES);
    };
    assert_eq!((refused.0, with_extents()), (NfsStat3::NoSpc, 200));

    let workspace = WorkspaceName::new("dev").unwrap();
    let chunk = Blake3Digest::hash(&letters(b'd'));
    vfs.carry_chunks(&workspace, Arc::new([chunk].into()));
    vfs.record_flushed(&flushed).unwrap();
    // One batch of 64 files is not enough for this, and two are.
    let begun = vfs.begin_capture(&workspace, false).unwrap();
    vfs.write(large, end, &mib(6, 2)).await.unwrap();
    assert_eq!(vfs.store().pinned_extents(), 0, "it would keep all of them");
    drop(begun);
    assert_eq!(with_extents(), 200 - 2 * 64);
    for file in [&flushed[0], &flushed[199]] {
        let read = vfs.read(file.ino, 0, 60_000).await.unwrap().data;
        assert_eq!(read, letters(b'd'));
    }

    // A snapshot keeps what the file was, until somebody needs the space.
    let capture = vfs.begin_capture(&workspace, false).unwrap();
    capture.pin.narrow([large].into());
    vfs.write(large, 0, &mib(3, 3)).await.unwrap();
    assert_eq!(vfs.store().pinned_extents(), 3 * 16);
    while vfs.store().pinned_extents() > 0 {
        vfs.write(large, end + 6 * MIB, &mib(2, 4)).await.unwrap();
        end += 2 * MIB;
        assert!(end < VOLUME_BYTES);
    }
    assert_eq!(with_extents(), 0, "flushed files go before");
    drop(capture);
    for (offset, byte) in [(0, 3), (3 * MIB, 1), (end + 5 * MIB, 4)] {
        let read = vfs.read(large, offset, 1024 * 1024).await.unwrap().data;
        assert!(read == mib(1, byte), "{offset}");
    }
    // Now there is nothing left to give up.
    let full = vfs.write(large, end + 6 * MIB, &mib(8, 5)).await;
    assert_eq!(full.unwrap_err().0, NfsStat3::NoSpc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_too_large_to_publish_on_a_full_disk_stays_where_it_was() {
    if !can_mount() {
        return;
    }
    let mut at = Mounted::new().await;
    let workspace = WorkspaceName::new("big").unwrap();
    let blake3 = Blake3Digest::hash(&letters(b'd'));
    let file = |_| Staged::file(0o644, 60_000, InodePayload::SingleChunk { blake3 }, None).unwrap();
    let files = (0..60_000).map(|index| (format!("{index}"), file(index)));
    let tree = Staged::dir(0o755, files.collect());
    let tree = Staged::dir(0o755, [("new".to_owned(), tree)].into());
    at.vfs
        .publish_workspace(tree, &workspace, |_| Ok(()))
        .unwrap();
    at.vfs.activate_workspace_lease(&workspace).unwrap();
    let ino = |path| at.vfs.lookup_rel_path(path).unwrap().unwrap();
    let (from, to) = (ino("ws/big"), ino("artifacts"));
    wait_for_reserve(&at.volume.path()).await;
    let other = at.fill("other").await;
    let refused = at.vfs.rename(from, "new", to, "v1");
    assert_eq!(refused.unwrap_err().0, NfsStat3::NoSpc);
    // The store still takes what it has space for.
    std::fs::remove_file(other).unwrap();
    assert_eq!(at.client.mkdir(&at.dev, "directory").await.0, 0);
    assert_eq!(at.vfs.list_artifacts(None).await.unwrap().artifacts, []);
    at.server.shutdown().await;
}

#[test]
fn what_this_machine_lacks_is_said() {
    let dir = std::path::Path::new("/Volumes/external/tmp");
    let refused = b"hdiutil: WARNING: deprecated.\nhdiutil: attach failed - Permission denied\n";
    let why = why_not_attached(refused, dir);
    assert!(
        why.contains("/Volumes/external/tmp") && why.contains("TMPDIR="),
        "{why}"
    );
    let other = b"hdiutil: attach failed - no mountable file systems\n";
    assert_eq!(why_not_attached(other, dir), "");
    assert!(is_password_wanted(b"sudo: a password is required\n"));
    assert!(!is_password_wanted(b"cat: a password is required\n"));
    assert!(!is_password_wanted(b""));
}

#[test]
fn only_a_busy_system_is_asked_again() {
    let warning = "hdiutil: WARNING: 'hdiutil create -size ...' is deprecated.\n";
    let failed =
        |why: &str| is_busy(format!("{warning}hdiutil: create failed - {why}\n").as_bytes());
    assert!(failed("Resource busy"));
    assert!(!failed("No space left on device"));
    assert!(!failed("File exists"));
    assert!(!is_busy(warning.as_bytes()));
    assert!(!is_busy(b""));
}

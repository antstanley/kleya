use super::*;
use crate::{
    proto::{NfsStat3, SAttr3},
    storage::EncryptedLocalStore,
    vfs::{ChunkHydrator, ColdReadPolicy},
};
use async_trait::async_trait;
use space_core::model::{ChunkRef, SpaceName, WorkspaceName};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

/// The chunks that the bucket has. With `None`, it cannot be reached.
#[derive(Default)]
struct Bucket(Mutex<Option<BTreeMap<Blake3Digest, Vec<u8>>>>);

#[async_trait]
impl ChunkHydrator for Bucket {
    async fn fetch_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        let chunks = self.0.lock().unwrap();
        let chunks = chunks.as_ref();
        let chunks = chunks.ok_or_else(|| SpaceError::Io(std::io::Error::other("offline")))?;
        Ok(chunks.get(digest).cloned())
    }
}

const PARTS: [(u8, usize); 3] = [(1, 70_000), (2, 65_536), (3, 5)];

fn part(index: usize) -> Vec<u8> {
    vec![PARTS[index].0; PARTS[index].1]
}

fn content() -> Vec<u8> {
    (0..PARTS.len()).flat_map(part).collect()
}

fn mount(dir: &Path, bucket: &Arc<Bucket>) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1024 * 1024).unwrap();
    let hydrator = Arc::clone(bucket) as Arc<dyn ChunkHydrator>;
    let space = SpaceName::new("work").unwrap();
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap();
    let main = WorkspaceName::new("main").unwrap();
    vfs.activate_workspace_lease(&main).unwrap();
    vfs
}

fn chunked(vfs: &SpaceVfs, path: &str) -> u64 {
    let mut offset = 0;
    let manifest = (0..PARTS.len()).map(|index| {
        let bytes = part(index);
        let chunk = ChunkRef {
            blake3: Blake3Digest::hash(&bytes),
            offset,
            len: u32::try_from(bytes.len()).unwrap(),
        };
        offset += bytes.len() as u64;
        chunk
    });
    let manifest: Vec<ChunkRef> = manifest.collect();
    let payload = InodePayload::Chunked {
        manifest_blake3: Blake3Digest::hash(b"manifest"),
    };
    let size = content().len() as u64;
    let seeded = vfs.seed_remote_file(path, 0o640, size, payload, Some(manifest), false);
    seeded.unwrap()
}

fn all_chunks() -> BTreeMap<Blake3Digest, Vec<u8>> {
    let parts = (0..PARTS.len()).map(part);
    parts
        .map(|part| (Blake3Digest::hash(&part), part))
        .collect()
}

fn extents(vfs: &SpaceVfs) -> usize {
    std::fs::read_dir(vfs.store.upper_dir()).unwrap().count()
}

async fn read(vfs: &SpaceVfs, ino: u64) -> std::result::Result<Vec<u8>, NfsStat3> {
    let mut read = Vec::new();
    loop {
        let next = vfs.read(ino, read.len() as u64, 1 << 20).await;
        let next = next.map_err(|(stat, _)| stat)?;
        read.extend(next.data);
        if next.eof {
            return Ok(read);
        }
    }
}

#[tokio::test]
async fn stored_content_needs_no_bucket_and_shows_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Arc::new(Bucket(Mutex::new(Some(all_chunks()))));
    let vfs = mount(dir.path(), &bucket);
    let file = chunked(&vfs, "ws/main/target/a");
    let (attr, edits) = (vfs.getattr(file).unwrap(), vfs.store.edits().unwrap());
    assert!(vfs.store_content(file).await.unwrap());
    *bucket.0.lock().unwrap() = Some(BTreeMap::new());
    assert_eq!(vfs.getattr(file).unwrap(), attr);
    assert_eq!(vfs.store.edits().unwrap(), edits);
    assert_eq!(read(&vfs, file).await.unwrap(), content());
    // A second time there is nothing to do.
    *bucket.0.lock().unwrap() = None;
    assert!(vfs.store_content(file).await.unwrap());
    drop(vfs);
    assert_eq!(read(&mount(dir.path(), &bucket), file).await, Ok(content()));
}

#[tokio::test]
async fn content_that_cannot_be_had_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Arc::new(Bucket::default());
    let vfs = mount(dir.path(), &bucket);
    let file = chunked(&vfs, "ws/main/target/a");
    assert!(matches!(
        vfs.store_content(file).await,
        Err(SpaceError::Io(_))
    ));
    // Only the last chunk is missing.
    let mut chunks = all_chunks();
    chunks.remove(&Blake3Digest::hash(&part(2)));
    *bucket.0.lock().unwrap() = Some(chunks);
    assert!(!vfs.store_content(file).await.unwrap());
    // One has another length than the manifest says.
    let mut chunks = all_chunks();
    chunks.insert(Blake3Digest::hash(&part(2)), vec![3; 4]);
    *bucket.0.lock().unwrap() = Some(chunks);
    let wrong = vfs.store_content(file).await;
    assert!(
        matches!(wrong, Err(SpaceError::Validation { .. })),
        "{wrong:?}"
    );
    assert!(vfs.store.get_inode(file).unwrap().unwrap().is_remote());
    assert_eq!(extents(&vfs), 0);

    *bucket.0.lock().unwrap() = Some(all_chunks());
    assert_eq!(read(&vfs, file).await.unwrap(), content());
}

/// Bucket that waits in the middle of a file until the test goes on.
struct Waiting {
    bucket: Bucket,
    asked: tokio::sync::Notify,
    go_on: tokio::sync::Notify,
}

#[async_trait]
impl ChunkHydrator for Waiting {
    async fn fetch_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        if *digest == Blake3Digest::hash(&part(1)) {
            self.asked.notify_one();
            self.go_on.notified().await;
        }
        self.bucket.fetch_chunk(digest).await
    }
}

#[tokio::test]
async fn a_file_that_is_deleted_meanwhile_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let waiting = Arc::new(Waiting {
        bucket: Bucket(Mutex::new(Some(all_chunks()))),
        asked: tokio::sync::Notify::new(),
        go_on: tokio::sync::Notify::new(),
    });
    let mut vfs = mount(dir.path(), &Arc::new(Bucket::default()));
    vfs.hydrator = Arc::clone(&waiting) as Arc<dyn ChunkHydrator>;
    let file = chunked(&vfs, "ws/main/target/a");
    let remove = async {
        waiting.asked.notified().await;
        let dir = vfs.lookup_rel_path("ws/main/target").unwrap().unwrap();
        assert_eq!(extents(&vfs), 2);
        let _ = vfs.remove(dir, "a").unwrap();
        waiting.go_on.notify_one();
    };
    let (stored, ()) = tokio::join!(vfs.store_content(file), remove);
    assert!(stored.unwrap());
    assert!(vfs.store.get_inode(file).unwrap().is_none());
    assert_eq!(extents(&vfs), 0);
}

#[tokio::test]
async fn a_write_waits_for_the_content_and_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Arc::new(Bucket(Mutex::new(Some(all_chunks()))));
    let vfs = mount(dir.path(), &bucket);
    let file = chunked(&vfs, "ws/main/target/a");
    let (stored, written) = tokio::join!(vfs.store_content(file), vfs.write(file, 1, b"new"));
    assert!(stored.unwrap() && written.is_ok());
    let mut expected = content();
    expected[1..4].copy_from_slice(b"new");
    assert_eq!(read(&vfs, file).await.unwrap(), expected);
}

#[tokio::test]
async fn only_remote_files_with_one_of_the_chunks_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Arc::new(Bucket(Mutex::new(Some(all_chunks()))));
    let vfs = mount(dir.path(), &bucket);
    let single = |path: &str, bytes: &[u8]| {
        let blake3 = Blake3Digest::hash(bytes);
        let payload = InodePayload::SingleChunk { blake3 };
        let seeded = vfs.seed_remote_file(path, 0o640, bytes.len() as u64, payload, None, false);
        seeded.unwrap()
    };
    let (large, small) = (chunked(&vfs, "ws/main/a"), single("ws/main/b", &part(1)));
    let other = single("ws/main/c", b"other");
    let dir_ino = vfs.lookup_rel_path("ws/main").unwrap().unwrap();
    let _ = vfs.link(small, dir_ino, "b2").unwrap();
    let find = |bytes: &[u8]| {
        let chunks = BTreeSet::from([Blake3Digest::hash(bytes), Blake3Digest::hash(b"-")]);
        let files = vfs.remote_files_with(&chunks).unwrap().into_iter();
        files
            .map(|file| (file.ino, file.names))
            .collect::<BTreeMap<_, _>>()
    };
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let of_large = (large, names(&["ws/main/a"]));
    let of_small = (small, names(&["ws/main/b", "ws/main/b2"]));
    assert_eq!(find(&part(1)), BTreeMap::from([of_large.clone(), of_small]));
    assert_eq!(find(&part(2)), BTreeMap::from([of_large]));
    assert_eq!(find(b"other").len(), 1);
    assert_eq!(find(b"none").len(), 0);
    assert_eq!(vfs.remote_files_with(&BTreeSet::new()).unwrap(), []);

    // Changed content is here, whatever the file was before.
    let size = Some(1);
    let sattr = SAttr3 {
        size,
        ..SAttr3::default()
    };
    let _ = vfs.setattr(other, sattr, None).await.unwrap_err();
    let zero = SAttr3 {
        size: Some(0),
        ..SAttr3::default()
    };
    let _ = vfs.setattr(other, zero, None).await.unwrap();
    assert_eq!(find(b"other").len(), 0);
}

use super::*;
use crate::{
    flights::{ChunkHydrator, ColdReadPolicy, FetchIntent},
    storage::{EncryptedLocalStore, Room},
};
use space_core::{
    limits::{CHUNK_MAX_BYTES, INLINE_FILE_BYTES_MAX},
    merkle::build_file_entry,
    model::{SpaceName, WorkspaceName},
};
use std::{collections::HashMap, sync::Arc};

/// Has the chunks of the files that a test has stored elsewhere.
#[derive(Default)]
struct Elsewhere(HashMap<Blake3Digest, Vec<u8>>);

#[async_trait::async_trait]
impl ChunkHydrator for Elsewhere {
    async fn fetch_chunk(&self, digest: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(digest).cloned())
    }
}

fn dev() -> DiskTree {
    DiskTree::Workspace(WorkspaceName::new("dev").unwrap())
}

fn open(dir: &std::path::Path, source: Elsewhere) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
    let space = SpaceName::new("work").unwrap();
    let policy = ColdReadPolicy::default();
    SpaceVfs::new(space, Arc::new(store), Arc::new(source), policy).unwrap()
}

fn paths(files: &[StoredFile]) -> Vec<&str> {
    files.iter().map(|file| file.path.as_str()).collect()
}

async fn read(vfs: &SpaceVfs, file: &StoredFile) -> Result<(Vec<u8>, usize)> {
    let (mut data, mut parts) = (Vec::new(), 0);
    loop {
        let part = vfs.read_for_disk(file, data.len() as u64).await?;
        if part.is_empty() {
            return Ok((data, parts));
        }
        data.extend(part);
        parts += 1;
    }
}

#[tokio::test]
async fn content_comes_in_order_from_wherever_it_is() {
    let sizes = [
        0,
        1,
        INLINE_FILE_BYTES_MAX,
        INLINE_FILE_BYTES_MAX + 1,
        CHUNK_MAX_BYTES * 3 + 7,
    ];
    let content = |size: usize| {
        let bytes = (0..size).map(|at| u8::try_from(at * 31 % 251).unwrap());
        bytes.collect::<Vec<_>>()
    };
    let mut source = Elsewhere::default();
    let mut entries = Vec::new();
    for size in sizes {
        let built = build_file_entry(size.to_string(), 0o644, 5, &content(size)).unwrap();
        for (digest, chunk) in &built.chunks {
            source.0.insert(*digest, chunk.clone());
        }
        entries.push((size, built));
    }
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path(), source);
    for (size, built) in entries {
        let path = format!("ws/dev/{size}");
        let manifest = built.manifest.map(|(_, chunks)| chunks);
        vfs.seed_remote_file(
            &path,
            0o644,
            size as u64,
            built.entry.payload,
            manifest,
            false,
        )
        .unwrap();
    }
    let files = vfs.files_for_disk(&dev()).unwrap();
    assert_eq!(files.len(), sizes.len());
    for file in &files {
        let (data, parts) = read(&vfs, file).await.unwrap();
        assert_eq!(data, content(file.path.parse().unwrap()), "{}", file.path);
        assert!(parts >= file.chunks().len());
    }
}

#[tokio::test]
async fn a_chunk_that_nobody_has_and_a_changed_file_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path(), Elsewhere::default());
    let blake3 = Blake3Digest::hash(b"lost");
    let payload = InodePayload::SingleChunk { blake3 };
    vfs.seed_remote_file("ws/dev/a", 0o644, 4_000, payload, None, false)
        .unwrap();
    let mut files = vfs.files_for_disk(&dev()).unwrap();
    let file = &mut files[0];
    assert_eq!(file.chunks(), [(0, blake3)]);
    assert!(matches!(
        vfs.read_for_disk(file, 0).await,
        Err(SpaceError::NotFound { .. })
    ));
    file.inode.content_ns += 1;
    assert!(matches!(
        vfs.read_for_disk(file, 0).await,
        Err(SpaceError::Conflict { .. })
    ));
}

#[test]
fn only_what_belongs_on_the_disk_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path(), Elsewhere::default());
    for path in ["b/c", "a", ".jj/repo", "target/x", ".gitignore"] {
        vfs.seed_remote_dir(&format!("ws/dev/{path}"), 0o755)
            .unwrap();
    }
    let files = vfs.files_for_disk(&dev()).unwrap();
    assert_eq!(paths(&files), [".gitignore", "a", "b", "b/c"]);
    let missing = DiskTree::Workspace(WorkspaceName::new("other").unwrap());
    assert!(vfs.files_for_disk(&missing).unwrap().is_empty());
}

/// Objects that others have made come to the disk, and nothing else of the repository does.
#[test]
fn only_objects_that_the_disk_lacks_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path(), Elsewhere::default());
    let repository = DiskTree::Repository;
    let add = |object: &str| {
        vfs.seed_remote_dir(&format!("repo/.git/objects/{object}"), 0o755)
            .unwrap();
    };
    add("aa");
    let missing = || {
        let files = vfs.objects_not_on_disk().unwrap();
        let paths = paths(&files).into_iter();
        paths.map(str::to_owned).collect::<Vec<_>>()
    };
    // Until the repository is there, all of it is still to be written.
    assert_eq!(missing(), [""; 0]);
    vfs.set_disk_tree(&repository, Some(TreeState::New))
        .unwrap();
    assert_eq!(missing(), [""; 0]);
    vfs.set_disk_tree(&repository, Some(TreeState::Placed))
        .unwrap();
    add("aa/b");
    add("cc");
    vfs.seed_remote_dir("repo/.git/refs/heads", 0o755).unwrap();
    vfs.seed_remote_dir("repo/.git/objects/pack/tmp_pack_1", 0o755)
        .unwrap();
    let objects = [
        ".git/objects/aa",
        ".git/objects/aa/b",
        ".git/objects/cc",
        ".git/objects/pack",
    ];
    assert_eq!(missing(), objects);
}

#[test]
fn a_path_ends_at_the_limit_of_names() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path(), Elsewhere::default());
    // `ws/dev` are two of the names.
    let deepest = ["d"; PATH_DEPTH_MAX - 2].join("/");
    vfs.seed_remote_dir(&format!("ws/dev/{deepest}/d"), 0o755)
        .unwrap();
    let files = vfs.files_for_disk(&dev()).unwrap();
    assert_eq!(files.len(), PATH_DEPTH_MAX - 2);
    assert_eq!(files.last().unwrap().path, deepest);
}

#[test]
fn a_name_that_leads_out_of_its_directory_is_refused() {
    for name in ["..", ".", "", "a/b", "a\0b"] {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path(), Elsewhere::default());
        let ino = vfs.seed_remote_dir("ws/dev/a", 0o755).unwrap();
        let root = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
        let mut tx = vfs.store().begin(Room::Free).unwrap();
        tx.put_dirents(root, &[(name.to_owned(), ino)].into())
            .unwrap();
        tx.commit().unwrap();
        let files = vfs.files_for_disk(&dev());
        assert!(
            matches!(files, Err(SpaceError::Validation { .. })),
            "{name:?}"
        );
    }
}

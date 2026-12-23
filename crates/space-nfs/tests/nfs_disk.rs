//! A Space whose local store is on a full volume.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use async_trait::async_trait;
use space_core::{
    model::{Blake3Digest, InodePayload, SpaceName, WorkspaceName},
    Result,
};
use space_nfs::{
    limits::STORE_RESERVE_BYTES,
    proto::{nfs_proc, NfsStat3, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, NfsEndpoint, NfsServer, SpaceVfs,
    VolumeSpace,
};
use std::{fs::File, io::Write, path::Path, sync::Arc};
use support::{
    kernel::{can_mount, run},
    private_dir, RpcClient,
};

const MIB: u64 = 1024 * 1024;
/// Size of the volume, of which the cache leaves 8 MiB free.
const VOLUME_BYTES: u64 = 160 * MIB;
const NO_SPACE: u32 = NfsStat3::NoSpc as u32;

/// Every file is one chunk that repeats a letter.
struct Letters;

fn letters(letter: u8) -> Vec<u8> {
    vec![letter; 60_000]
}

#[async_trait]
impl ChunkHydrator for Letters {
    async fn fetch_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        let mut chunks = (b'a'..=b'z').map(letters);
        Ok(chunks.find(|chunk| Blake3Digest::hash(chunk) == *digest))
    }
}

/// A small volume of its own, mounted until this is dropped.
struct Volume(tempfile::TempDir);

impl Volume {
    async fn mounted() -> Self {
        let volume = Self(private_dir());
        let at = volume.path();
        let at = at.to_str().unwrap();
        let made = if cfg!(target_os = "macos") {
            let image = volume.0.path().join("image.dmg");
            let image = image.to_str().unwrap();
            let size = format!("{}m", VOLUME_BYTES / MIB);
            let create = ["create", "-size", &size, "-fs", "HFS+", image];
            let created = run("hdiutil", &create).await;
            assert!(created.status.success(), "{created:?}");
            run(
                "hdiutil",
                &["attach", "-nobrowse", "-mountpoint", at, image],
            )
            .await
        } else {
            let owner = std::os::unix::fs::MetadataExt::uid(&volume.0.path().metadata().unwrap());
            let options = format!("size={VOLUME_BYTES},mode=700,uid={owner}");
            let mount = ["-n", "mount", "-t", "tmpfs", "-o", &options, "tmpfs", at];
            run("sudo", &mount).await
        };
        assert!(made.status.success(), "{made:?}");
        volume
    }

    fn path(&self) -> std::path::PathBuf {
        let path = self.0.path().join("volume");
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let at = self.path();
        let (program, args) = if cfg!(target_os = "macos") {
            ("hdiutil", ["detach", "-force", "-quiet"])
        } else {
            ("sudo", ["-n", "umount", "-l"])
        };
        let ended = std::process::Command::new(program)
            .args(args)
            .arg(at)
            .status();
        assert!(ended.is_ok_and(|status| status.success()) || std::thread::panicking());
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

/// Take all the space that is left on the volume.
fn fill(path: &Path) {
    let mut file = File::create(path).unwrap();
    for block in [vec![1; 65_536], vec![1; 512]] {
        while file.write_all(&block).is_ok() {}
    }
    let _ = file.sync_all();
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

#[tokio::test]
async fn on_a_full_volume_changes_fail_as_such_and_remote_files_stay_readable() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let vfs = space_on(&volume.path());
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
    let before = volume_space(&mut client, &root).await;
    assert!(
        before.total_bytes.abs_diff(VOLUME_BYTES) < 8 * MIB,
        "{before:?}"
    );
    assert!(before.available_bytes <= before.free_bytes - STORE_RESERVE_BYTES);
    assert!(before.available_files > 0, "{before:?}");

    // A file gets what the volume has except for the reserve of the store.
    let large = client.create_unchecked(&dev, "large").await.1.unwrap();
    let block = vec![9; 512 * 1024];
    let mut written = 0;
    let refused = loop {
        let status = client.write_file(&large, written, &block).await.0;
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
    assert!(volume_space(&mut client, &root).await.available_bytes < 2 * MIB);
    assert_eq!(client.getattr(&large).await.size, written);
    // Chunks and small changes still have room.
    assert_eq!(
        client.read_file(&cold[0], 0, 60_000).await,
        (0, letters(b'a'))
    );
    assert!(vfs
        .store()
        .has_cached_chunk(&Blake3Digest::hash(&letters(b'a'))));
    assert_eq!(client.mkdir(&dev, "directory").await.0, 0);

    // Something else takes all the rest.
    let other = volume.path().join("other");
    fill(&other);
    assert_eq!(volume_space(&mut client, &root).await.available_bytes, 0);
    let uncached = vfs.store().cache_stats().uncached_chunks;
    assert_eq!(
        client.read_file(&cold[1], 0, 60_000).await,
        (0, letters(b'b'))
    );
    assert_eq!(vfs.store().cache_stats().uncached_chunks, uncached + 1);
    assert_eq!(client.write_file(&large, 0, b"more").await.0, NO_SPACE);
    assert_eq!(client.write_file(&cold[1], 0, b"more").await.0, NO_SPACE);
    assert_eq!(
        client.read_file(&cold[1], 0, 60_000).await,
        (0, letters(b'b'))
    );
    assert_eq!(client.create_unchecked(&dev, "new").await.0, NO_SPACE);
    assert_eq!(client.mkdir(&dev, "new").await.0, NO_SPACE);
    assert_eq!(client.remove(&dev, "large").await, NO_SPACE);
    assert_eq!(client.read_file(&large, 0, 4).await, (0, vec![9; 4]));

    // Nothing has to be opened again once there is room.
    std::fs::remove_file(other).unwrap();
    assert_eq!(client.remove(&dev, "large").await, 0);
    let again = client.create_unchecked(&dev, "new").await.1.unwrap();
    assert_eq!(client.write_file(&again, 0, &block).await.0, 0);
    assert_eq!(
        client.read_file(&cold[2], 0, 60_000).await,
        (0, letters(b'c'))
    );
    assert!(vfs
        .store()
        .has_cached_chunk(&Blake3Digest::hash(&letters(b'c'))));
    server.shutdown().await;
    drop(vfs);
}

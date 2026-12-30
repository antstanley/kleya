//! What the server says about data that a power failure could take, and what it does before.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use space_core::attribute_files::ATTRIBUTE_MAGIC;
use space_nfs::{
    proto::{nfs_proc, NfsStat3, DATA_SYNC, FILE_SYNC, NFS_PROGRAM, UNSTABLE},
    xdr::{XdrReader, XdrWriter},
    NfsServer, NfsServerHandle, OfflineChunkHydrator, SpaceVfs, SyncStats,
};
use std::sync::Arc;
use support::{endpoints, private_dir, space, Attrs, RpcClient};

const GARBAGE_ARGS: u32 = 4;

struct Mounted {
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    client: RpcClient,
    /// Handle of `shared/`.
    dir: Vec<u8>,
    state: tempfile::TempDir,
}

impl Mounted {
    async fn new() -> Self {
        let state = private_dir();
        let vfs = space(
            &state.path().join("store"),
            "alpha",
            Arc::new(OfflineChunkHydrator),
        );
        let endpoint = endpoints(state.path()).remove(0);
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("alpha", &server).await;
        let dir = client.lookup(&root, "shared").await.1.unwrap();
        Self {
            vfs,
            server,
            client,
            dir,
            state,
        }
    }

    fn stats(&self) -> SyncStats {
        self.vfs.store().sync_stats()
    }

    /// Whether the last reply was sent after its change, and all before it, became durable.
    #[track_caller]
    fn assert_durable(&self, what: &str) {
        let stats = self.stats();
        assert_eq!(stats.changes, stats.durable, "{what}: {stats:?}");
    }

    async fn new_file(&mut self, name: &str) -> Vec<u8> {
        let (status, file) = self.client.create_unchecked(&self.dir, name).await;
        assert_eq!(status, 0);
        file.unwrap()
    }
}

fn write_args(file: &[u8], offset: u64, data: &[u8], stable: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(file);
    w.write_u64(offset);
    w.write_u32(u32::try_from(data.len()).unwrap());
    w.write_u32(stable);
    w.write_opaque(data);
    w.into_bytes()
}

fn commit_args(file: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_opaque(file);
    w.write_u64(0);
    w.write_u32(0);
    w.into_bytes()
}

/// Skip the attributes before and after a change that succeeded.
fn skip_wcc(r: &mut XdrReader<'_>) {
    assert!(r.read_bool().unwrap());
    r.read_fixed_opaque(24).unwrap();
    assert!(r.read_bool().unwrap());
    r.read_fixed_opaque(84).unwrap();
}

/// Write, and return the stability and the verifier in the reply.
async fn write(client: &mut RpcClient, args: &[u8]) -> (u32, Vec<u8>) {
    let reply = client.call(NFS_PROGRAM, nfs_proc::WRITE, args).await;
    let mut r = XdrReader::new(&reply);
    assert_eq!(r.read_u32().unwrap(), 0);
    skip_wcc(&mut r);
    let _count = r.read_u32().unwrap();
    let stable = r.read_u32().unwrap();
    (stable, r.read_fixed_opaque(8).unwrap().to_vec())
}

/// Commit, and return the verifier.
async fn commit(client: &mut RpcClient, file: &[u8]) -> Vec<u8> {
    let args = commit_args(file);
    let reply = client.call(NFS_PROGRAM, nfs_proc::COMMIT, &args).await;
    let mut r = XdrReader::new(&reply);
    assert_eq!(r.read_u32().unwrap(), 0);
    skip_wcc(&mut r);
    r.read_fixed_opaque(8).unwrap().to_vec()
}

#[tokio::test]
async fn a_write_is_as_stable_as_its_reply_says() {
    let mut at = Mounted::new().await;
    let file = at.new_file("file").await;
    let mut verifiers = Vec::new();
    for asked in [DATA_SYNC, FILE_SYNC] {
        let args = write_args(&file, 0, &vec![7; 70_000], asked);
        let (stable, verifier) = write(&mut at.client, &args).await;
        assert_eq!(stable, FILE_SYNC);
        at.assert_durable("a synced write");
        verifiers.push(verifier);
    }

    let before = at.stats();
    for offset in 0..200 {
        let args = write_args(&file, offset, b"x", UNSTABLE);
        let (stable, verifier) = write(&mut at.client, &args).await;
        assert_eq!(stable, UNSTABLE);
        verifiers.push(verifier);
    }
    let after = at.stats();
    assert_eq!(after.changes - before.changes, 200);
    // Only the store itself has synced now and then.
    assert!(after.rounds - before.rounds < 100, "{before:?} {after:?}");

    verifiers.push(commit(&mut at.client, &file).await);
    at.assert_durable("a commit");
    verifiers.dedup();
    assert_eq!(verifiers.len(), 1, "a client would send its data again");
    at.server.shutdown().await;
}

#[tokio::test]
async fn an_unknown_stability_is_refused_and_changes_nothing() {
    let mut at = Mounted::new().await;
    let file = at.new_file("file").await;
    let before = at.stats();
    for asked in [FILE_SYNC + 1, u32::MAX] {
        let args = write_args(&file, 0, b"content", asked);
        let reply = at.client.exchange(NFS_PROGRAM, nfs_proc::WRITE, &args);
        let reply = reply.await.unwrap();
        // REPLY, MSG_ACCEPTED and an empty verifier.
        assert_eq!(
            reply[..16],
            [0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(reply[16..], GARBAGE_ARGS.to_be_bytes());
    }
    assert_eq!(at.stats().changes, before.changes);
    assert_eq!(at.client.getattr(&file).await.size, 0);
    at.server.shutdown().await;
}

#[tokio::test]
async fn every_change_of_names_and_attributes_is_durable_when_it_is_answered() {
    let mut at = Mounted::new().await;
    let dir = at.dir.clone();
    let file = at.new_file("file").await;
    at.assert_durable("CREATE");
    let args = write_args(&file, 0, b"unstable", UNSTABLE);
    write(&mut at.client, &args).await;
    assert_eq!(at.client.link(&file, &dir, "other").await, 0);
    at.assert_durable("LINK");
    let mode = Attrs {
        mode: Some(0o600),
        ..Attrs::default()
    };
    assert_eq!(at.client.setattr(&file, &mode).await, 0);
    at.assert_durable("SETATTR");
    assert_eq!(at.client.mkdir(&dir, "sub").await.0, 0);
    at.assert_durable("MKDIR");
    let renamed = at.client.rename(&dir, "file", &dir, "moved").await;
    assert_eq!(renamed.0, 0);
    at.assert_durable("RENAME");
    assert_eq!(at.client.remove(&dir, "moved").await, 0);
    at.assert_durable("REMOVE");
    assert_eq!(at.client.rmdir(&dir, "sub").await, 0);
    at.assert_durable("RMDIR");
    let mut w = XdrWriter::new();
    w.write_opaque(&dir);
    w.write_string("link");
    Attrs::default().encode(&mut w);
    w.write_string("target");
    let args = w.into_bytes();
    assert_eq!(at.client.status(nfs_proc::SYMLINK, &args).await, 0);
    at.assert_durable("SYMLINK");
    at.server.shutdown().await;
}

/// A program that removes many files makes one call after another. Each costs one change and at
/// most one sync, whatever is in the files, and nothing of the content is synced for it.
#[tokio::test]
async fn removing_a_file_costs_one_change_and_one_sync() {
    const FILES: u64 = 50;
    let mut at = Mounted::new().await;
    let dir = at.dir.clone();
    for index in 0..FILES {
        let file = at.new_file(&index.to_string()).await;
        write(&mut at.client, &write_args(&file, 0, b"content", FILE_SYNC)).await;
    }
    at.assert_durable("WRITE");
    let before = at.stats();
    for index in 0..FILES {
        assert_eq!(at.client.remove(&dir, &index.to_string()).await, 0);
        at.assert_durable("REMOVE");
    }
    let after = at.stats();
    assert_eq!(after.changes - before.changes, FILES);
    assert!(
        after.rounds - before.rounds <= FILES,
        "{before:?} {after:?}"
    );
    assert_eq!(after.extents, before.extents);
    at.server.shutdown().await;
}

/// What the kernel of macOS writes into the file that it makes beside almost every other.
fn attributes() -> Vec<u8> {
    let mut content = vec![0; 4_096];
    content[..ATTRIBUTE_MAGIC.len()].copy_from_slice(&ATTRIBUTE_MAGIC);
    content
}

/// The kernel of macOS makes six calls or more for the attributes of each file that a program
/// creates. A sync for each would take most of the time.
#[tokio::test]
async fn attribute_files_of_macos_do_not_wait_for_the_disk() {
    const FILES: u64 = 50;
    const CALLS: u64 = 6;
    let mut at = Mounted::new().await;
    let dir = at.dir.clone();
    let mode = Attrs {
        mode: Some(0o600),
        ..Attrs::default()
    };
    let before = at.stats();
    for index in 0..FILES {
        let (name, moved) = (format!("._{index}"), format!("._moved{index}"));
        let file = at.new_file(&name).await;
        assert_eq!(at.client.setattr(&file, &mode).await, 0);
        let args = write_args(&file, 0, &attributes(), FILE_SYNC);
        // The client may forget the data, as after every such answer.
        assert_eq!(write(&mut at.client, &args).await.0, FILE_SYNC);
        write(&mut at.client, &write_args(&file, 9, b"x", UNSTABLE)).await;
        commit(&mut at.client, &file).await;
        let renamed = at.client.rename(&dir, &name, &dir, &moved).await;
        assert_eq!(renamed.0, 0);
        assert_eq!(at.client.remove(&dir, &moved).await, 0);
    }
    let after = at.stats();
    assert_eq!(after.changes - before.changes, FILES * CALLS);
    // Only the store itself has synced now and then.
    assert!(after.rounds - before.rounds < FILES, "{before:?} {after:?}");
    at.server.shutdown().await;
}

/// The name does not make an attribute file. The promise for anything else covers what was not
/// promised before, like the creation of its name.
#[tokio::test]
async fn a_file_of_the_user_with_such_a_name_is_as_durable_as_any() {
    let mut at = Mounted::new().await;
    let dir = at.dir.clone();
    let file = at.new_file("._synced").await;
    write(&mut at.client, &write_args(&file, 0, b"mine", FILE_SYNC)).await;
    at.assert_durable("the first content");
    write(
        &mut at.client,
        &write_args(&file, 0, &ATTRIBUTE_MAGIC, FILE_SYNC),
    )
    .await;
    at.assert_durable("content that is replaced");
    write(&mut at.client, &write_args(&file, 0, b"mine", FILE_SYNC)).await;

    let late = at.new_file("._late").await;
    write(&mut at.client, &write_args(&late, 100, b"mine", UNSTABLE)).await;
    commit(&mut at.client, &late).await;
    at.assert_durable("a commit of content that does not begin at 0");
    let empty = Attrs {
        size: Some(0),
        ..Attrs::default()
    };
    assert_eq!(at.client.setattr(&late, &empty).await, 0);
    at.assert_durable("a truncation");

    for name in ["._a", "._b", "._c"] {
        let file = at.new_file(name).await;
        write(
            &mut at.client,
            &write_args(&file, 0, &attributes(), UNSTABLE),
        )
        .await;
    }
    let renames = [
        ("._a", "a"),
        ("a", "._a"),
        ("._synced", "._b"),
        ("._a", "._b"),
    ];
    for (from, to) in renames {
        assert_eq!(at.client.rename(&dir, from, &dir, to).await.0, 0);
        at.assert_durable(&format!("{from} to {to}"));
    }
    let linked = at.client.lookup(&dir, "._c").await.1.unwrap();
    assert_eq!(at.client.link(&linked, &dir, "c").await, 0);
    at.assert_durable("another name");
    write(&mut at.client, &write_args(&linked, 9, b"x", FILE_SYNC)).await;
    at.assert_durable("a file that also has another name");
    let file = at.new_file("._mine").await;
    write(&mut at.client, &write_args(&file, 0, b"mine", UNSTABLE)).await;
    assert_eq!(at.client.remove(&dir, "._mine").await, 0);
    at.assert_durable("REMOVE");
    at.server.shutdown().await;
}

/// A client that has unstable data and finds another verifier sends the data again.
#[tokio::test]
async fn another_server_has_another_verifier() {
    let mut at = Mounted::new().await;
    let file = at.new_file("file").await;
    let first = commit(&mut at.client, &file).await;
    at.server.shutdown().await;

    let sockets = private_dir();
    let endpoint = endpoints(sockets.path()).remove(0);
    let server = NfsServer::bind(endpoint, Arc::clone(&at.vfs))
        .await
        .unwrap();
    let mut client = RpcClient::connect(server.address()).await;
    let root = client.mount("alpha", &server).await;
    let shared = client.lookup(&root, "shared").await.1.unwrap();
    let file = client.lookup(&shared, "file").await.1.unwrap();
    assert_ne!(commit(&mut client, &file).await, first);
    server.shutdown().await;
}

/// A disk that has failed to take data once may never have it, whatever it says later.
#[tokio::test]
async fn once_a_sync_fails_nothing_is_called_stable_and_what_is_there_stays_readable() {
    let mut at = Mounted::new().await;
    let file = at.new_file("file").await;
    let extents = || std::fs::read_dir(at.vfs.store().upper_dir()).unwrap();
    assert_eq!(extents().count(), 0);
    let content = [7; 10];
    // The store syncs by itself at times. Then this write has to be made again.
    let args = write_args(&file, 0, &content, UNSTABLE);
    loop {
        write(&mut at.client, &args).await;
        for extent in extents() {
            std::fs::rename(extent.unwrap().path(), at.state.path().join("lost")).unwrap();
        }
        if at
            .client
            .status(nfs_proc::COMMIT, &commit_args(&file))
            .await
            != 0
        {
            break;
        }
    }
    let io = NfsStat3::Io as u32;
    let commit = commit_args(&file);
    assert_eq!(at.client.status(nfs_proc::COMMIT, &commit).await, io);
    let synced = write_args(&file, 0, &content, FILE_SYNC);
    for args in [&args, &synced] {
        assert_eq!(at.client.status(nfs_proc::WRITE, args).await, io);
    }
    assert_eq!(at.client.mkdir(&at.dir, "sub").await.0, io);
    assert_eq!(at.client.getattr(&file).await.size, 10);
    at.server.shutdown().await;
}

/// The system reports that as a refusal, and nobody misses anything in such a file.
#[tokio::test]
async fn a_commit_for_a_file_that_is_gone_explains_what_the_system_reports() {
    let mut at = Mounted::new().await;
    let file = at.new_file("file").await;
    write(&mut at.client, &write_args(&file, 0, b"1", UNSTABLE)).await;
    commit(&mut at.client, &file).await;
    assert!(!at.vfs.refused_files().explains(0));
    assert_eq!(at.client.remove(&at.dir, "file").await, 0);
    let answer = at
        .client
        .status(nfs_proc::COMMIT, &commit_args(&file))
        .await;
    assert_eq!(answer, NfsStat3::Stale as u32);
    assert!(at.vfs.refused_files().explains(0));
    assert!(at.vfs.refused_writes().is_empty());
    at.server.shutdown().await;
}

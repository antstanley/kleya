//! What a client is told while the lease of a workspace is checked, and when that has failed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use space_core::model::{SpaceName, WorkspaceName};
use space_nfs::{
    limits::NFS_COLD_RPCS_MAX,
    proto::{access3, nfs_proc, NfsStat3, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    ColdReadPolicy, EncryptedLocalStore, LeaseGate, NfsServer, NfsServerHandle,
    OfflineChunkHydrator, SpaceVfs, Writes,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use support::{accepted, endpoints, private_dir, Attrs, RpcClient};
use tokio::{sync::watch, time::timeout};

/// Far longer than anything here takes, so that only a hang reaches it.
const LIMIT: Duration = Duration::from_secs(30);

const OK: u32 = NfsStat3::Ok as u32;
const JUKEBOX: u32 = NfsStat3::Jukebox as u32;
const ROFS: u32 = NfsStat3::RoFs as u32;

/// Gate that says what a test has set, and `Allowed` for every other workspace.
struct Switch {
    writes: Mutex<BTreeMap<WorkspaceName, Writes>>,
    holds: watch::Sender<bool>,
    /// How many changes it has held up.
    held: AtomicUsize,
}

impl LeaseGate for Switch {
    fn writes(&self, workspace: &WorkspaceName) -> Writes {
        let writes = self.writes.lock().unwrap();
        let writes = writes.get(workspace).copied().unwrap_or(Writes::Allowed);
        if writes == Writes::Held {
            self.held.fetch_add(1, Ordering::SeqCst);
        }
        writes
    }

    fn holds(&self) -> watch::Receiver<bool> {
        self.holds.subscribe()
    }
}

impl Switch {
    fn set(&self, workspace: &str, to: Writes) {
        let mut writes = self.writes.lock().unwrap();
        writes.insert(WorkspaceName::new(workspace).unwrap(), to);
        let holds = writes.values().any(|writes| *writes == Writes::Held);
        self.holds.send_replace(holds);
    }

    async fn wait_until_held(&self, count: usize) {
        let reached = async {
            while self.held.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(LIMIT, reached).await.unwrap();
    }
}

/// A mounted Space with the workspaces `dev` and `other`. `dev` has a file and a directory.
struct Mounted {
    gate: Arc<Switch>,
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    client: RpcClient,
    dev: Vec<u8>,
    file: Vec<u8>,
    other: Vec<u8>,
    _dir: tempfile::TempDir,
}

impl Mounted {
    /// With `is_apple`, replies wait as they do for Apple's client, and otherwise the client is
    /// told to repeat a call, as Linux' does soon.
    async fn new(endpoint: space_nfs::NfsEndpoint, is_apple: bool) -> Self {
        let dir = private_dir();
        let gate = Arc::new(Switch {
            writes: Mutex::default(),
            holds: watch::channel(false).0,
            held: AtomicUsize::new(0),
        });
        let window = if is_apple { Duration::ZERO } else { LIMIT };
        let policy = ColdReadPolicy {
            jukebox_window: window,
            timeout_window: LIMIT,
        };
        let store = EncryptedLocalStore::open(dir.path(), [1; 32], 1 << 20).unwrap();
        let name = SpaceName::new("alpha").unwrap();
        let vfs = SpaceVfs::new(
            name,
            Arc::new(store),
            Arc::new(OfflineChunkHydrator),
            policy,
        )
        .unwrap();
        let vfs = Arc::new(vfs.with_lease_gate(Arc::clone(&gate) as _));
        for workspace in ["dev", "other"] {
            let workspace = WorkspaceName::new(workspace).unwrap();
            vfs.activate_workspace_lease(&workspace).unwrap();
        }
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("alpha", &server).await;
        let ws = client.lookup(&root, "ws").await.1.unwrap();
        let dev = client.lookup(&ws, "dev").await.1.unwrap();
        let other = client.lookup(&ws, "other").await.1.unwrap();
        let file = client.create_unchecked(&dev, "file").await.1.unwrap();
        assert_eq!(client.write_file(&file, 0, b"before").await.0, OK);
        assert_eq!(client.mkdir(&dev, "dir").await.0, OK);
        Self {
            gate,
            vfs,
            server,
            client,
            dev,
            file,
            other,
            _dir: dir,
        }
    }

    /// One call of each kind that changes the workspace, with its status.
    async fn change_everything(&mut self) -> Vec<(&'static str, u32)> {
        let (dev, file) = (self.dev.clone(), self.file.clone());
        let mode = Attrs {
            mode: Some(0o600),
            ..Attrs::default()
        };
        let client = &mut self.client;
        vec![
            ("write", client.write_file(&file, 0, b"after!").await.0),
            ("setattr", client.setattr(&file, &mode).await),
            ("create", client.create_unchecked(&dev, "new").await.0),
            ("mkdir", client.mkdir(&dev, "sub").await.0),
            ("link", client.link(&file, &dev, "alias").await),
            ("rename", client.rename(&dev, "file", &dev, "moved").await.0),
            ("rmdir", client.rmdir(&dev, "dir").await),
            ("remove", client.remove(&dev, "moved").await),
        ]
    }

    async fn assert_unchanged(&mut self) {
        let read = self.client.read_file(&self.file, 0, 100).await;
        assert_eq!(read, (OK, b"before".to_vec()));
        for (name, expected) in [
            ("file", OK),
            ("dir", OK),
            ("new", NfsStat3::NoEnt as u32),
            ("sub", NfsStat3::NoEnt as u32),
            ("alias", NfsStat3::NoEnt as u32),
            ("moved", NfsStat3::NoEnt as u32),
        ] {
            assert_eq!(self.client.lookup(&self.dev, name).await.0, expected);
        }
    }

    /// Whether the client is told that it may change `ws/dev`.
    async fn may_change(&mut self) -> bool {
        let mut w = XdrWriter::new();
        w.write_opaque(&self.dev);
        w.write_u32(access3::MODIFY);
        let args = w.into_bytes();
        let result = self.client.call(NFS_PROGRAM, nfs_proc::ACCESS, &args).await;
        assert_eq!(XdrReader::new(&result).read_u32().unwrap(), OK);
        let allowed = result.last_chunk().map(|word| u32::from_be_bytes(*word));
        allowed == Some(access3::MODIFY)
    }

    /// Create a file in `ws/dev` without waiting for the reply.
    async fn send_create(&mut self, name: &str) -> u32 {
        let mut w = XdrWriter::new();
        w.write_opaque(&self.dev);
        w.write_string(name);
        // Unchecked, without attributes.
        for _ in 0..7 {
            w.write_u32(0);
        }
        let args = w.into_bytes();
        let sent = self.client.send(NFS_PROGRAM, nfs_proc::CREATE, &args);
        sent.await.unwrap()
    }

    /// The next reply, with its status.
    async fn receive(&mut self) -> (u32, u32) {
        let reply = timeout(LIMIT, self.client.receive()).await.unwrap();
        let (xid, reply) = reply.unwrap();
        let result = accepted(&reply);
        (xid, XdrReader::new(&result).read_u32().unwrap())
    }
}

#[tokio::test]
async fn a_client_that_repeats_soon_is_told_to() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, false).await;
        space.gate.set("dev", Writes::Held);
        for (change, status) in space.change_everything().await {
            assert_eq!(status, JUKEBOX, "{change}");
        }
        space.assert_unchanged().await;
        // The client would refuse a program by itself otherwise.
        assert!(space.may_change().await);
        let other = space.other.clone();
        assert_eq!(space.client.mkdir(&other, "dir").await.0, OK);

        space.gate.set("dev", Writes::Allowed);
        for (change, status) in space.change_everything().await {
            assert_eq!(status, OK, "{change}");
        }
        space.server.shutdown().await;
    }
}

/// Apple's client repeats a call only after 4 seconds, so it is never told to.
#[tokio::test]
async fn the_reply_to_apples_client_waits_for_the_check() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, true).await;
        for (round, outcome, status) in [
            ("first", Writes::Allowed, OK),
            ("second", Writes::Refused, ROFS),
            ("third", Writes::Allowed, OK),
        ] {
            space.gate.set("dev", Writes::Held);
            let held = space.gate.held.load(Ordering::SeqCst);
            let create = space.send_create(round).await;
            space.gate.wait_until_held(held + 1).await;
            // Each of these checks that the next reply is its own, so the held one has not come.
            let read = space.client.read_file(&space.file, 0, 100).await;
            assert_eq!(read, (OK, b"before".to_vec()));
            let other = space.other.clone();
            assert_eq!(space.client.mkdir(&other, round).await.0, OK);
            space.gate.set("dev", outcome);
            assert_eq!(space.receive().await, (create, status), "{round}");
        }
        space.server.shutdown().await;
    }
}

/// The end of one hold may be seen only after the next has begun.
#[tokio::test]
async fn a_reply_waits_through_several_holds() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, true).await;
        space.gate.set("dev", Writes::Held);
        let create = space.send_create("new").await;
        space.gate.wait_until_held(1).await;
        for _ in 0..3 {
            // No call runs between these two, as this test has one thread.
            space.gate.set("dev", Writes::Allowed);
            space.gate.set("dev", Writes::Held);
            // This call takes a while, and checks that the next reply is its own.
            assert_eq!(space.client.lookup(&space.dev, "file").await.0, OK);
        }
        space.gate.set("dev", Writes::Allowed);
        assert_eq!(space.receive().await, (create, OK));
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn only_so_many_replies_wait_at_a_time() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, true).await;
        space.gate.set("dev", Writes::Held);
        for index in 0..NFS_COLD_RPCS_MAX {
            space.send_create(&format!("new-{index}")).await;
        }
        space.gate.wait_until_held(NFS_COLD_RPCS_MAX).await;
        let last = space.send_create("last").await;
        assert_eq!(space.receive().await, (last, JUKEBOX));
        space.gate.set("dev", Writes::Allowed);
        for _ in 0..NFS_COLD_RPCS_MAX {
            assert_eq!(space.receive().await.1, OK);
        }
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn a_server_that_stops_does_not_wait_for_a_check() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, true).await;
        space.gate.set("dev", Writes::Held);
        space.send_create("new").await;
        space.gate.wait_until_held(1).await;
        timeout(LIMIT, space.server.shutdown()).await.unwrap();
        assert_eq!(space.vfs.lookup_rel_path("ws/dev/new").unwrap(), None);
    }
}

#[tokio::test]
async fn a_failed_check_makes_the_workspace_read_only_until_one_succeeds() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        for is_apple in [false, true] {
            let mut space = Mounted::new(endpoint.clone(), is_apple).await;
            space.gate.set("dev", Writes::Refused);
            for (change, status) in space.change_everything().await {
                assert_eq!(status, ROFS, "{change}");
            }
            space.assert_unchanged().await;
            assert!(!space.may_change().await);
            space.gate.set("dev", Writes::Allowed);
            assert!(space.may_change().await);
            for (change, status) in space.change_everything().await {
                assert_eq!(status, OK, "{change}");
            }
            space.server.shutdown().await;
        }
    }
}

#[tokio::test]
async fn a_successful_check_does_not_open_a_fenced_workspace() {
    let sockets = private_dir();
    for endpoint in endpoints(sockets.path()) {
        let mut space = Mounted::new(endpoint, true).await;
        let dev = WorkspaceName::new("dev").unwrap();
        space.gate.set("dev", Writes::Refused);
        space.vfs.fence_workspace(&dev);
        for writes in [Writes::Refused, Writes::Held, Writes::Allowed] {
            space.gate.set("dev", writes);
            for (change, status) in space.change_everything().await {
                assert_eq!(status, ROFS, "{change} while {writes:?}");
            }
            assert!(!space.may_change().await);
        }
        space.assert_unchanged().await;
        space.server.shutdown().await;
    }
}

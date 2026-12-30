//! End-to-end loopback tests for `kleya-spaced` against real in-process `kleyad`
//! (`BusRouter` + `BusServer`), covering `CapabilityControl` enrollment, `route_key`
//! multi-Space isolation, `ML-KEM-768` + `channel_binding` peer transfer, `kleyad`
//! restart survival without dropping `NFSv3`, IPC workspace/creds/signing flows, and
//! one-shot `worker` operations (`init`, `gc`, `verify-commit`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::CapabilityName;
use kleya_net::{
    bind_endpoint, close_endpoint, router::forward_capability_control, BusRouter, BusServer,
    HostIdentity,
};
use space_core::{
    access::AccessState,
    authority::{open_record, COMMIT_SIG_AAD, GIT_LOCK_AAD, LEASE_AAD},
    crypto::{
        derive_route_key, s3_keys, seal_attach_subkeys, seal_credentials, sign_snapshot_header,
        sign_space_grant, sign_space_grant_at, sign_space_manifest, sign_workspace_lease,
        AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::{first_access, FakeClock, InMemoryObjectStore},
    limits::{GC_RETENTION_SECONDS, IPC_VERSION_V1},
    lost_files::SnapshotTree,
    merkle::hash_directory,
    model::{
        worker::{RecoveredSource, WorkerLockAuthority, WorkerRequest, WorkerResponse},
        AuthorIdentity, Blake3Digest, CommitAttestation, CommitVcs, ControlFrame, DurabilityStatus,
        GitRefLock, GrantRole, InodeEntry, InodePayload, IrohEndpointId, KeyId, KeyStoreKind,
        LeaseMode, OpId, SealedCredentials, SharedPublicationScope, SharedPublicationStatus,
        SiteLabel, SliceKind, SpaceConfig, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
        SpaceManifest, SpaceName, VcsMode, WorkspaceLease, WorkspaceName,
    },
    packlet::PackletBuilder,
    ports::{Clock, ObjectStore, PutCondition, SystemClock},
    progress::Progress,
    snapshot_parts::{seal_snapshot, SealedSnapshot},
    SpaceError,
};
use space_daemon::{
    bus::KleyadSockets,
    ipc::ipc_request,
    limits::LAST_WRITE_BACK_TIMEOUT,
    os_mount::OsMounts,
    records::put_sealed,
    run::{start, RunningDaemon},
    service::DaemonOptions,
    worker::execute_worker,
};
use space_nfs::{
    proto::{nfs_proc, NFS_PROGRAM},
    NfsAddress,
};
use std::{
    collections::BTreeMap,
    future::Future as _,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, process::Command};
use tokio_util::sync::CancellationToken;

/// Store the objects of a snapshot, and return its digest.
async fn put_sealed_snapshot(store: &dyn ObjectStore, sealed: SealedSnapshot) -> Blake3Digest {
    let top = (sealed.digest, sealed.top);
    for (digest, bytes) in sealed.parts.into_iter().chain([top]) {
        let any = PutCondition::Unconditional;
        store
            .put(&s3_keys::snapshot(&digest), bytes, any)
            .await
            .unwrap();
    }
    sealed.digest
}

mod collection;
mod crashes;
#[cfg(target_os = "linux")]
mod disk_support;
mod kernel_claims;
mod last_writes;
mod mounts;
#[path = "../../space-nfs/tests/support/mod.rs"]
mod nfs_client;
mod places;
mod refused;
mod retained;
mod shared_work;
mod system_mount;
mod teardown;
mod without_manifest;

use mounts::FakeMounts;
use nfs_client::RpcClient;

#[path = "daemon_e2e/artifacts.rs"]
mod artifacts;
#[path = "daemon_e2e/connections.rs"]
mod connections;
#[path = "daemon_e2e/host_files.rs"]
mod host_files;
#[path = "daemon_e2e/hydration_rules.rs"]
mod hydration_rules;
#[path = "daemon_e2e/inbound_sessions.rs"]
mod inbound_sessions;
#[path = "daemon_e2e/mount_support.rs"]
mod mount_support;
#[path = "daemon_e2e/real_sources.rs"]
mod real_sources;
#[path = "daemon_e2e/stream_cost.rs"]
mod stream_cost;

struct TestKleyad {
    run_dir: PathBuf,
    router: Arc<BusRouter>,
    endpoint_id: IrohEndpointId,
    direct_addrs: Vec<String>,
    cancel: CancellationToken,
    server_task: tokio::task::JoinHandle<kleya_core::Result<()>>,
}

impl TestKleyad {
    async fn start(run_dir: PathBuf) -> Self {
        Self::start_as(run_dir, HostIdentity::generate_ephemeral().unwrap()).await
    }

    async fn start_as(run_dir: PathBuf, identity: HostIdentity) -> Self {
        let identity = Arc::new(identity);
        let ep = bind_endpoint(identity.transport.clone(), vec![], true)
            .await
            .unwrap();
        let direct_addrs: Vec<String> = ep
            .bound_sockets()
            .into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|s| format!("127.0.0.1:{}", s.port()))
            .collect();
        let endpoint_id = IrohEndpointId::from_bytes(*ep.id().as_bytes());
        let router = Arc::new(BusRouter::new(ep, identity, "test-kleyad".into()));
        let server = BusServer::bind(&run_dir, Arc::clone(&router), None).unwrap();
        let cancel = CancellationToken::new();
        let server_task = tokio::spawn(server.run(cancel.clone()));
        Self {
            run_dir,
            router,
            endpoint_id,
            direct_addrs,
            cancel,
            server_task,
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        let _ = self.server_task.await;
        close_endpoint(self.router.endpoint()).await;
    }
}

struct SpaceAuthority {
    root: HybridSigningKeyPair,
    keys: SpaceDomainKeys,
    access: AccessState,
    config: SpaceConfig,
}

impl SpaceAuthority {
    fn new(name: &str, seed_byte: u8) -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&[seed_byte; 32], KeyId::FIRST);
        let config = SpaceConfig {
            space_name: SpaceName::new(name).unwrap(),
            space_id: root.space_id(),
            bucket: format!("test-bucket-{name}"),
            prefix: String::new(),
            endpoint_url: None,
            region: Some("us-east-1".into()),
            key_store: KeyStoreKind::File,
            key_selector: None,
            cache_max_gib: 1,
            commit_signing: true,
            credential_sources: kleya_core::sources::SessionSources::default(),
            author_template: Some(
                AuthorIdentity::new("Agent {workspace}", "{workspace}@kleya.test").unwrap(),
            ),
            hydration: None,
            host_files: None,
        };
        let access = first_access(&keys);
        Self {
            root,
            keys,
            access,
            config,
        }
    }

    /// Store the manifest, as `kleya space init` does. A Space of which nothing is in the bucket
    /// cannot be attached.
    async fn init_in(&self, store: &dyn ObjectStore) {
        let manifest = self.manifest();
        let (key, aad) = (s3_keys::manifest(), b"kleya-space-manifest-v1");
        let any = PutCondition::Unconditional;
        let stored = put_sealed(store, &self.keys, key, aad, &manifest, any).await;
        stored.unwrap();
    }

    /// The same without `await`, for a `store` in memory.
    fn init(&self, store: &dyn ObjectStore) {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let stored = std::pin::pin!(self.init_in(store)).poll(&mut context);
        assert!(stored.is_ready(), "this store is not in memory");
    }

    fn manifest(&self) -> SpaceManifest {
        let name = self.config.space_name.clone();
        sign_space_manifest(&self.root, &self.keys, name, VcsMode::Git, T0, vec![]).unwrap()
    }

    fn build_attach_request(
        &self,
        enroll: &SpaceIpcResponse,
        mountpoint: Option<String>,
    ) -> SpaceIpcRequest {
        self.build_attach_request_at(None, enroll, mountpoint)
    }

    /// The same, with a label for the location of the host in its grant.
    fn build_attach_request_at(
        &self,
        site: Option<SiteLabel>,
        enroll: &SpaceIpcResponse,
        mountpoint: Option<String>,
    ) -> SpaceIpcRequest {
        let SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key,
            mlkem768_encaps_key_b64,
            ..
        } = enroll
        else {
            panic!("expected EnrollInfo, got {enroll:?}");
        };
        let now = SystemClock.now_unix();
        let grant = sign_space_grant_at(
            site,
            &self.root,
            &self.access,
            *endpoint_id,
            member_public_key.clone(),
            GrantRole::Writer,
            vec![],
            now.saturating_sub(10),
            now + 3_600,
        )
        .unwrap();
        let subkeys = AttachSubkeys {
            domain_keys: self.keys.clone(),
            root_public_key: self.root.public_key().clone(),
            s3_credentials: None,
        };
        let sealed = seal_attach_subkeys(mlkem768_encaps_key_b64, &grant, &subkeys).unwrap();
        SpaceIpcRequest::AttachGrant {
            ipc_version: IPC_VERSION_V1,
            config: Box::new(self.config.clone()),
            grant: Box::new(grant),
            mlkem768_ciphertext_b64: sealed.mlkem768_ciphertext_b64,
            sealed_subkeys_b64: sealed.sealed_subkeys_b64,
            headless: mountpoint.is_none(),
            copy: false,
            mountpoint,
            workspace: None,
            lease_mode: None,
        }
    }
}

/// A directory with a path that is short enough for sockets in it. Programs in the mounts sync a lot
/// of files, so `KLEYA_SHORT_TEST_DIR` can name a directory on a faster disk than that of `/tmp`.
fn short_tmp() -> TempDir {
    let other = std::env::var_os("KLEYA_SHORT_TEST_DIR").map(PathBuf::from);
    tempfile::tempdir_in(other.unwrap_or_else(|| "/tmp".into())).unwrap()
}

fn spawn_daemon(
    space: &str,
    run_dir: &Path,
    state_dir: &Path,
    store: Arc<InMemoryObjectStore>,
) -> RunningDaemon {
    let opts = DaemonOptions {
        space: SpaceName::new(space).unwrap(),
        run_dir: run_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        home_dir: None,
        cache_home: None,
        config_home: None,
        sockets: KleyadSockets::in_run_dir(run_dir),
        object_store_override: Some(store),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
        os_mounts: Arc::new(FakeMounts::default()),
        clock: Arc::new(SystemClock),
        heartbeats_on_request: false,
        flushes_in_background: false,
        follows_contributions: false,
        space_format: space_core::limits::SPACE_FORMAT,
    };
    start(opts, CancellationToken::new()).unwrap()
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition timed out after {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn attach_via_ipc(daemon: &RunningDaemon, auth: &SpaceAuthority, mountpoint: Option<String>) {
    let enroll = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    let req = auth.build_attach_request(&enroll, mountpoint);
    let resp = ipc_request(daemon.control_socket(), &req).await.unwrap();
    assert_eq!(resp, SpaceIpcResponse::Ok);
}

/// Check that the server answers, on a new connection.
async fn nfs_null_ping(address: &NfsAddress) {
    let mut client = RpcClient::connect(address).await;
    let answer = client.call(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    assert_eq!(answer, Vec::<u8>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_control_enroll_attach_updates_route_key() {
    let tmp = short_tmp();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let kleyad = TestKleyad::start(run_dir.clone()).await;
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x11);
    auth.init(store.as_ref());
    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, store);

    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() }
    })
    .await;

    let cap = CapabilityName::new("spaces").unwrap();
    let desc = kleyad
        .router
        .find_capability(&cap, "alpha")
        .expect("spaces/alpha registered");

    // Forward EnrollInfo via kleyad's CapabilityControl forwarder.
    let enroll_payload = serde_json::to_vec(&SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    })
    .unwrap();
    let enroll_reply = forward_capability_control(Path::new(&desc.control_socket), &enroll_payload)
        .await
        .unwrap();
    let enroll: SpaceIpcResponse = serde_json::from_slice(&enroll_reply).unwrap();

    // Sign grant + seal subkeys, then forward AttachGrant through CapabilityControl.
    let attach_req = auth.build_attach_request(&enroll, None);
    let attach_payload = serde_json::to_vec(&attach_req).unwrap();
    let attach_reply = forward_capability_control(Path::new(&desc.control_socket), &attach_payload)
        .await
        .unwrap();
    let attach_resp: SpaceIpcResponse = serde_json::from_slice(&attach_reply).unwrap();
    assert_eq!(attach_resp, SpaceIpcResponse::Ok);

    // kleya-spaced must re-register with derive_route_key(space_id).
    let expected_rk =
        kleya_core::Blake3Digest::from_bytes(&derive_route_key(&auth.config.space_id));
    wait_until(Duration::from_secs(5), || {
        let router = Arc::clone(&kleyad.router);
        let cap = cap.clone();
        let expected = expected_rk.clone();
        async move {
            router
                .find_capability(&cap, "alpha")
                .and_then(|d| d.route_key)
                == Some(expected)
        }
    })
    .await;

    let status = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    match status {
        SpaceIpcResponse::Status {
            space_id, mounted, ..
        } => {
            assert_eq!(space_id, auth.config.space_id);
            assert!(mounted);
        }
        other => panic!("unexpected status: {other:?}"),
    }
    // Nothing is served to the kernel without a mountpoint.
    assert_eq!(daemon.daemon().nfs_address().await, None);
    assert!(!run_dir.join("nfs").exists());

    daemon.shutdown().await.unwrap();
    kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_key_isolation_and_pq_peer_chunk_snapshot_transfer() {
    let tmp_x = short_tmp();
    let tmp_y = short_tmp();
    let kleyad_x = TestKleyad::start(tmp_x.path().join("run")).await;
    let kleyad_y = TestKleyad::start(tmp_y.path().join("run")).await;

    let auth_a = SpaceAuthority::new("alpha", 0x21);
    let auth_b = SpaceAuthority::new("beta", 0x22);
    let auth_c = SpaceAuthority::new("rogue", 0x23);

    let bucket = |auth: &SpaceAuthority| {
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        auth.init(&store);
        Arc::new(store)
    };
    // Host X serves Space A (alpha) and Space B (beta).
    let alpha = spawn_daemon(
        "alpha",
        &kleyad_x.run_dir,
        &tmp_x.path().join("state-a"),
        bucket(&auth_a),
    );
    let beta = spawn_daemon(
        "beta",
        &kleyad_x.run_dir,
        &tmp_x.path().join("state-b"),
        bucket(&auth_b),
    );
    // Host Y runs beta (Space B) and rogue (Space C).
    let gamma = spawn_daemon(
        "beta",
        &kleyad_y.run_dir,
        &tmp_y.path().join("state-g"),
        bucket(&auth_b),
    );
    let rogue = spawn_daemon(
        "rogue",
        &kleyad_y.run_dir,
        &tmp_y.path().join("state-r"),
        bucket(&auth_c),
    );

    attach_via_ipc(&alpha, &auth_a, None).await;
    attach_via_ipc(&beta, &auth_b, None).await;
    attach_via_ipc(&gamma, &auth_b, None).await;
    attach_via_ipc(&rogue, &auth_c, None).await;

    // Wait for Host X to register both Space A and Space B route keys.
    let cap = CapabilityName::new("spaces").unwrap();
    let rk_a = kleya_core::Blake3Digest::from_bytes(&derive_route_key(&auth_a.config.space_id));
    let rk_b = kleya_core::Blake3Digest::from_bytes(&derive_route_key(&auth_b.config.space_id));
    wait_until(Duration::from_secs(5), || {
        let router = Arc::clone(&kleyad_x.router);
        let cap = cap.clone();
        let rk_a = rk_a.clone();
        let rk_b = rk_b.clone();
        async move {
            router
                .find_capability(&cap, "alpha")
                .and_then(|d| d.route_key)
                == Some(rk_a)
                && router
                    .find_capability(&cap, "beta")
                    .and_then(|d| d.route_key)
                    == Some(rk_b)
        }
    })
    .await;

    // Publish a chunk and sealed snapshot on Host X's beta daemon, each larger than what an
    // unauthenticated peer may have in flight.
    let chunk_bytes = b"verified peer chunk payload ".repeat(4_096);
    let snap_bytes = b"sealed snapshot object payload ".repeat(4_096);
    let chunk_digest = beta.daemon().publish_chunk(&chunk_bytes).unwrap();
    let published = WorkspaceName::new("published").unwrap();
    let snap_digest = beta
        .daemon()
        .publish_snapshot(&published, snap_bytes.clone());
    let missing_digest = Blake3Digest::hash(b"not-present");

    // Host Y's gamma connects to Host X on Space B's route key, runs ML-KEM-768 + channel_binding,
    // fetches the chunk and snapshot, and broadcasts an op_heads control frame.
    let peer = gamma
        .daemon()
        .connect_peer(kleyad_x.endpoint_id, None, kleyad_x.direct_addrs.clone())
        .await
        .unwrap();
    let fetched = peer
        .fetch_chunks(&[chunk_digest, missing_digest], &Progress::default())
        .await
        .unwrap();
    assert_eq!(fetched, vec![(chunk_digest, chunk_bytes)]);

    let fetched_snap = peer.fetch_snapshot(&snap_digest).await.unwrap();
    assert_eq!(fetched_snap, Some(snap_bytes));

    let op = OpId::new("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4").unwrap();
    let delivered = gamma
        .daemon()
        .mesh()
        .announce(&ControlFrame::AnnounceOpHeads {
            added: vec![op.clone()],
            removed: vec![],
        })
        .await
        .unwrap();
    assert_eq!(delivered, 1);

    wait_until(Duration::from_secs(5), || {
        let b = Arc::clone(beta.daemon());
        let op = op.clone();
        async move {
            b.content().control_log().iter().any(|(_, frame)| {
                matches!(frame, ControlFrame::AnnounceOpHeads { added, .. } if added.contains(&op))
            })
        }
    })
    .await;

    // Host X's alpha (Space A) remained completely isolated from Space B traffic.
    assert_eq!(alpha.daemon().mesh().authenticated_inbound_count(), 0);
    assert_eq!(alpha.daemon().content().control_log().len(), 0);

    // Host Y's rogue (Space C, unregistered on Host X) cannot reach either alpha or beta.
    let rogue_res = rogue
        .daemon()
        .connect_peer(kleyad_x.endpoint_id, None, kleyad_x.direct_addrs.clone())
        .await;
    assert!(rogue_res.is_err());
    assert_eq!(alpha.daemon().mesh().authenticated_inbound_count(), 0);

    rogue.shutdown().await.unwrap();
    gamma.shutdown().await.unwrap();
    beta.shutdown().await.unwrap();
    alpha.shutdown().await.unwrap();
    kleyad_y.stop().await;
    kleyad_x.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kleyad_restart_preserves_loopback_nfsv3_and_reregisters() {
    let tmp = short_tmp();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");

    // Host kleyad_1 on its own Tokio runtime so stopping it closes all client sockets,
    // matching a real `kleyad` process exit/restart.
    let kleyad_1_dir = run_dir.clone();
    let kleyad_1_rt = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let k = TestKleyad::start(kleyad_1_dir).await;
            // Leak the cancel/task handle onto this dedicated runtime until shutdown_timeout.
            std::mem::forget(k);
        });
        rt
    })
    .await
    .unwrap();

    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x31);
    auth.init(store.as_ref());
    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, store);

    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() }
    })
    .await;
    let mountpoint = tmp.path().join("mnt").display().to_string();
    attach_via_ipc(&daemon, &auth, Some(mountpoint)).await;
    // Wait for the post-AttachGrant re-registration to settle before simulating restart.
    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() && d.mesh().registration_count() >= 2 }
    })
    .await;

    let nfs_address = daemon.daemon().nfs_address().await.unwrap();
    nfs_null_ping(&nfs_address).await;

    let regs_before = daemon.daemon().mesh().registration_count();

    // Crash/stop kleyad_1 completely (drops every bus connection); loopback NFSv3 stays alive.
    tokio::task::spawn_blocking(move || {
        kleyad_1_rt.shutdown_timeout(Duration::from_millis(100));
    })
    .await
    .unwrap();
    // Remove stale sockets left by the simulated crash before starting kleyad_2.
    let _ = std::fs::remove_file(run_dir.join(kleya_ipc::KLEYAD_SOCKET_NAME));
    let _ = std::fs::remove_file(run_dir.join(kleya_ipc::KLEYAD_STREAMS_SOCKET_NAME));

    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { !d.mesh().is_registered() }
    })
    .await;
    nfs_null_ping(&nfs_address).await;

    // Start a fresh kleyad on the same run_dir; daemon must reconnect within jittered backoff.
    let kleyad_2 = TestKleyad::start(run_dir).await;
    wait_until(Duration::from_secs(6), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() && d.mesh().registration_count() > regs_before }
    })
    .await;

    // Verify route key was re-registered on the restarted kleyad and NFSv3 is still intact.
    let cap = CapabilityName::new("spaces").unwrap();
    let expected_rk =
        kleya_core::Blake3Digest::from_bytes(&derive_route_key(&auth.config.space_id));
    assert_eq!(
        kleyad_2
            .router
            .find_capability(&cap, "alpha")
            .and_then(|d| d.route_key),
        Some(expected_rk)
    );
    nfs_null_ping(&nfs_address).await;

    daemon.shutdown().await.unwrap();
    kleyad_2.stop().await;
}

async fn run_git(repo: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Vec<u8> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(input) = stdin_bytes {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input).await.unwrap();
        drop(stdin);
    }
    let out = child.wait_with_output().await.unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn splice_gpgsig(unsigned_commit: &[u8], sshsig_pem: &str) -> Vec<u8> {
    let sep = unsigned_commit
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap();
    let (headers, rest) = unsigned_commit.split_at(sep + 1);
    let mut signed = Vec::with_capacity(unsigned_commit.len() + sshsig_pem.len() + 32);
    signed.extend_from_slice(headers);
    let lines: Vec<&str> = sshsig_pem.trim_end_matches('\n').split('\n').collect();
    signed.extend_from_slice(b"gpgsig ");
    signed.extend_from_slice(lines[0].as_bytes());
    signed.push(b'\n');
    for line in &lines[1..] {
        signed.push(b' ');
        signed.extend_from_slice(line.as_bytes());
        signed.push(b'\n');
    }
    signed.extend_from_slice(rest);
    signed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_workspace_leases_exec_env_creds_commit_signing_and_unmount() {
    let tmp = short_tmp();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let mount_dir = tmp.path().join("mnt");
    let repo_dir = mount_dir.join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let kleyad = TestKleyad::start(run_dir.clone()).await;
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x41);
    auth.init(store.as_ref());
    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, Arc::clone(&store));
    attach_via_ipc(&daemon, &auth, Some(mount_dir.display().to_string())).await;

    let ws = WorkspaceName::new("agent-1").unwrap();
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Strict),
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    // One variable that a secret may not have refuses the whole packet, before it is persisted.
    let now = SystemClock.now_unix();
    let seal = |values: serde_json::Value| {
        let packet = serde_json::json!({
            "generation": 1, "expires": now + 1_800, "values": values,
        });
        let packet = serde_json::to_vec(&packet).unwrap();
        let id = auth.config.space_id;
        seal_credentials(&auth.keys, &auth.root, id, 1, now + 1_800, &packet).unwrap()
    };
    let install = |sealed: SealedCredentials| SpaceIpcRequest::InstallCreds {
        ipc_version: IPC_VERSION_V1,
        sealed,
        persist_s3: true,
    };
    let secret = "ghp_example_secret_token";
    for bad in ["LD_PRELOAD", "PATH", "marker-0815"] {
        let request = install(seal(serde_json::json!({ "GH_TOKEN": secret, bad: "x" })));
        let refused = ipc_request(daemon.control_socket(), &request)
            .await
            .unwrap();
        let SpaceIpcResponse::Error { reason, .. } = &refused else {
            panic!("{bad} was accepted");
        };
        assert!(!reason.contains(bad), "{reason}");
        assert!(!daemon.daemon().content().has_active_creds());
        let persisted = store.get(s3_keys::grants_current()).await;
        assert!(persisted.unwrap().is_none());
    }
    let sealed_creds = seal(serde_json::json!({ "GH_TOKEN": secret }));
    let request = install(sealed_creds.clone());
    let installed = ipc_request(daemon.control_socket(), &request).await;
    assert_eq!(installed.unwrap(), SpaceIpcResponse::Ok);
    let persisted = store.get(s3_keys::grants_current()).await;
    assert!(persisted.unwrap().is_some());

    // ExecEnv injects allowed creds, author identity, and Git SSH signing config.
    let env_resp = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
            sign_program: "/opt/kleya/bin/kleya".into(),
            host_files: false,
        },
    )
    .await
    .unwrap();
    let SpaceIpcResponse::ExecEnv { env, .. } = env_resp else {
        panic!("expected ExecEnv, got {env_resp:?}");
    };
    assert_eq!(
        env.get("GH_TOKEN").map(String::as_str),
        Some("ghp_example_secret_token")
    );
    assert_eq!(
        env.get("GIT_AUTHOR_NAME").map(String::as_str),
        Some("Agent agent-1")
    );
    assert_eq!(
        env.get("GIT_AUTHOR_EMAIL").map(String::as_str),
        Some("agent-1@kleya.test")
    );
    assert_eq!(env.get("GIT_CONFIG_COUNT").map(String::as_str), Some("5"));
    assert_eq!(
        env.get("GIT_CONFIG_VALUE_0").map(String::as_str),
        Some("ssh")
    );
    assert_eq!(
        env.get("GIT_CONFIG_VALUE_1").map(String::as_str),
        Some("true")
    );
    assert!(env
        .get("GIT_CONFIG_VALUE_2")
        .is_some_and(|v| v.starts_with("key::ssh-ed25519 ")));
    // The program is that of whoever asks.
    let program = env.get("GIT_CONFIG_VALUE_3").map(String::as_str);
    assert_eq!(program, Some("/opt/kleya/bin/kleya"));

    // Revoke credentials: GH_TOKEN disappears, S3 grants/current.sealed deleted, replay rejected.
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::RevokeCreds {
                ipc_version: IPC_VERSION_V1,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert!(store
        .get(s3_keys::grants_current())
        .await
        .unwrap()
        .is_none());
    let SpaceIpcResponse::ExecEnv {
        env: after_revoke, ..
    } = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
            sign_program: "/opt/kleya/bin/kleya".into(),
            host_files: false,
        },
    )
    .await
    .unwrap()
    else {
        panic!("expected ExecEnv");
    };
    assert!(!after_revoke.contains_key("GH_TOKEN"));
    let replay_resp = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::InstallCreds {
            ipc_version: IPC_VERSION_V1,
            sealed: sealed_creds,
            persist_s3: false,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        replay_resp,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Unauthorized,
            ..
        }
    ));

    // Create a real Git repo in <mount>/repo, sign a commit payload via IPC, write the signed
    // commit object into Git, and verify via BOTH daemon IPC and one-shot worker mode.
    run_git(&repo_dir, &["init", "--quiet"], None).await;
    let empty_tree = String::from_utf8(run_git(&repo_dir, &["mktree"], Some(b"")).await)
        .unwrap()
        .trim()
        .to_owned();
    let unsigned_commit = format!(
        "tree {empty_tree}\nauthor Agent agent-1 <agent-1@kleya.test> {now} +0000\ncommitter Agent agent-1 <agent-1@kleya.test> {now} +0000\n\ninitial signed commit\n"
    );
    let sign_resp = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(unsigned_commit.as_bytes()),
        },
    )
    .await
    .unwrap();
    let SpaceIpcResponse::CommitSigned {
        sshsig_pem,
        cert_id,
        ..
    } = sign_resp
    else {
        panic!("expected CommitSigned, got {sign_resp:?}");
    };
    let signed_obj = splice_gpgsig(unsigned_commit.as_bytes(), &sshsig_pem);
    let oid = String::from_utf8(
        run_git(
            &repo_dir,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            Some(&signed_obj),
        )
        .await,
    )
    .unwrap()
    .trim()
    .to_owned();
    run_git(&repo_dir, &["update-ref", "refs/heads/main", &oid], None).await;

    let verify_ipc = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::VerifyCommit {
            ipc_version: IPC_VERSION_V1,
            rev: "refs/heads/main".into(),
        },
    )
    .await
    .unwrap();
    match verify_ipc {
        SpaceIpcResponse::CommitVerified {
            verified,
            cert_id: got_id,
            author,
        } => {
            assert!(verified);
            assert_eq!(got_id, cert_id);
            assert_eq!(author.author_email, "agent-1@kleya.test");
        }
        other => panic!("unexpected VerifyCommit IPC response: {other:?}"),
    }

    let worker_subkeys = AttachSubkeys {
        domain_keys: auth.keys.clone(),
        root_public_key: auth.root.public_key().clone(),
        s3_credentials: None,
    };
    let verify_worker = execute_worker(
        WorkerRequest::VerifyCommit {
            config: Box::new(auth.config.clone()),
            subkeys: Box::new(worker_subkeys),
            repo_path: repo_dir.display().to_string(),
            rev: "refs/heads/main".into(),
        },
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        &state_dir,
    )
    .await
    .unwrap();
    match verify_worker {
        WorkerResponse::CommitVerified {
            verified,
            cert_id: got_id,
            ..
        } => {
            assert!(verified);
            assert_eq!(got_id, cert_id);
        }
        other => panic!("unexpected worker verify response: {other:?}"),
    }

    // Release workspace lease -> ephemeral commit signing key is dropped.
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::WsRelease {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    let after_release = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: ws,
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(unsigned_commit.as_bytes()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        after_release,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::NotFound,
            ..
        }
    ));

    // Unmount exits daemon cleanly.
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::Unmount {
                ipc_version: IPC_VERSION_V1,
                force: false,
                offline: false,
                discard: false,
            },
        )
        .await
        .unwrap(),
        unmounted_clean()
    );
    daemon.wait().await.unwrap();
    kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_init_and_gc_mark_and_sweep() {
    let state = short_tmp();
    let auth = SpaceAuthority::new("alpha", 0x51);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let now = SystemClock.now_unix();
    let subkeys = AttachSubkeys {
        domain_keys: auth.keys.clone(),
        root_public_key: auth.root.public_key().clone(),
        s3_credentials: None,
    };

    // Init publishes manifest.sealed once via If-None-Match: "*", and a repeat replaces nothing.
    let manifest = sign_space_manifest(
        &auth.root,
        &auth.keys,
        auth.config.space_name.clone(),
        VcsMode::Git,
        now,
        vec![],
    )
    .unwrap();
    let init_req = WorkerRequest::Init {
        config: Box::new(auth.config.clone()),
        manifest: Box::new(manifest),
        subkeys: Box::new(subkeys.clone()),
    };
    assert_eq!(
        execute_worker(
            init_req.clone(),
            Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
            state.path()
        )
        .await
        .unwrap(),
        WorkerResponse::Ok
    );
    let stored = store.get(s3_keys::manifest()).await.unwrap();
    let bucket = Arc::clone(&store) as Arc<dyn ObjectStore>;
    let repeated = execute_worker(init_req, Some(bucket), state.path()).await;
    assert_eq!(repeated.unwrap(), WorkerResponse::Ok);
    assert_eq!(store.get(s3_keys::manifest()).await.unwrap(), stored);

    // Build 1 live packlet + 1 live snapshot referenced by a lease, plus 1 dead snapshot + 1 dead packlet.
    let live_chunk = b"live chunk data".repeat(500);
    let live_digest = Blake3Digest::hash(&live_chunk);
    let mut live_pb = PackletBuilder::new();
    live_pb.push_chunk(live_digest, live_chunk.clone()).unwrap();
    let live_packlet = live_pb.finish(&auth.keys).unwrap();
    store
        .put(
            &s3_keys::packlet(&live_packlet.packlet_blake3),
            live_packlet.bytes,
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();

    let dead_chunk = b"dead chunk data".repeat(500);
    let dead_digest = Blake3Digest::hash(&dead_chunk);
    let mut dead_pb = PackletBuilder::new();
    dead_pb.push_chunk(dead_digest, dead_chunk).unwrap();
    let dead_packlet = dead_pb.finish(&auth.keys).unwrap();
    store
        .put(
            &s3_keys::packlet(&dead_packlet.packlet_blake3),
            dead_packlet.bytes,
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();

    let root_entries = vec![InodeEntry {
        name: "live.bin".into(),
        mode: 0o644,
        size: u64::try_from(live_chunk.len()).unwrap(),
        mtime_ns: 1,
        payload: InodePayload::SingleChunk {
            blake3: live_digest,
        },
    }];
    let root_tree = hash_directory(&root_entries).unwrap();
    let author_ep = IrohEndpointId::from_bytes([0xAA; 32]);
    let ws = WorkspaceName::new("main").unwrap();
    let live_tree = SnapshotTree {
        roots: root_tree.into(),
        directories: BTreeMap::from([(root_tree, root_entries)]),
        manifests: BTreeMap::new(),
    };
    let live = seal_snapshot(&auth.keys, &live_tree, |content| {
        sign_snapshot_header(
            &auth.root,
            auth.config.space_id,
            SliceKind::LeasedWorkspace,
            Some(ws.clone()),
            1,
            1,
            None,
            content,
            now,
            author_ep,
            None,
        )
    });
    let live_snap_digest = put_sealed_snapshot(store.as_ref(), live.unwrap()).await;

    let dead_snap_digest = Blake3Digest::hash(b"stale-snapshot");
    store
        .put(
            &s3_keys::snapshot(&dead_snap_digest),
            b"stale-snapshot".to_vec(),
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();

    let lease = sign_workspace_lease(
        &auth.root,
        auth.config.space_id,
        ws.clone(),
        Some(author_ep),
        Some(auth.root.public_key().clone()),
        1,
        LeaseMode::Strict,
        VcsMode::Git,
        live_snap_digest,
        now,
        None,
    )
    .unwrap();
    put_sealed(
        store.as_ref(),
        &auth.keys,
        &s3_keys::workspace_lease(&auth.keys, &ws),
        LEASE_AAD,
        &lease,
        PutCondition::IfNoneMatchStar,
    )
    .await
    .unwrap();

    // The dead objects have reached the retention age, the live ones are new.
    for key in [
        s3_keys::snapshot(&dead_snap_digest),
        s3_keys::packlet(&dead_packlet.packlet_blake3),
    ] {
        store
            .set_stored_at(&key, now - GC_RETENTION_SECONDS)
            .unwrap();
    }

    // Dry-run GC reports dead snapshot + dead packlet without deleting.
    let dry = execute_worker(
        WorkerRequest::Gc {
            config: Box::new(auth.config.clone()),
            subkeys: Box::new(subkeys.clone()),
            dry_run: true,
            lock: None,
        },
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        state.path(),
    )
    .await
    .unwrap();
    assert_eq!(
        dry,
        WorkerResponse::GcReport {
            dry_run: true,
            unreferenced_snapshots: vec![dead_snap_digest],
            unreferenced_packlets: vec![dead_packlet.packlet_blake3],
            expired_claims: 0,
            retained_recent: 3,
            deleted: 0,
        }
    );

    // Live GC with writer lock authority deletes exactly the 2 unreferenced objects and releases git_lock.
    let ml_seed = [0x61u8; 32];
    let ed_seed = [0x62u8; 32];
    let worker_kp = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
    let worker_grant = sign_space_grant(
        &auth.root,
        &auth.access,
        author_ep,
        worker_kp.public_key().clone(),
        GrantRole::Writer,
        vec![],
        now.saturating_sub(10),
        now + 600,
    )
    .unwrap();
    let lock = WorkerLockAuthority {
        member: author_ep,
        workspace: ws,
        mldsa65_seed_b64: B64.encode(ml_seed),
        ed25519_seed_b64: B64.encode(ed_seed),
        grant: worker_grant,
    };
    let live = execute_worker(
        WorkerRequest::Gc {
            config: Box::new(auth.config.clone()),
            subkeys: Box::new(subkeys),
            dry_run: false,
            lock: Some(Box::new(lock)),
        },
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        state.path(),
    )
    .await
    .unwrap();
    assert_eq!(
        live,
        WorkerResponse::GcReport {
            dry_run: false,
            unreferenced_snapshots: vec![dead_snap_digest],
            unreferenced_packlets: vec![dead_packlet.packlet_blake3],
            expired_claims: 0,
            retained_recent: 3,
            deleted: 2,
        }
    );
    assert!(store
        .get(&s3_keys::snapshot(&live_snap_digest))
        .await
        .unwrap()
        .is_some());
    assert!(store
        .get(&s3_keys::packlet(&live_packlet.packlet_blake3))
        .await
        .unwrap()
        .is_some());
    assert!(store
        .get(&s3_keys::snapshot(&dead_snap_digest))
        .await
        .unwrap()
        .is_none());
    assert!(store
        .get(&s3_keys::packlet(&dead_packlet.packlet_blake3))
        .await
        .unwrap()
        .is_none());
    // The lock was released by ending it, not by deleting it.
    let lock_key = s3_keys::git_lock();
    let sealed = store.get(lock_key).await.unwrap().unwrap().bytes;
    let ended: GitRefLock = open_record(&auth.keys, lock_key, GIT_LOCK_AAD, &sealed).unwrap();
    assert_eq!(ended.expires_at, ended.acquired_at + 1);
}

/// Store that records every write, and whose clock can jump while packlets are uploaded.
struct OrderedObjectStore {
    inner: InMemoryObjectStore,
    puts: std::sync::Mutex<Vec<String>>,
    slow_packlets: Option<(Arc<FakeClock>, u64)>,
    /// Store the next lease, but report a broken connection.
    lose_lease_reply: AtomicBool,
    /// Writes wait while a test holds this for writing.
    gate: tokio::sync::RwLock<()>,
    /// The next lease that is stored waits while a test holds this for writing.
    lease_gate: (AtomicBool, tokio::sync::RwLock<()>),
    /// Reads of snapshots wait while a test holds this for writing.
    snapshot_gate: tokio::sync::RwLock<()>,
    /// Reads of snapshots that have begun.
    snapshot_reads: AtomicUsize,
}

impl OrderedObjectStore {
    fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: InMemoryObjectStore::new(clock),
            puts: std::sync::Mutex::new(Vec::new()),
            slow_packlets: None,
            lose_lease_reply: AtomicBool::new(false),
            gate: tokio::sync::RwLock::new(()),
            lease_gate: (AtomicBool::new(false), tokio::sync::RwLock::new(())),
            snapshot_gate: tokio::sync::RwLock::new(()),
            snapshot_reads: AtomicUsize::new(0),
        }
    }

    fn with_slow_packlets(clock: &Arc<FakeClock>, seconds: u64) -> Self {
        let mut store = Self::new(Arc::clone(clock) as Arc<dyn Clock>);
        store.slow_packlets = Some((Arc::clone(clock), seconds));
        store
    }

    fn clear_puts(&self) {
        self.puts.lock().unwrap().clear();
    }

    fn recorded_puts(&self) -> Vec<String> {
        self.puts.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ObjectStore for OrderedObjectStore {
    async fn get(&self, key: &str) -> space_core::Result<Option<space_core::ports::ObjectData>> {
        if key.starts_with("snapshots/") {
            self.snapshot_reads.fetch_add(1, Ordering::SeqCst);
            drop(self.snapshot_gate.read().await);
        }
        self.inner.get(key).await
    }

    async fn get_record(
        &self,
        key: &str,
    ) -> space_core::Result<Option<space_core::ports::StoredRecord>> {
        self.inner.get_record(key).await
    }

    async fn get_if_changed(
        &self,
        key: &str,
        etag: Option<&str>,
    ) -> space_core::Result<space_core::ports::Conditional> {
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> space_core::Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end_inclusive).await
    }

    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        condition: PutCondition,
    ) -> space_core::Result<String> {
        self.puts.lock().unwrap().push(key.to_owned());
        drop(self.gate.read().await);
        let (waits, lease_gate) = &self.lease_gate;
        if key.starts_with("leases/") && waits.swap(false, Ordering::SeqCst) {
            drop(lease_gate.read().await);
        }
        if let Some((clock, seconds)) = &self.slow_packlets {
            if key.starts_with("packlets/") {
                clock.advance(*seconds);
            }
        }
        let etag = self.inner.put(key, bytes, condition).await?;
        if key.starts_with("leases/") && self.lose_lease_reply.swap(false, Ordering::SeqCst) {
            let broken = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            return Err(SpaceError::storage("test-store", broken));
        }
        Ok(etag)
    }

    async fn delete(&self, key: &str) -> space_core::Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> space_core::Result<Vec<space_core::ports::ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

fn spawn_daemon_with_clock(
    space: &str,
    run_dir: &Path,
    state_dir: &Path,
    store: Arc<dyn ObjectStore>,
    clock: Arc<dyn Clock>,
) -> RunningDaemon {
    let mounts = Arc::new(FakeMounts::default());
    spawn_daemon_with_mounts(space, (run_dir, state_dir), store, clock, mounts)
}

fn spawn_daemon_with_mounts(
    space: &str,
    (run_dir, state_dir): (&Path, &Path),
    store: Arc<dyn ObjectStore>,
    clock: Arc<dyn Clock>,
    os_mounts: Arc<dyn OsMounts>,
) -> RunningDaemon {
    let options = daemon_options(space, (run_dir, state_dir), store, clock, os_mounts);
    start(options, CancellationToken::new()).unwrap()
}

/// Options of a daemon that checks its leases only when a test asks it to.
fn daemon_options(
    space: &str,
    (run_dir, state_dir): (&Path, &Path),
    store: Arc<dyn ObjectStore>,
    clock: Arc<dyn Clock>,
    os_mounts: Arc<dyn OsMounts>,
) -> DaemonOptions {
    DaemonOptions {
        space: SpaceName::new(space).unwrap(),
        run_dir: run_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        home_dir: None,
        cache_home: Some(state_dir.with_file_name("cache")),
        config_home: None,
        sockets: KleyadSockets::in_run_dir(run_dir),
        object_store_override: Some(store),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
        os_mounts,
        clock,
        flushes_in_background: false,
        follows_contributions: false,
        space_format: space_core::limits::SPACE_FORMAT,
        heartbeats_on_request: true,
    }
}

fn build_custom_attach_request(
    auth: &SpaceAuthority,
    enroll: &SpaceIpcResponse,
    role: GrantRole,
    workspaces: Vec<WorkspaceName>,
    issued_at: u64,
    expires_at: u64,
) -> SpaceIpcRequest {
    let current = (&auth.access, &auth.keys);
    build_attach_request_of(
        auth, current, enroll, role, workspaces, issued_at, expires_at,
    )
}

/// Request with a grant and keys of the generation that `current` stands for.
fn build_attach_request_of(
    auth: &SpaceAuthority,
    (access, keys): (&AccessState, &SpaceDomainKeys),
    enroll: &SpaceIpcResponse,
    role: GrantRole,
    workspaces: Vec<WorkspaceName>,
    issued_at: u64,
    expires_at: u64,
) -> SpaceIpcRequest {
    let SpaceIpcResponse::EnrollInfo {
        endpoint_id,
        member_public_key,
        mlkem768_encaps_key_b64,
        ..
    } = enroll
    else {
        panic!("expected EnrollInfo, got {enroll:?}");
    };
    let grant = sign_space_grant(
        &auth.root,
        access,
        *endpoint_id,
        member_public_key.clone(),
        role,
        workspaces,
        issued_at,
        expires_at,
    )
    .unwrap();
    let subkeys = AttachSubkeys {
        domain_keys: keys.clone(),
        root_public_key: auth.root.public_key().clone(),
        s3_credentials: None,
    };
    let sealed = seal_attach_subkeys(mlkem768_encaps_key_b64, &grant, &subkeys).unwrap();
    SpaceIpcRequest::AttachGrant {
        ipc_version: IPC_VERSION_V1,
        config: Box::new(auth.config.clone()),
        grant: Box::new(grant),
        mlkem768_ciphertext_b64: sealed.mlkem768_ciphertext_b64,
        sealed_subkeys_b64: sealed.sealed_subkeys_b64,
        mountpoint: None,
        headless: true,
        copy: false,
        workspace: None,
        lease_mode: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn causal_spack_before_snap_flush_s3_range_hydration_when_kleyad_offline_and_412_quarantine_fencing(
) {
    use space_nfs::proto::{CreateHow3, NfsStat3, SAttr3};

    let tmp_a = short_tmp();
    let tmp_b = short_tmp();
    let kleyad_a = TestKleyad::start(tmp_a.path().join("run")).await;
    let kleyad_b = TestKleyad::start(tmp_b.path().join("run")).await;

    let store = Arc::new(OrderedObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x71);
    auth.init(&store.inner);
    let clock = Arc::new(SystemClock);

    let daemon_a = spawn_daemon_with_clock(
        "alpha",
        &kleyad_a.run_dir,
        &tmp_a.path().join("state"),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let daemon_b = spawn_daemon_with_clock(
        "alpha",
        &kleyad_b.run_dir,
        &tmp_b.path().join("state"),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    );

    attach_via_ipc(&daemon_a, &auth, None).await;
    attach_via_ipc(&daemon_b, &auth, None).await;

    let ws = WorkspaceName::new("ws-split").unwrap();
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Optimistic),
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    // Write a multi-chunk (>100 KiB) file, an inline file, and a LocalScratch `target/` file on Host A.
    let vfs_a = daemon_a.daemon().vfs().await.unwrap();
    let ws_ino = vfs_a.lookup_rel_path("ws/ws-split").unwrap().unwrap();
    let default_sattr = SAttr3 {
        mode: Some(0o644),
        uid: None,
        gid: None,
        size: None,
        atime: None,
        mtime: None,
    };
    let big_payload: Vec<u8> = (0..140_000u32)
        .map(|i| u8::try_from((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF).unwrap())
        .collect();
    let big_file = vfs_a
        .create(ws_ino, "large.bin", CreateHow3::Unchecked(default_sattr))
        .await
        .unwrap();
    vfs_a.write(big_file.ino, 0, &big_payload).await.unwrap();

    let note_file = vfs_a
        .create(ws_ino, "note.txt", CreateHow3::Unchecked(default_sattr))
        .await
        .unwrap();
    vfs_a
        .write(note_file.ino, 0, b"hello from epoch 1")
        .await
        .unwrap();

    let target_dir_ino = vfs_a.seed_remote_dir("ws/ws-split/target", 0o755).unwrap();
    let scratch_file = vfs_a
        .create(
            target_dir_ino,
            "ignored.o",
            CreateHow3::Unchecked(default_sattr),
        )
        .await
        .unwrap();
    vfs_a
        .write(scratch_file.ino, 0, b"local scratch artifact")
        .await
        .unwrap();

    // Verify causal upload ordering on flush: packlets/*.spack -> snapshots/*.snap -> leases/ws-*.sealed.
    store.clear_puts();
    let flushed_snap = daemon_a.daemon().flush_workspace(&ws).await.unwrap();
    let puts = store.recorded_puts();
    let spack_pos = puts
        .iter()
        .position(|k| k.starts_with("packlets/"))
        .expect("packlet uploaded");
    assert!(puts[spack_pos].strip_suffix(".spack").is_some());
    let snap_pos = puts
        .iter()
        .position(|k| k == &s3_keys::snapshot(&flushed_snap))
        .expect("snapshot uploaded");
    let lease_pos = puts
        .iter()
        .position(|k| k == &s3_keys::workspace_lease(&auth.keys, &ws))
        .expect("lease updated");
    assert!(
        spack_pos < snap_pos && snap_pos < lease_pos,
        "causal upload order violated: {puts:?}"
    );

    // Release on Host A, attach on Host B, STOP kleyad_b, and verify cold chunk READ3 succeeds via S3 Range GET!
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &SpaceIpcRequest::WsRelease {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert_eq!(
        ipc_request(
            daemon_b.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Optimistic),
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    // Stop Host B's kleyad so zero mesh peers are reachable; S3 Range GET fallback must serve cold chunks!
    kleyad_b.stop().await;

    let vfs_b = daemon_b.daemon().vfs().await.unwrap();
    assert!(
        vfs_b
            .lookup_rel_path("ws/ws-split/target/ignored.o")
            .unwrap()
            .is_none(),
        "LocalScratch target/ must be excluded from S3 snapshots"
    );
    let large_b_ino = vfs_b
        .lookup_rel_path("ws/ws-split/large.bin")
        .unwrap()
        .expect("large.bin hydrated sparsely");
    let read_b = vfs_b
        .read(large_b_ino, 0, u32::try_from(big_payload.len()).unwrap())
        .await
        .expect("cold chunk hydrated via S3 Range GET while kleyad offline");
    assert_eq!(read_b.data, big_payload);

    // Now test HTTP 412 split-brain fencing + quarantine:
    // Host B holds epoch 3; Host B writes winner.txt, Wait — first let Host B release so Host A attaches at epoch 5,
    // then Host B takes over (`takeover: true`) at epoch 6 while Host A still holds dirty offline edits at epoch 5!
    assert_eq!(
        ipc_request(
            daemon_b.control_socket(),
            &SpaceIpcRequest::WsRelease {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Optimistic),
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    // Host A writes uncommitted offline file at its epoch (epoch 5).
    let alpha_ws_ino = vfs_a.lookup_rel_path("ws/ws-split").unwrap().unwrap();
    let orphan_file = vfs_a
        .create(
            alpha_ws_ino,
            "uncommitted.txt",
            CreateHow3::Unchecked(default_sattr),
        )
        .await
        .unwrap();
    vfs_a
        .write(orphan_file.ino, 0, b"precious offline edit")
        .await
        .unwrap();

    // Host B takes over with `takeover: true` (advancing epoch to 6) and flushes `winner.txt`.
    assert_eq!(
        ipc_request(
            daemon_b.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Optimistic),
                takeover: true,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    let beta_ws_ino = vfs_b.lookup_rel_path("ws/ws-split").unwrap().unwrap();
    let winner_file = vfs_b
        .create(
            beta_ws_ino,
            "winner.txt",
            CreateHow3::Unchecked(default_sattr),
        )
        .await
        .unwrap();
    vfs_b
        .write(winner_file.ino, 0, b"winning epoch payload")
        .await
        .unwrap();
    daemon_b.daemon().flush_workspace(&ws).await.unwrap();

    // Host A now attempts to release/flush its superseded epoch -> HTTP 412 -> Fenced!
    let fenced_resp = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::WsRelease {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(
            fenced_resp,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Fenced,
                ..
            }
        ),
        "expected Fenced, got {fenced_resp:?}"
    );

    // 1) Quarantine record exists in S3;
    assert_eq!(store.list("quarantine/").await.unwrap().len(), 1);
    // 2) Host A's `ws/ws-split` is fenced ROFS, and its commit-signing key was zeroized/dropped;
    let post_fence_write = vfs_a
        .create(
            alpha_ws_ino,
            "blocked.txt",
            CreateHow3::Unchecked(default_sattr),
        )
        .await;
    assert!(matches!(post_fence_write, Err((NfsStat3::RoFs, _))));
    let sign_after_fence = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(b"tree 0000\n\ntest\n"),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        sign_after_fence,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Fenced,
            ..
        }
    ));
    // 3) Orphaned file is preserved under `ws/.quarantine/ws-split@epoch-5/uncommitted.txt`,
    //    and `ws/ws-split/winner.txt` adopted the winning epoch!
    let quarantined_ino = vfs_a
        .lookup_rel_path("ws/.quarantine/ws-split@epoch-5/uncommitted.txt")
        .unwrap()
        .expect("orphaned file preserved in ws/.quarantine");
    let quarantined_data = vfs_a.read(quarantined_ino, 0, 1024).await.unwrap();
    assert_eq!(quarantined_data.data, b"precious offline edit");

    let adopted_winner_ino = vfs_a
        .lookup_rel_path("ws/ws-split/winner.txt")
        .unwrap()
        .expect("winning snapshot adopted");
    let adopted_data = vfs_a.read(adopted_winner_ino, 0, 1024).await.unwrap();
    assert_eq!(adopted_data.data, b"winning epoch payload");

    daemon_b.shutdown().await.unwrap();
    daemon_a.shutdown().await.unwrap();
    kleyad_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_expiry_and_peer_revoke_zeroize_keys_and_enforce_role_authorization() {
    let tmp_a = short_tmp();
    let tmp_b = short_tmp();
    let tmp_c = short_tmp();
    let kleyad_a = TestKleyad::start(tmp_a.path().join("run")).await;
    let kleyad_b = TestKleyad::start(tmp_b.path().join("run")).await;
    let kleyad_c = TestKleyad::start(tmp_c.path().join("run")).await;

    let clock = Arc::new(FakeClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new(
        Arc::clone(&clock) as Arc<dyn Clock>
    ));
    let auth = SpaceAuthority::new("alpha", 0x81);
    auth.init(store.as_ref());

    let daemon_a = spawn_daemon_with_clock(
        "alpha",
        &kleyad_a.run_dir,
        &tmp_a.path().join("state"),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let daemon_b = spawn_daemon_with_clock(
        "alpha",
        &kleyad_b.run_dir,
        &tmp_b.path().join("state"),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let daemon_c = spawn_daemon_with_clock(
        "alpha",
        &kleyad_c.run_dir,
        &tmp_c.path().join("state"),
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&clock) as Arc<dyn Clock>,
    );

    // Attach Host A (unscoped Writer, expires 2000), Host B (Reader, expires 2000), Host C (unscoped Writer, expires 5000).
    let enroll_a = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &build_custom_attach_request(&auth, &enroll_a, GrantRole::Writer, vec![], 990, 2_000),
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    let enroll_b = ipc_request(
        daemon_b.control_socket(),
        &SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ipc_request(
            daemon_b.control_socket(),
            &build_custom_attach_request(&auth, &enroll_b, GrantRole::Reader, vec![], 990, 2_000),
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    let enroll_c = ipc_request(
        daemon_c.control_socket(),
        &SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ipc_request(
            daemon_c.control_socket(),
            &build_custom_attach_request(&auth, &enroll_c, GrantRole::Writer, vec![], 990, 5_000),
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    let cap = CapabilityName::new("spaces").unwrap();
    let expected_rk =
        kleya_core::Blake3Digest::from_bytes(&derive_route_key(&auth.config.space_id));
    for router in [&kleyad_a.router, &kleyad_b.router, &kleyad_c.router] {
        let r = Arc::clone(router);
        let c = cap.clone();
        let rk = expected_rk.clone();
        wait_until(Duration::from_secs(5), move || {
            let r = Arc::clone(&r);
            let c = c.clone();
            let rk = rk.clone();
            async move { r.find_capability(&c, "alpha").and_then(|d| d.route_key) == Some(rk) }
        })
        .await;
    }

    // Install active credentials on Host A.
    let packet_json = serde_json::json!({
        "generation": "gen-1",
        "expires": 4_000,
        "values": { "GH_TOKEN": "ghp_live_token" }
    });
    let sealed_creds = seal_credentials(
        &auth.keys,
        &auth.root,
        auth.config.space_id,
        1,
        4_000,
        &serde_json::to_vec(&packet_json).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &SpaceIpcRequest::InstallCreds {
                ipc_version: IPC_VERSION_V1,
                sealed: sealed_creds,
                persist_s3: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert!(daemon_a.daemon().content().has_active_creds());

    // Reader peer B connects to Host A and attempts to forge a RevokeCredentials broadcast -> REJECTED!
    let reader_client = daemon_b
        .daemon()
        .connect_peer(kleyad_a.endpoint_id, None, kleyad_a.direct_addrs.clone())
        .await
        .unwrap();
    let _ = daemon_b
        .daemon()
        .mesh()
        .announce(&ControlFrame::RevokeCredentials { generation: 99 })
        .await;
    // Wait for Host A to reject and evict Reader B's inbound control stream! Peer C has connected
    // by itself, and stays.
    wait_until(Duration::from_secs(5), || {
        let ended = !reader_client.is_alive();
        async move { ended }
    })
    .await;
    assert!(
        daemon_a.daemon().content().has_active_creds(),
        "Reader peer must not be able to revoke Space credentials"
    );
    assert_eq!(daemon_a.daemon().content().revoked_generation(), None);

    // Unscoped Writer peer C connects to Host A and issues RevokeCreds -> Host A immediately zeroizes ActiveCreds!
    let writer_client = daemon_c
        .daemon()
        .connect_peer(kleyad_a.endpoint_id, None, kleyad_a.direct_addrs.clone())
        .await
        .unwrap();
    let chunk_digest = daemon_a
        .daemon()
        .publish_chunk(b"mesh chunk before expiry")
        .unwrap();
    let got_chunks = writer_client
        .fetch_chunks(&[chunk_digest], &Progress::default())
        .await
        .unwrap();
    assert_eq!(got_chunks.len(), 1);

    assert_eq!(
        ipc_request(
            daemon_c.control_socket(),
            &SpaceIpcRequest::RevokeCreds {
                ipc_version: IPC_VERSION_V1,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon_a.daemon());
        async move { !d.content().has_active_creds() }
    })
    .await;
    assert_eq!(daemon_a.daemon().content().revoked_generation(), Some(1));

    // Attach a workspace on Host A before grant expiry, then advance clock past Host A's grant expiry (2000).
    let ws = WorkspaceName::new("ws-exp").unwrap();
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: Some(LeaseMode::Strict),
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert!(daemon_a.daemon().has_live_subkeys().await);

    clock.set(2_500);
    // Peer C's established session to Host A must reject chunk fetches once Host A's peer_grant (2000) expired!
    assert!(writer_client
        .fetch_chunks(&[chunk_digest], &Progress::default())
        .await
        .is_err());

    // Operational IPC on Host A triggers deterministic grant expiry eviction & subkey/commit-key zeroization.
    let expired_env = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws,
            sign_program: "/opt/kleya/bin/kleya".into(),
            host_files: false,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        expired_env,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Unauthorized,
            ..
        }
    ));
    assert!(!daemon_a.daemon().has_live_subkeys().await);
    assert_eq!(daemon_a.daemon().mesh().online_peer_count().await, 0);

    // A grant that is sealed for the key pair of before the expiry does not open.
    let old_key =
        build_custom_attach_request(&auth, &enroll_a, GrantRole::Writer, vec![], 2_400, 6_000);
    let response = ipc_request(daemon_a.control_socket(), &old_key).await;
    assert!(refusal(response.unwrap()).contains("repeat the command"));
    let enroll_a = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();

    // Refreshing Host A via a new AttachGrant (expires 6000) restores live subkeys cleanly.
    assert_eq!(
        ipc_request(
            daemon_a.control_socket(),
            &build_custom_attach_request(&auth, &enroll_a, GrantRole::Writer, vec![], 2_400, 6_000),
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    assert!(daemon_a.daemon().has_live_subkeys().await);

    daemon_c.shutdown().await.unwrap();
    daemon_b.shutdown().await.unwrap();
    daemon_a.shutdown().await.unwrap();
    kleyad_c.stop().await;
    kleyad_b.stop().await;
    kleyad_a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_space_daemon_lock_peer_presence_cleanup_and_reader_gc_rejected() {
    let tmp = short_tmp();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let kleyad = TestKleyad::start(run_dir.clone()).await;
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x91);
    auth.init(store.as_ref());

    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, Arc::clone(&store));
    attach_via_ipc(&daemon, &auth, None).await;

    // PeerPresence record was published on AttachGrant.
    assert_eq!(store.list("peers/").await.unwrap().len(), 1);

    // Attempting to start a duplicate daemon on the same (state_dir, space) fails without
    // destroying the live daemon's run-<hex> directory or control socket!
    let dup_opts = DaemonOptions {
        space: SpaceName::new("alpha").unwrap(),
        run_dir: run_dir.clone(),
        state_dir: state_dir.clone(),
        home_dir: None,
        cache_home: None,
        config_home: None,
        sockets: KleyadSockets::in_run_dir(&run_dir),
        object_store_override: Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
        os_mounts: Arc::new(FakeMounts::default()),
        clock: Arc::new(SystemClock),
        heartbeats_on_request: false,
        flushes_in_background: false,
        follows_contributions: false,
        space_format: space_core::limits::SPACE_FORMAT,
    };
    assert!(start(dup_opts, CancellationToken::new()).is_err());

    // Original daemon control socket and state are untouched and healthy.
    let status = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        status,
        SpaceIpcResponse::Status { mounted: true, .. }
    ));

    // Clean unmount deletes PeerPresence from S3 and unregisters `spaces/alpha` from kleyad.
    let cap = CapabilityName::new("spaces").unwrap();
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::Unmount {
                ipc_version: IPC_VERSION_V1,
                force: false,
                offline: false,
                discard: false,
            },
        )
        .await
        .unwrap(),
        unmounted_clean()
    );
    daemon.wait().await.unwrap();
    assert_eq!(store.list("peers/").await.unwrap().len(), 0);
    wait_until(Duration::from_secs(5), || {
        let router = Arc::clone(&kleyad.router);
        let cap = cap.clone();
        async move { router.find_capability(&cap, "alpha").is_none() }
    })
    .await;

    // Adversarial worker GC check: Reader grant cannot acquire git_lock or sweep S3 objects.
    let now = SystemClock.now_unix();
    let dead_snap = Blake3Digest::hash(b"orphan-snap");
    store
        .put(
            &s3_keys::snapshot(&dead_snap),
            b"orphan-snap".to_vec(),
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();
    let ml_seed = [0x92u8; 32];
    let ed_seed = [0x93u8; 32];
    let reader_kp = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
    let ep = IrohEndpointId::from_bytes([0xBB; 32]);
    let reader_grant = sign_space_grant(
        &auth.root,
        &auth.access,
        ep,
        reader_kp.public_key().clone(),
        GrantRole::Reader,
        vec![],
        now.saturating_sub(10),
        now + 600,
    )
    .unwrap();
    let reader_gc = execute_worker(
        WorkerRequest::Gc {
            config: Box::new(auth.config.clone()),
            subkeys: Box::new(AttachSubkeys {
                domain_keys: auth.keys.clone(),
                root_public_key: auth.root.public_key().clone(),
                s3_credentials: None,
            }),
            dry_run: false,
            lock: Some(Box::new(WorkerLockAuthority {
                member: ep,
                workspace: WorkspaceName::new("main").unwrap(),
                mldsa65_seed_b64: B64.encode(ml_seed),
                ed25519_seed_b64: B64.encode(ed_seed),
                grant: reader_grant,
            })),
        },
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        &state_dir,
    )
    .await;
    assert!(reader_gc.is_err(), "Reader grant must not execute live GC");
    assert!(
        store
            .get(&s3_keys::snapshot(&dead_snap))
            .await
            .unwrap()
            .is_some(),
        "Unauthorized GC must not delete S3 snapshots"
    );

    kleyad.stop().await;
}

#[test]
fn kleya_spaced_answers_version_with_its_name_and_package_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kleya-spaced"))
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let line = format!("kleya-spaced {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), line);
}

/// One Space with a bucket whose clock is separate from the hosts' clock.
struct Timed {
    server: Arc<FakeClock>,
    host: Arc<FakeClock>,
    store: Arc<OrderedObjectStore>,
    auth: SpaceAuthority,
    ws: WorkspaceName,
    grant: (u64, u64),
    mountpoint: Option<PathBuf>,
}

/// One Node with its `kleyad`, run directory and state directory.
struct Node {
    tmp: TempDir,
    kleyad: TestKleyad,
    mounts: Arc<FakeMounts>,
    /// Real mount commands, used in place of `mounts`.
    system_mounts: Option<Arc<dyn OsMounts>>,
}

impl Node {
    async fn new() -> Self {
        let tmp = short_tmp();
        let kleyad = TestKleyad::start(tmp.path().join("run")).await;
        let mounts = Arc::new(FakeMounts::default());
        Self {
            tmp,
            kleyad,
            mounts,
            system_mounts: None,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    /// The default place of the local store.
    fn place(&self) -> PathBuf {
        self.state_dir().join("alpha")
    }

    fn store_dir(&self) -> PathBuf {
        self.place().join("store")
    }

    fn marks_path(&self) -> PathBuf {
        self.state_dir().join("alpha/lease-marks.json")
    }
}

/// Answer to an unmount that has stored and released everything.
fn unmounted_clean() -> SpaceIpcResponse {
    SpaceIpcResponse::Unmounted {
        store_retained: false,
        durability: Some(published_clean()),
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        host_files_left: None,
    }
}

/// Status of a host that shares its work with all hosts and has nothing to store or to publish.
fn published_clean() -> DurabilityStatus {
    DurabilityStatus {
        shared: SharedPublicationStatus {
            scope: SharedPublicationScope::Shared,
            ..SharedPublicationStatus::default()
        },
        ..DurabilityStatus::default()
    }
}

/// The same answer without the times at which this host has looked at the shared slices.
fn without_times(mut answer: SpaceIpcResponse) -> SpaceIpcResponse {
    if let SpaceIpcResponse::Unmounted {
        durability: Some(status),
        ..
    } = &mut answer
    {
        status.shared.last_published_at = None;
        status.shared.last_applied_at = None;
    }
    answer
}

const T0: u64 = 1_760_000_000;

impl Timed {
    fn new(seed: u8, store: impl FnOnce(&Arc<FakeClock>) -> OrderedObjectStore) -> Self {
        let server = Arc::new(FakeClock::new(T0));
        let (auth, store) = (SpaceAuthority::new("alpha", seed), store(&server));
        auth.init(&store.inner);
        Self {
            host: Arc::new(FakeClock::new(T0)),
            store: Arc::new(store),
            server,
            auth,
            ws: WorkspaceName::new("agent-1").unwrap(),
            grant: (T0 - 10, T0 + 10 * 86_400),
            mountpoint: None,
        }
    }

    fn plain(seed: u8) -> Self {
        Self::new(seed, |server| {
            OrderedObjectStore::new(Arc::clone(server) as Arc<dyn Clock>)
        })
    }

    fn spawn(&self, node: &Node) -> RunningDaemon {
        spawn_daemon_with_mounts(
            "alpha",
            (&node.kleyad.run_dir, &node.state_dir()),
            Arc::clone(&self.store) as Arc<dyn ObjectStore>,
            Arc::clone(&self.host) as Arc<dyn Clock>,
            node.system_mounts
                .clone()
                .unwrap_or_else(|| node.mounts.clone()),
        )
    }

    async fn enroll(&self, daemon: &RunningDaemon) -> SpaceIpcResponse {
        let ipc_version = IPC_VERSION_V1;
        let enroll = SpaceIpcRequest::EnrollInfo { ipc_version };
        ipc_request(daemon.control_socket(), &enroll).await.unwrap()
    }

    /// Attach request for the daemon that gave `enroll`, for every workspace.
    fn attach_request(&self, enroll: &SpaceIpcResponse) -> SpaceIpcRequest {
        let (issued_at, expires_at) = self.grant;
        let role = GrantRole::Writer;
        let mut request =
            build_custom_attach_request(&self.auth, enroll, role, vec![], issued_at, expires_at);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut request
        {
            *mountpoint = self.mountpoint.as_ref().map(|p| p.display().to_string());
            *headless = mountpoint.is_none();
        }
        request
    }

    async fn attach_space(&self, daemon: &RunningDaemon) -> SpaceIpcResponse {
        let request = self.attach_request(&self.enroll(daemon).await);
        ipc_request(daemon.control_socket(), &request)
            .await
            .unwrap()
    }

    async fn attach_ws(&self, daemon: &RunningDaemon, takeover: bool) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: self.ws.clone(),
            mode: Some(LeaseMode::Optimistic),
            takeover,
        };
        ipc_request(daemon.control_socket(), &request)
            .await
            .unwrap()
    }

    async fn start(&self, node: &Node) -> RunningDaemon {
        let daemon = self.spawn(node);
        assert_eq!(self.attach_space(&daemon).await, SpaceIpcResponse::Ok);
        daemon
    }

    async fn write(&self, daemon: &RunningDaemon, name: &str, bytes: &[u8]) {
        use space_nfs::proto::{CreateHow3, SAttr3};
        let vfs = daemon.daemon().vfs().await.unwrap();
        let dir = format!("ws/{}", self.ws);
        let dir = vfs.lookup_rel_path(&dir).unwrap().unwrap();
        let attributes = SAttr3 {
            mode: Some(0o644),
            uid: None,
            gid: None,
            size: None,
            atime: None,
            mtime: None,
        };
        let how = CreateHow3::Unchecked(attributes);
        let file = vfs.create(dir, name, how).await.unwrap();
        vfs.write(file.ino, 0, bytes).await.unwrap();
    }

    async fn has_file(&self, daemon: &RunningDaemon, name: &str) -> bool {
        let vfs = daemon.daemon().vfs().await.unwrap();
        let path = format!("ws/{}/{name}", self.ws);
        vfs.lookup_rel_path(&path).unwrap().is_some()
    }

    fn lease_key(&self) -> String {
        s3_keys::workspace_lease(&self.auth.keys, &self.ws)
    }

    async fn stored_lease(&self) -> (Vec<u8>, WorkspaceLease) {
        let key = self.lease_key();
        let bytes = self.store.get(&key).await.unwrap().unwrap().bytes;
        let lease = open_record(&self.auth.keys, &key, LEASE_AAD, &bytes).unwrap();
        (bytes, lease)
    }

    fn subkeys(&self) -> AttachSubkeys {
        AttachSubkeys {
            domain_keys: self.auth.keys.clone(),
            root_public_key: self.auth.root.public_key().clone(),
            s3_credentials: None,
        }
    }

    /// Run `kleya-spaced worker` on a machine that has the root key but no marks.
    async fn worker(&self, request: WorkerRequest) -> space_core::Result<WorkerResponse> {
        let operator = short_tmp();
        let store = Arc::clone(&self.store) as Arc<dyn ObjectStore>;
        execute_worker(request, Some(store), operator.path()).await
    }

    /// Authority that `kleya space recover --ws` mints for one workspace.
    fn lease_authority(&self) -> WorkerLockAuthority {
        let (ml_seed, ed_seed) = ([0x31; 32], [0x32; 32]);
        let key = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let member = IrohEndpointId::from_bytes([0x33; 32]);
        let now = self.server.now_unix();
        let grant = sign_space_grant(
            &self.auth.root,
            &self.auth.access,
            member,
            key.public_key().clone(),
            GrantRole::Writer,
            vec![self.ws.clone()],
            now,
            now + 600,
        )
        .unwrap();
        WorkerLockAuthority {
            member,
            workspace: self.ws.clone(),
            mldsa65_seed_b64: B64.encode(ml_seed),
            ed25519_seed_b64: B64.encode(ed_seed),
            grant,
        }
    }

    async fn sign(&self, daemon: &RunningDaemon, payload: &[u8]) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: self.ws.clone(),
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(payload),
        };
        ipc_request(daemon.control_socket(), &request)
            .await
            .unwrap()
    }

    /// Sign a commit through the daemon and write it into `repo`, returning its object ID.
    async fn commit(&self, daemon: &RunningDaemon, repo: &Path, message: &str) -> (String, String) {
        let tree = run_git(repo, &["mktree"], Some(b"")).await;
        let tree = String::from_utf8(tree).unwrap();
        let who = "Agent <agent@kleya.test> 1760000000 +0000";
        let payload = format!(
            "tree {}\nauthor {who}\ncommitter {who}\n\n{message}\n",
            tree.trim()
        );
        let signed = self.sign(daemon, payload.as_bytes()).await;
        let SpaceIpcResponse::CommitSigned {
            sshsig_pem,
            payload_blake3,
            ..
        } = signed
        else {
            panic!("expected CommitSigned, got {signed:?}");
        };
        let object = splice_gpgsig(payload.as_bytes(), &sshsig_pem);
        let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
        let oid = String::from_utf8(run_git(repo, &args, Some(&object)).await).unwrap();
        let sig_key = s3_keys::commit_sig(&self.auth.keys, &payload_blake3);
        (oid.trim().to_owned(), sig_key)
    }

    async fn verify(&self, repo: &Path, rev: &str) -> space_core::Result<WorkerResponse> {
        self.worker(WorkerRequest::VerifyCommit {
            config: Box::new(self.auth.config.clone()),
            subkeys: Box::new(self.subkeys()),
            repo_path: repo.display().to_string(),
            rev: rev.to_owned(),
        })
        .await
    }
}

/// Assert that `response` is a refusal and return its message.
fn refusal(response: SpaceIpcResponse) -> String {
    match response {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Unauthorized,
            reason,
        } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_is_dated_after_an_hour_of_uploads_whatever_the_host_clock_says() {
    let mut t = Timed::new(0xA1, |server| {
        OrderedObjectStore::with_slow_packlets(server, 3_600)
    });
    // The hosts are two hours behind the store; only the grant is checked against them.
    t.host.set(T0 - 7_200);
    t.grant.0 = T0 - 7_300;
    let (node_a, node_b) = (Node::new().await, Node::new().await);
    let a = t.start(&node_a).await;
    assert_eq!(t.attach_ws(&a, false).await, SpaceIpcResponse::Ok);
    let payload: Vec<u8> = (0..140_000u32)
        .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
        .take(140_000)
        .collect();
    t.write(&a, "large.bin", &payload).await;
    a.daemon().flush_workspace(&t.ws).await.unwrap();

    let flushed_at = t.server.now_unix();
    assert!(flushed_at >= T0 + 3_600);
    let (_, lease) = t.stored_lease().await;
    assert_eq!(lease.updated_at, flushed_at);

    let b = t.start(&node_b).await;
    assert_eq!(t.attach_ws(&b, true).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&b, "large.bin").await);

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    node_a.kleyad.stop().await;
    node_b.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_or_missing_lease_is_refused_after_a_restart_and_can_be_recovered() {
    let t = Timed::plain(0xA2);
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "first.txt", b"1").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let (first, first_lease) = t.stored_lease().await;
    t.write(&daemon, "second.txt", b"2").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let (_, second_lease) = t.stored_lease().await;
    // Both flushes happened in one second of store time and under one epoch.
    assert_eq!(first_lease.epoch, second_lease.epoch);
    assert_eq!(second_lease.updated_at, first_lease.updated_at + 1);

    // The bucket goes back to the first flush. The daemon refuses to flush over it, changes
    // nothing in the bucket, and keeps its edits.
    let key = t.lease_key();
    let any = PutCondition::Unconditional;
    t.store.inner.put(&key, first, any).await.unwrap();
    t.write(&daemon, "unsaved.txt", b"3").await;
    t.store.clear_puts();
    let err = daemon.daemon().flush_workspace(&t.ws).await.unwrap_err();
    assert!(matches!(err, SpaceError::LeaseRolledBack { .. }), "{err}");
    assert_eq!(t.store.recorded_puts(), Vec::<String>::new());
    assert_eq!(t.store.list("quarantine/").await.unwrap(), Vec::new());
    assert!(t.has_file(&daemon, "unsaved.txt").await);
    daemon.shutdown().await.unwrap();

    // A restarted daemon still knows better, also if the lease is gone altogether.
    let daemon = t.start(&node).await;
    t.store.clear_puts();
    let older = refusal(t.attach_ws(&daemon, true).await);
    t.store.delete(&key).await.unwrap();
    let missing = refusal(t.attach_ws(&daemon, true).await);
    let expected = format!(
        "kleya space recover alpha --ws agent-1 --mark {}:{}:{}",
        second_lease.epoch, second_lease.updated_at, second_lease.root_snapshot
    );
    assert!(older.contains(&expected), "{older}");
    assert!(missing.contains(&expected), "{missing}");
    assert!(t.store.recorded_puts().iter().all(|k| *k != key));

    // The command, run on a machine without marks, restores the second flush.
    let mark = expected.rsplit(' ').next().unwrap().parse().unwrap();
    let ask = |apply| {
        t.worker(WorkerRequest::RecoverLease {
            config: Box::new(t.auth.config.clone()),
            subkeys: Box::new(t.subkeys()),
            authority: Box::new(t.lease_authority()),
            mark: Some(mark),
            accept_loss: false,
            apply,
        })
    };
    let WorkerResponse::RecoverPlan(plan) = ask(None).await.unwrap() else {
        panic!("expected a recover-plan");
    };
    assert_eq!(plan.newer, None);
    let recovered = ask(Some(plan.confirmed())).await.unwrap();
    assert_eq!(
        recovered,
        WorkerResponse::LeaseRecovered {
            workspace: t.ws.clone(),
            epoch: second_lease.epoch + 1,
            root_snapshot: second_lease.root_snapshot,
            source: RecoveredSource::Mark,
            files_left_out: 0,
        }
    );
    // The repair has a newer epoch, so what was never flushed here goes to quarantine first.
    let fenced = t.attach_ws(&daemon, false).await;
    assert!(
        matches!(
            fenced,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Fenced,
                ..
            }
        ),
        "{fenced:?}"
    );
    let vfs = daemon.daemon().vfs().await.unwrap();
    let kept = vfs.lookup_rel_path("ws/.quarantine/agent-1@epoch-1/unsaved.txt");
    assert!(kept.unwrap().is_some());
    drop(vfs);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "second.txt").await);
    assert!(!t.has_file(&daemon, "unsaved.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marks_that_cannot_be_saved_or_read_stop_the_attach() {
    let t = Timed::plain(0xA3);
    let (node_a, node_b) = (Node::new().await, Node::new().await);
    let a = t.start(&node_a).await;
    assert_eq!(t.attach_ws(&a, false).await, SpaceIpcResponse::Ok);
    let (before, _) = t.stored_lease().await;

    let b = t.start(&node_b).await;
    let blocker = node_b.marks_path().with_extension("json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let refused = t.attach_ws(&b, true).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    assert_eq!(t.stored_lease().await.0, before);
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(t.attach_ws(&b, true).await, SpaceIpcResponse::Ok);
    b.shutdown().await.unwrap();

    std::fs::write(node_b.marks_path(), b"{").unwrap();
    let b = t.spawn(&node_b);
    let SpaceIpcResponse::Error { code, reason } = t.attach_space(&b).await else {
        panic!("a damaged marks file was accepted");
    };
    assert_eq!(code, SpaceIpcErrorCode::Invalid);
    assert!(reason.contains("lease-marks.json"), "{reason}");
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    node_a.kleyad.stop().await;
    node_b.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_signed_offline_verify_once_their_attestation_is_stored_in_time() {
    let mut t = Timed::plain(0xA4);
    t.host.set(T0 + 3_600);
    t.grant.1 = T0 + 10 * 86_400;
    let node = Node::new().await;
    let repo = node.tmp.path().join("clone");
    std::fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "--quiet"], None).await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);

    // Without the store, the time is the last sample plus what has elapsed on this host.
    t.store.inner.set_offline(true);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let (in_time, in_time_key) = t.commit(&daemon, &repo, "in time").await;
    t.store.inner.set_offline(false);
    assert!(t.store.get(&in_time_key).await.unwrap().is_none());
    // That nothing answers says nothing about the commit.
    t.store.inner.set_offline(true);
    assert!(t.verify(&repo, &in_time).await.is_err());
    t.store.inner.set_offline(false);
    let waits = t.verify(&repo, &in_time).await.unwrap();
    assert!(
        matches!(&waits, WorkerResponse::CommitNotVerified { reason }
            if reason.contains("no attestation of this commit")),
        "{waits:?}"
    );

    // The certificate lasts 24 hours. An attestation is accepted until 300 s after it expires.
    let cert_expires_at = T0 + 86_400;
    t.server.set(cert_expires_at + 300);
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let stored = t.store.get(&in_time_key).await.unwrap().unwrap();
    let attestation: CommitAttestation =
        open_record(&t.auth.keys, &in_time_key, COMMIT_SIG_AAD, &stored.bytes).unwrap();
    assert!((T0 + 1..T0 + 60).contains(&attestation.created_at));
    let verified = t.verify(&repo, &in_time).await.unwrap();
    assert!(matches!(
        verified,
        WorkerResponse::CommitVerified { verified: true, .. }
    ));

    // One second later it is discarded: nothing would show that it was signed in time.
    let (_, fresh_key) = t.commit(&daemon, &repo, "renews the certificate").await;
    assert!(t.store.get(&fresh_key).await.unwrap().is_some());
    let renewed_at = t.server.now_unix();
    t.store.inner.set_offline(true);
    let (late, late_key) = t.commit(&daemon, &repo, "too late").await;
    t.store.inner.set_offline(false);
    t.server.set(renewed_at + 86_400 + 301);
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    assert!(t.store.get(&late_key).await.unwrap().is_none());
    let discarded = t.verify(&repo, &late).await.unwrap();
    assert!(
        matches!(discarded, WorkerResponse::CommitNotVerified { .. }),
        "{discarded:?}"
    );

    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_author_gets_a_certificate_once_the_store_can_be_reached() {
    let mut t = Timed::plain(0xA7);
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    let cert_of = |signed| match signed {
        SpaceIpcResponse::CommitSigned { cert_id, .. } => cert_id,
        other => panic!("expected CommitSigned, got {other:?}"),
    };
    let first = cert_of(t.sign(&daemon, b"tree 1\n").await);

    // The same author again changes nothing.
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(cert_of(t.sign(&daemon, b"tree 2\n").await), first);

    let author = AuthorIdentity::new("Another", "another@example.com").unwrap();
    t.auth.config.author_template = Some(author);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    t.store.inner.set_offline(true);
    assert_eq!(cert_of(t.sign(&daemon, b"tree 3\n").await), first);
    t.store.inner.set_offline(false);
    let second = cert_of(t.sign(&daemon, b"tree 4\n").await);
    assert_ne!(second, first);
    assert_eq!(cert_of(t.sign(&daemon, b"tree 5\n").await), second);

    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_signing_ends_when_the_estimated_time_reaches_the_certificates_end() {
    let mut t = Timed::plain(0xA5);
    // The host's clock is an hour behind, so it would still allow signing.
    t.host.set(T0 - 3_600);
    t.grant = (T0 - 3_700, T0 + 6);
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.store.inner.set_offline(true);
    let signed = t.sign(&daemon, b"tree 0000\n\nnow\n").await;
    assert!(matches!(signed, SpaceIpcResponse::CommitSigned { .. }));
    tokio::time::sleep(Duration::from_millis(6_100)).await;
    let reason = refusal(t.sign(&daemon, b"tree 0000\n\nlater\n").await);
    assert!(reason.contains("expired"), "{reason}");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_whose_reply_was_lost_does_not_block_the_next_one() {
    let t = Timed::plain(0xA6);
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    let epoch = t.stored_lease().await.1.epoch;
    t.write(&daemon, "first.txt", b"1").await;
    t.store.lose_lease_reply.store(true, Ordering::SeqCst);
    let lost = daemon.daemon().flush_workspace(&t.ws).await;
    assert!(matches!(lost, Err(SpaceError::Storage { .. })), "{lost:?}");

    // The lease was stored under an ETag that the daemon never heard of.
    t.write(&daemon, "second.txt", b"2").await;
    let digest = daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let (_, lease) = t.stored_lease().await;
    assert_eq!((lease.epoch, lease.root_snapshot), (epoch, digest));
    assert_eq!(t.store.list("quarantine/").await.unwrap(), Vec::new());
    assert!(t.has_file(&daemon, "second.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_again_keeps_marks_that_are_newer_than_the_file() {
    let t = Timed::plain(0xA7);
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    let older_marks = std::fs::read(node.marks_path()).unwrap();
    let (older_lease, _) = t.stored_lease().await;
    t.write(&daemon, "first.txt", b"1").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();

    // The state directory is restored from a backup while the daemon runs.
    std::fs::write(node.marks_path(), &older_marks).unwrap();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_ne!(std::fs::read(node.marks_path()).unwrap(), older_marks);
    daemon.shutdown().await.unwrap();

    let any = PutCondition::Unconditional;
    let key = t.lease_key();
    t.store.inner.put(&key, older_lease, any).await.unwrap();
    let daemon = t.start(&node).await;
    let reason = refusal(t.attach_ws(&daemon, true).await);
    assert!(reason.contains("--mark"), "{reason}");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_whose_attestation_missed_its_deadline_is_not_verified_by_its_own_daemon() {
    let mut t = Timed::plain(0xA8);
    let node = Node::new().await;
    let mountpoint = node.tmp.path().join("mnt");
    let repo = mountpoint.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    t.mountpoint = Some(mountpoint);
    run_git(&repo, &["init", "--quiet"], None).await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.store.inner.set_offline(true);
    let (rev, _) = t.commit(&daemon, &repo, "signed offline").await;
    t.store.inner.set_offline(false);

    let verify = SpaceIpcRequest::VerifyCommit {
        ipc_version: IPC_VERSION_V1,
        rev,
    };
    let exec_env = SpaceIpcRequest::ExecEnv {
        ipc_version: IPC_VERSION_V1,
        workspace: t.ws.clone(),
        sign_program: "/opt/kleya/bin/kleya".into(),
        host_files: false,
    };
    for (past_expiry, verifies) in [(200, true), (301, false)] {
        t.server.set(T0 + 86_400 + past_expiry);
        // Samples the store's time without storing what waits in the journal.
        let env = ipc_request(daemon.control_socket(), &exec_env).await;
        assert!(matches!(env.unwrap(), SpaceIpcResponse::ExecEnv { .. }));
        let answer = ipc_request(daemon.control_socket(), &verify).await.unwrap();
        let is_expected = match &answer {
            SpaceIpcResponse::CommitVerified { .. } => verifies,
            SpaceIpcResponse::CommitNotVerified { .. } => !verifies,
            _ => false,
        };
        assert!(is_expected, "{past_expiry} s late: {answer:?}");
    }
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

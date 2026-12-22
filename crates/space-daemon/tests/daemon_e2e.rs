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
    crypto::{
        derive_route_key, s3_keys, seal_attach_subkeys, seal_credentials, sign_snapshot_header,
        sign_space_grant, sign_space_manifest, sign_workspace_lease, AttachSubkeys,
        HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::InMemoryObjectStore,
    limits::IPC_VERSION_V1,
    merkle::{encode_snapshot, hash_directory, SnapshotBundle},
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse},
        AuthorIdentity, Blake3Digest, CommitVcs, ControlFrame, GrantRole, InodeEntry, InodePayload,
        IrohEndpointId, KeyStoreKind, LeaseMode, OpId, SliceKind, SpaceConfig, SpaceIpcErrorCode,
        SpaceIpcRequest, SpaceIpcResponse, SpaceName, VcsMode, WorkspaceName,
    },
    packlet::PackletBuilder,
    ports::{Clock, ObjectStore, PutCondition, SystemClock},
};
use space_daemon::{
    bus::KleyadSockets,
    ipc::ipc_request,
    records::{put_sealed, LEASE_AAD},
    run::{start, RunningDaemon},
    service::{DaemonOptions, DEFAULT_SIGN_PROGRAM},
    worker::execute_worker,
};
use space_nfs::{
    rpc::{read_rpc_record, write_rpc_record},
    xdr::{XdrReader, XdrWriter},
};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, net::TcpStream, process::Command};
use tokio_util::sync::CancellationToken;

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
        let identity = Arc::new(HostIdentity::generate_ephemeral().unwrap());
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
    config: SpaceConfig,
}

impl SpaceAuthority {
    fn new(name: &str, seed_byte: u8) -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&[seed_byte; 32]);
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
        };
        Self { root, keys, config }
    }

    fn build_attach_request(
        &self,
        enroll: &SpaceIpcResponse,
        mountpoint: Option<String>,
    ) -> SpaceIpcRequest {
        let SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key,
            mlkem768_encaps_key_b64,
        } = enroll
        else {
            panic!("expected EnrollInfo, got {enroll:?}");
        };
        let now = SystemClock.now_unix();
        let grant = sign_space_grant(
            &self.root,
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
            mountpoint,
            workspace: None,
            lease_mode: None,
        }
    }
}

fn short_tmp() -> TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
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
        sockets: KleyadSockets::in_run_dir(run_dir),
        object_store_override: Some(store),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        sign_program: DEFAULT_SIGN_PROGRAM.into(),
        allow_os_mount: false,
        clock: Arc::new(SystemClock),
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

async fn nfs_null_ping(port: u16) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut w = XdrWriter::new();
    w.write_u32(0x1234_5678); // xid
    w.write_u32(0); // CALL
    w.write_u32(2); // RPC version 2
    w.write_u32(100_003); // NFSv3 program
    w.write_u32(3); // version 3
    w.write_u32(0); // NULL procedure
    w.write_u32(0); // AUTH_NONE cred
    w.write_u32(0);
    w.write_u32(0); // AUTH_NONE verf
    w.write_u32(0);
    write_rpc_record(&mut stream, &w.into_bytes())
        .await
        .unwrap();
    let reply = read_rpc_record(&mut stream).await.unwrap().unwrap();
    let mut r = XdrReader::new(&reply);
    assert_eq!(r.read_u32().unwrap(), 0x1234_5678);
    assert_eq!(r.read_u32().unwrap(), 1); // REPLY
    assert_eq!(r.read_u32().unwrap(), 0); // MSG_ACCEPTED
    let _verf_flavor = r.read_u32().unwrap();
    let _verf_body = r.read_opaque(400).unwrap();
    assert_eq!(r.read_u32().unwrap(), 0); // SUCCESS
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_control_enroll_attach_updates_route_key() {
    let tmp = short_tmp();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let kleyad = TestKleyad::start(run_dir.clone()).await;
    let store = Arc::new(InMemoryObjectStore::new());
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
    let auth = SpaceAuthority::new("alpha", 0x11);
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
    assert!(daemon.daemon().nfs_port().await.is_some());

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

    // Host X serves Space A (alpha) and Space B (beta).
    let alpha = spawn_daemon(
        "alpha",
        &kleyad_x.run_dir,
        &tmp_x.path().join("state-a"),
        Arc::new(InMemoryObjectStore::new()),
    );
    let beta = spawn_daemon(
        "beta",
        &kleyad_x.run_dir,
        &tmp_x.path().join("state-b"),
        Arc::new(InMemoryObjectStore::new()),
    );
    // Host Y runs beta (Space B) and rogue (Space C).
    let gamma = spawn_daemon(
        "beta",
        &kleyad_y.run_dir,
        &tmp_y.path().join("state-g"),
        Arc::new(InMemoryObjectStore::new()),
    );
    let rogue = spawn_daemon(
        "rogue",
        &kleyad_y.run_dir,
        &tmp_y.path().join("state-r"),
        Arc::new(InMemoryObjectStore::new()),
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

    // Publish a chunk and sealed snapshot on Host X's beta daemon.
    let chunk_bytes = b"verified peer chunk payload ".repeat(1_024);
    let snap_bytes = b"sealed snapshot object payload ".repeat(4_096);
    let chunk_digest = beta.daemon().publish_chunk(&chunk_bytes).unwrap();
    let snap_digest = beta.daemon().publish_snapshot(snap_bytes.clone()).unwrap();
    let missing_digest = Blake3Digest::hash(b"not-present");

    // Host Y's gamma connects to Host X on Space B's route key, runs ML-KEM-768 + channel_binding,
    // fetches the chunk and snapshot, and broadcasts an op_heads control frame.
    let peer = gamma
        .daemon()
        .connect_peer(kleyad_x.endpoint_id, None, kleyad_x.direct_addrs.clone())
        .await
        .unwrap();
    let fetched = peer
        .fetch_chunks(&[chunk_digest, missing_digest])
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
        async move { b.content().op_heads().contains(&op) }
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

    let store = Arc::new(InMemoryObjectStore::new());
    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, store);
    let auth = SpaceAuthority::new("alpha", 0x31);

    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() }
    })
    .await;
    attach_via_ipc(&daemon, &auth, None).await;
    // Wait for the post-AttachGrant re-registration to settle before simulating restart.
    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon.daemon());
        async move { d.mesh().is_registered() && d.mesh().registration_count() >= 2 }
    })
    .await;

    let nfs_port = daemon.daemon().nfs_port().await.unwrap();
    nfs_null_ping(nfs_port).await;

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
    nfs_null_ping(nfs_port).await;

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
    nfs_null_ping(nfs_port).await;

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
    let store = Arc::new(InMemoryObjectStore::new());
    let daemon = spawn_daemon("alpha", &run_dir, &state_dir, Arc::clone(&store));
    let auth = SpaceAuthority::new("alpha", 0x41);
    attach_via_ipc(&daemon, &auth, Some(mount_dir.display().to_string())).await;

    let ws = WorkspaceName::new("agent-1").unwrap();
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws.clone(),
                mode: LeaseMode::Strict,
                takeover: false,
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );

    // Install root-signed session credentials including blocked names.
    let now = SystemClock.now_unix();
    let packet_json = serde_json::json!({
        "generation": "gen-1",
        "expires": now + 1_800,
        "git": true,
        "values": {
            "GH_TOKEN": "ghp_example_secret_token",
            "LD_PRELOAD": "/tmp/evil.so",
            "PATH": "/tmp/hijack"
        }
    });
    let sealed_creds = seal_credentials(
        &auth.keys,
        &auth.root,
        auth.config.space_id,
        1,
        now + 1_800,
        &serde_json::to_vec(&packet_json).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ipc_request(
            daemon.control_socket(),
            &SpaceIpcRequest::InstallCreds {
                ipc_version: IPC_VERSION_V1,
                sealed: sealed_creds.clone(),
                persist_s3: true,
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
        .is_some());

    // ExecEnv injects allowed creds, author identity, and Git SSH signing config.
    let env_resp = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
        },
    )
    .await
    .unwrap();
    let SpaceIpcResponse::ExecEnv { env } = env_resp else {
        panic!("expected ExecEnv, got {env_resp:?}");
    };
    assert_eq!(
        env.get("GH_TOKEN").map(String::as_str),
        Some("ghp_example_secret_token")
    );
    assert!(!env.contains_key("LD_PRELOAD"));
    assert!(!env.contains_key("PATH"));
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
    let SpaceIpcResponse::ExecEnv { env: after_revoke } = ipc_request(
        daemon.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws.clone(),
        },
    )
    .await
    .unwrap() else {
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
        &SystemClock,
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
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
    );
    daemon.wait().await.unwrap();
    kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_init_and_gc_mark_and_sweep() {
    let auth = SpaceAuthority::new("alpha", 0x51);
    let store = Arc::new(InMemoryObjectStore::new());
    let now = SystemClock.now_unix();
    let subkeys = AttachSubkeys {
        domain_keys: auth.keys.clone(),
        root_public_key: auth.root.public_key().clone(),
        s3_credentials: None,
    };

    // Init publishes manifest.sealed once and rejects duplicates via If-None-Match: "*".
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
            &SystemClock
        )
        .await
        .unwrap(),
        WorkerResponse::Ok
    );
    assert!(execute_worker(
        init_req,
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        &SystemClock
    )
    .await
    .is_err());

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
    let live_header = sign_snapshot_header(
        &auth.root,
        auth.config.space_id,
        SliceKind::LeasedWorkspace,
        Some(ws.clone()),
        1,
        1,
        None,
        root_tree,
        now,
        author_ep,
        None,
    )
    .unwrap();
    let mut dirs = BTreeMap::new();
    dirs.insert(root_tree, root_entries);
    let live_snap_bytes = encode_snapshot(
        &auth.keys,
        &SnapshotBundle {
            header: live_header,
            directories: dirs,
            manifests: BTreeMap::new(),
        },
    )
    .unwrap();
    let live_snap_digest = Blake3Digest::hash(&live_snap_bytes);
    store
        .put(
            &s3_keys::snapshot(&live_snap_digest),
            live_snap_bytes,
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();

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

    // Dry-run GC reports dead snapshot + dead packlet without deleting.
    let dry = execute_worker(
        WorkerRequest::Gc {
            config: Box::new(auth.config.clone()),
            subkeys: Box::new(subkeys.clone()),
            dry_run: true,
            lock: None,
        },
        Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        &SystemClock,
    )
    .await
    .unwrap();
    assert_eq!(
        dry,
        WorkerResponse::GcReport {
            dry_run: true,
            unreferenced_snapshots: vec![dead_snap_digest],
            unreferenced_packlets: vec![dead_packlet.packlet_blake3],
            deleted: 0,
        }
    );

    // Live GC with writer lock authority deletes exactly the 2 unreferenced objects and releases git_lock.
    let ml_seed = [0x61u8; 32];
    let ed_seed = [0x62u8; 32];
    let worker_kp = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
    let worker_grant = sign_space_grant(
        &auth.root,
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
        &SystemClock,
    )
    .await
    .unwrap();
    assert_eq!(
        live,
        WorkerResponse::GcReport {
            dry_run: false,
            unreferenced_snapshots: vec![dead_snap_digest],
            unreferenced_packlets: vec![dead_packlet.packlet_blake3],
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
    assert!(store.get(s3_keys::git_lock()).await.unwrap().is_none());
}

#[derive(Default)]
struct ManualClock(std::sync::atomic::AtomicU64);

impl ManualClock {
    fn new(now: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(now))
    }

    fn set(&self, now: u64) {
        self.0.store(now, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

struct OrderedObjectStore {
    inner: InMemoryObjectStore,
    puts: std::sync::Mutex<Vec<String>>,
}

impl OrderedObjectStore {
    fn new() -> Self {
        Self {
            inner: InMemoryObjectStore::new(),
            puts: std::sync::Mutex::new(Vec::new()),
        }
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
        self.inner.get(key).await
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
        self.inner.put(key, bytes, condition).await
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
    let opts = DaemonOptions {
        space: SpaceName::new(space).unwrap(),
        run_dir: run_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        sockets: KleyadSockets::in_run_dir(run_dir),
        object_store_override: Some(store),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        sign_program: DEFAULT_SIGN_PROGRAM.into(),
        allow_os_mount: false,
        clock,
    };
    start(opts, CancellationToken::new()).unwrap()
}

fn build_custom_attach_request(
    auth: &SpaceAuthority,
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
    } = enroll
    else {
        panic!("expected EnrollInfo, got {enroll:?}");
    };
    let grant = sign_space_grant(
        &auth.root,
        *endpoint_id,
        member_public_key.clone(),
        role,
        workspaces,
        issued_at,
        expires_at,
    )
    .unwrap();
    let subkeys = AttachSubkeys {
        domain_keys: auth.keys.clone(),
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

    let store = Arc::new(OrderedObjectStore::new());
    let auth = SpaceAuthority::new("alpha", 0x71);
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
                mode: LeaseMode::Optimistic,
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
        .create(
            ws_ino,
            "large.bin",
            CreateHow3::Unchecked(default_sattr),
            0,
            0,
        )
        .await
        .unwrap();
    vfs_a.write(big_file.ino, 0, &big_payload).await.unwrap();

    let note_file = vfs_a
        .create(
            ws_ino,
            "note.txt",
            CreateHow3::Unchecked(default_sattr),
            0,
            0,
        )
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
            0,
            0,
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
                mode: LeaseMode::Optimistic,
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
                mode: LeaseMode::Optimistic,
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
            0,
            0,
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
                mode: LeaseMode::Optimistic,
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
            0,
            0,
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
            0,
            0,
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
            code: SpaceIpcErrorCode::NotFound,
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

    let clock = Arc::new(ManualClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new());
    let auth = SpaceAuthority::new("alpha", 0x81);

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
    let _reader_client = daemon_b
        .daemon()
        .connect_peer(kleyad_a.endpoint_id, None, kleyad_a.direct_addrs.clone())
        .await
        .unwrap();
    let _ = daemon_b
        .daemon()
        .mesh()
        .announce(&ControlFrame::RevokeCredentials { generation: 99 })
        .await;
    // Wait for Host A to reject and evict Reader B's inbound control stream!
    wait_until(Duration::from_secs(5), || {
        let d = Arc::clone(daemon_a.daemon());
        async move { d.mesh().authenticated_inbound_count() == 0 }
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
    let got_chunks = writer_client.fetch_chunks(&[chunk_digest]).await.unwrap();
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
                mode: LeaseMode::Strict,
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
    assert!(writer_client.fetch_chunks(&[chunk_digest]).await.is_err());

    // Operational IPC on Host A triggers deterministic grant expiry eviction & subkey/commit-key zeroization.
    let expired_env = ipc_request(
        daemon_a.control_socket(),
        &SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: ws,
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
    let store = Arc::new(InMemoryObjectStore::new());
    let auth = SpaceAuthority::new("alpha", 0x91);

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
        sockets: KleyadSockets::in_run_dir(&run_dir),
        object_store_override: Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
        cache_max_bytes_override: Some(8 * 1024 * 1024),
        sign_program: DEFAULT_SIGN_PROGRAM.into(),
        allow_os_mount: false,
        clock: Arc::new(SystemClock),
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
            },
        )
        .await
        .unwrap(),
        SpaceIpcResponse::Ok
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
        &SystemClock,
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

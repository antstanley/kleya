#![allow(missing_docs, clippy::unwrap_used, clippy::too_many_lines)]

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, Error, IpcVersion, PluginName,
    Result,
};
use kleya_daemon::{
    core_session::{CoreCall, DaemonCoreHandler},
    push::PushSource,
    serve::{run_daemon, ServeOptions},
    supervision::{CapabilitySupervisor, UnitController},
    update::{CoreUpdater, Seat},
    LOCAL_REVISION,
};
use kleya_ipc::{
    claim_stream, BusClient, BusClientKind, BusErrorCode, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreErrorCode, CoreFrame, HostBinding,
    HostBindingState, NodeKind, PrivateUnixListener, RemoteCoreOptions, RestartMode,
    StreamDirection, KLEYAD_SOCKET_NAME,
};
use kleya_net::{
    enroll_helper::{ControllerSealer, ProcessEnrollOpener, SealContext},
    handshake::{
        controller_handshake, node_handshake, AdmissionPurpose, ControllerAdmission, CoreControl,
    },
    identity::{load_host_binding, random_32, save_host_binding, HostIdentity},
    leaving::Commitments,
    records::TrustRecords,
    revision,
    router::{BusRouter, BusServer, RemoteCoreAnswer},
    transport::{
        bind_endpoint, build_endpoint_addr, close_endpoint, dial_alpn, raise_receive_limits,
        CLOSE_DRAIN_TIMEOUT,
    },
    Connection, EndpointId,
};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[path = "core_loopback/leaving_clients.rs"]
mod leaving_clients;
#[path = "core_loopback/many_nodes.rs"]
mod many_nodes;
#[path = "core_loopback/receive_limits.rs"]
mod receive_limits;
#[path = "core_loopback/replaced_pairing.rs"]
mod replaced_pairing;
#[path = "core_loopback/revocation.rs"]
mod revocation;

struct FixedSealer;

#[async_trait]
impl ControllerSealer for FixedSealer {
    async fn seal(&self, _ctx: &SealContext<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
        Ok(secret.to_vec())
    }
}

struct NoopUnits;

#[async_trait]
impl UnitController for NoopUnits {
    async fn restart(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        Ok(())
    }
    async fn is_running(&self, _cap: &CapabilityName, _inst: &str) -> Result<bool> {
        Ok(true)
    }
    async fn enable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        Ok(())
    }
    async fn disable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn end_to_end_pqc_enroll_helper_remote_core_request_park_install_and_revoke() -> Result<()> {
    let tmp = tempfile::tempdir_in("/tmp")?;
    let ctrl_state = tmp.path().join("ctrl-state");
    let node_state = tmp.path().join("node-state");
    let ctrl_run = tmp.path().join("ctrl-run");
    let node_run = tmp.path().join("node-run");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o755))?;
    kleya_net::storage::private_dir(&ctrl_state)?;
    kleya_net::storage::private_dir(&node_state)?;

    // Real mock `enroll-provider/v1` executable echoing `envelope_b64` back as `secret_b64`
    let helper = bin_dir.join("kleya-enroll-mock");
    std::fs::write(
        &helper,
        "#!/bin/sh\n\
         read line\n\
         env_b64=$(printf '%s' \"$line\" | sed -n 's/.*\"envelope_b64\":\"\\([^\"]*\\)\".*/\\1/p')\n\
         printf '{\"kind\":\"secret\",\"secret_b64\":\"%s\"}\\n' \"$env_b64\"\n",
    )?;
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))?;

    let ctrl_id = Arc::new(HostIdentity::load_or_create(&ctrl_state, true)?);
    let node_id = Arc::new(HostIdentity::load_or_create(&node_state, true)?);

    let ctrl_ep = bind_endpoint(
        ctrl_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await?;
    let node_ep = bind_endpoint(
        node_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await?;

    let ctrl_addrs: Vec<String> = ctrl_ep
        .bound_sockets()
        .into_iter()
        .filter(SocketAddr::is_ipv4)
        .map(|s| format!("127.0.0.1:{}", s.port()))
        .collect();
    let node_addrs: Vec<String> = node_ep
        .bound_sockets()
        .into_iter()
        .filter(SocketAddr::is_ipv4)
        .map(|s| format!("127.0.0.1:{}", s.port()))
        .collect();

    let ctrl_router = Arc::new(BusRouter::new(
        ctrl_ep.clone(),
        Arc::clone(&ctrl_id),
        LOCAL_REVISION.to_owned(),
    ));
    ctrl_router.set_peer_addr_hints(node_id.iroh_id(), None, node_addrs.clone());

    let node_router = Arc::new(BusRouter::new(
        node_ep.clone(),
        Arc::clone(&node_id),
        LOCAL_REVISION.to_owned(),
    ));

    let nonce = Blake3Digest::from_bytes(&random_32()?);
    let pending_binding = HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("mock")?,
        scope: "test".into(),
        host_id: "box-1".into(),
        nonce,
        delivery_key: Some("mock-key-1".into()),
        controller: ctrl_id.endpoint_id(),
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        enrollment: Enrollment::Secret,
        state: HostBindingState::Pending,
        revoke_acknowledged: false,
    };
    let node_bpath = node_state.join("binding.json");
    save_host_binding(&pending_binding, &node_bpath)?;

    let mut node_handler = DaemonCoreHandler::new(node_state.clone());
    node_handler.bin_dir = Some(bin_dir.clone());
    node_handler.opener = Some(Arc::new(ProcessEnrollOpener::new(
        bin_dir.clone(),
        PluginName::new("mock")?,
    )));
    node_handler.supervisor = Some(Arc::new(CapabilitySupervisor::new(
        bin_dir.clone(),
        Arc::new(NoopUnits),
    )));
    let node_handler = Arc::new(node_handler);

    let ctrl_handler = Arc::new(DaemonCoreHandler::new(ctrl_state.clone()));

    let node_server = BusServer::bind(
        &node_run,
        Arc::clone(&node_router),
        Some(node_handler.clone()),
    )?;
    let node_sock = node_server.control_socket_path();
    let node_streams = node_server.streams_socket_path();

    let ctrl_server = BusServer::bind(
        &ctrl_run,
        Arc::clone(&ctrl_router),
        Some(ctrl_handler.clone()),
    )?;
    let ctrl_sock = ctrl_server.control_socket_path();
    let ctrl_streams = ctrl_server.streams_socket_path();

    let cancel = CancellationToken::new();
    let node_srv_task = tokio::spawn(node_server.run(cancel.clone()));
    let ctrl_srv_task = tokio::spawn(ctrl_server.run(cancel.clone()));

    // Register a mock `nodes` capability on the Node (`paired-controller-only`) + control socket
    let cap_ctrl_sock = node_run.join("nodes-default.sock");
    let cap_ctrl_listener = PrivateUnixListener::bind(cap_ctrl_sock.clone())?;
    let cap_ctrl_task = tokio::spawn(async move {
        let mut s = cap_ctrl_listener.accept().await;
        let len = s.read_u32().await? as usize;
        let mut buf = vec![0u8; len];
        s.read_exact(&mut buf).await?;
        let mut reply = b"OK:".to_vec();
        reply.extend_from_slice(&buf);
        s.write_all(&u32::try_from(reply.len()).unwrap().to_be_bytes())
            .await?;
        s.write_all(&reply).await?;
        s.flush().await?;
        Ok::<_, Error>(())
    });

    let cap_hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: LOCAL_REVISION.to_owned(),
    };
    let mut noded = BusClient::connect(&node_sock, &cap_hello).await?;
    assert_eq!(
        noded
            .request(&BusRequest::RegisterCapability {
                descriptor: CapabilityDescriptor {
                    capability: CapabilityName::new("nodes")?,
                    instance: "default".into(),
                    alpn: AlpnName::node_v1(),
                    route_key: None,
                    auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
                    control_socket: cap_ctrl_sock.to_string_lossy().into_owned(),
                    revision: LOCAL_REVISION.to_owned(),
                    ipc_version: IpcVersion::V1,
                },
            })
            .await?,
        BusResponse::Ok
    );

    // 1. Node dials Controller first -> admitted into Held queue (`Held` + `Places` fairness)!
    let ctrl_addr = build_endpoint_addr(&ctrl_id.endpoint_id(), None, &ctrl_addrs)?;
    let node_outbound_conn = dial_alpn(&node_ep, ctrl_addr, &AlpnName::core_v1()).await?;
    let node_handler_ref = Arc::clone(&node_handler);
    let node_router_ref = Arc::clone(&node_router);
    let mut node_b_copy = pending_binding.clone();
    let node_bpath_copy = node_bpath.clone();
    let node_session_task = tokio::spawn(async move {
        node_handler_ref
            .run_node_core_session(
                &node_outbound_conn,
                &node_router_ref,
                &mut node_b_copy,
                &node_bpath_copy,
                "boot-held",
            )
            .await
    });

    // Wait briefly so the incoming connection lands in `ctrl_handler`'s Held queue
    for _ in 0..40 {
        if ctrl_handler.held_dial_count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(ctrl_handler.held_dial_count(), 1);

    // Controller greets the held dial, executes secret enrollment via `ProcessEnrollOpener`,
    // lists capabilities, and parks the authenticated `kleya/core/1` session!
    let mut enroll = CoreCall::new(pending_binding, CoreFrame::ListCapabilities);
    enroll.sealer = Some(&FixedSealer);
    let listed = ctrl_handler
        .execute_remote_core_frame(enroll, Arc::clone(&ctrl_router))
        .await
        .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;
    let paired_binding = listed.binding;
    assert_eq!(paired_binding.state, HostBindingState::Paired);
    assert_eq!(listed.node_revision, LOCAL_REVISION);
    let CoreFrame::Capabilities { capabilities } = listed.frame else {
        unreachable!("unexpected answer {:?}", listed.frame);
    };
    assert_eq!(capabilities.len(), 1);
    assert_eq!(ctrl_handler.parked_session_count().await, 1);

    // 2. Now invoke `BusRequest::RemoteCoreRequest` over `kleyad.sock` as a real CLI client!
    // It probes the parked session (`Park` -> `Parked` <= 3s) and forwards `CapabilityControl` opaquely!
    let cli_hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Cli,
        revision: LOCAL_REVISION.to_owned(),
    };
    let mut cli = BusClient::connect(&ctrl_sock, &cli_hello).await?;
    let cap_reply = cli
        .request(&BusRequest::RemoteCoreRequest {
            binding: Box::new(paired_binding.clone()),
            frame: CoreFrame::CapabilityControl {
                capability: CapabilityName::new("nodes")?,
                instance: "default".into(),
                payload_b64: STANDARD.encode(b"opaque-grant-bytes"),
            },
            options: Box::default(),
        })
        .await?;
    match cap_reply {
        BusResponse::RemoteCoreReply {
            frame: CoreFrame::CapabilityControlReply { payload_b64 },
            ..
        } => {
            assert_eq!(
                STANDARD.decode(payload_b64).unwrap(),
                b"OK:opaque-grant-bytes"
            );
        }
        other => panic!("unexpected RemoteCoreReply: {other:?}"),
    }

    // 3. Push a capability binary (`StageOnly`) over `CoreFrame::InstallCapability` uni stream!
    let staged_bytes = b"#!/bin/sh\necho spaced-v2\n";
    let staged_digest = Blake3Digest::from_bytes(blake3::hash(staged_bytes).as_bytes());
    let staged_source = tmp.path().join("spaced-v2");
    std::fs::write(&staged_source, staged_bytes)?;
    let install = CoreFrame::InstallCapability {
        capability: CapabilityName::new("spaces")?,
        size: staged_bytes.len() as u64,
        blake3: staged_digest,
        revision: "rev-spaced-2".into(),
        restart_mode: RestartMode::StageOnly,
    };
    let mut push = CoreCall::new(paired_binding.clone(), install);
    push.binary = Some(PushSource::open(&staged_source)?);
    let installed = ctrl_handler
        .execute_remote_core_frame(push, Arc::clone(&ctrl_router))
        .await
        .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;
    assert_eq!(installed.frame, CoreFrame::Ok);
    // A session that carried a binary is not used again. The Node is reached at its own address.
    assert_eq!(ctrl_handler.parked_session_count().await, 0);
    assert_eq!(std::fs::read(bin_dir.join("kleya-spaced"))?, staged_bytes);

    // The next request opens a new session, which keeps the controller paired on the Node.
    let options = RemoteCoreOptions {
        direct_addrs: node_addrs.clone(),
        ..RemoteCoreOptions::default()
    };
    let parked = cli
        .request(&BusRequest::RemoteCoreRequest {
            binding: Box::new(paired_binding.clone()),
            frame: CoreFrame::Park,
            options: Box::new(options),
        })
        .await?;
    assert!(matches!(
        parked,
        BusResponse::RemoteCoreReply {
            frame: CoreFrame::Parked,
            ..
        }
    ));
    assert_eq!(ctrl_handler.parked_session_count().await, 1);

    // 4. Open an active `kleya/node/1` session (`paired-controller-only`) and verify streaming!
    let mut ctrl_cap = BusClient::connect(&ctrl_sock, &cap_hello).await?;
    let BusResponse::SessionOpened {
        session_id,
        channel_binding: controller_cb,
        ..
    } = ctrl_cap
        .request(&BusRequest::DialPeer {
            peer: node_id.endpoint_id(),
            alpn: AlpnName::node_v1(),
            route_key: None,
            relay_url: None,
            direct_addrs: node_addrs,
        })
        .await?
    else {
        panic!("expected SessionOpened on kleya/node/1");
    };

    let BusResponse::SessionOpened {
        channel_binding: node_cb,
        verified_peer_pqc,
        ..
    } = tokio::time::timeout(Duration::from_secs(5), noded.recv())
        .await
        .unwrap()?
    else {
        panic!("expected noded SessionOpened");
    };
    assert_eq!(controller_cb, node_cb);
    // A binding holds no digest of the controller.
    assert_eq!(verified_peer_pqc, None);
    assert_eq!(node_router.active_session_count(), 1);

    let BusResponse::StreamReady {
        claim_token: c_tok, ..
    } = ctrl_cap
        .request(&BusRequest::OpenStream {
            session_id,
            direction: StreamDirection::Bi,
            role: None,
        })
        .await?
    else {
        panic!("expected StreamReady on controller");
    };
    let mut c_stream = claim_stream(&ctrl_streams, &c_tok).await?;
    c_stream.write_all(b"node-exec-payload").await?;
    c_stream.shutdown().await?;

    let BusResponse::StreamReady {
        claim_token: n_tok, ..
    } = tokio::time::timeout(Duration::from_secs(5), noded.recv())
        .await
        .unwrap()?
    else {
        panic!("expected StreamReady on noded");
    };
    let mut n_stream = claim_stream(&node_streams, &n_tok).await?;
    let mut buf = Vec::new();
    n_stream.read_to_end(&mut buf).await?;
    assert_eq!(buf, b"node-exec-payload");

    // 5. `RevokeHost` closes the capability session and the parked one. `CoreFrame::Revoke` then
    // persists the revocation on the Node, which closes all sessions with that controller.
    let revoked = cli
        .request(&BusRequest::RevokeHost {
            binding: Box::new(paired_binding.clone()),
        })
        .await?;
    let BusResponse::HostRevoked {
        binding: revoked_binding,
        closed_sessions,
    } = revoked
    else {
        panic!("unexpected answer to RevokeHost: {revoked:?}");
    };
    assert_eq!(revoked_binding.state, HostBindingState::Revoked);
    assert_eq!(closed_sessions, 2);
    assert_eq!(ctrl_router.active_session_count(), 0);
    assert_eq!(ctrl_handler.parked_session_count().await, 0);
    let revoke_reply = cli
        .request(&BusRequest::RemoteCoreRequest {
            binding: revoked_binding,
            frame: CoreFrame::Revoke,
            options: Box::default(),
        })
        .await?;
    assert!(matches!(
        revoke_reply,
        BusResponse::RemoteCoreReply {
            frame: CoreFrame::Ok,
            ..
        }
    ));
    assert_eq!(node_router.active_session_count(), 0);
    assert!(!node_router.is_controller(&ctrl_id.iroh_id()));
    let node_record = load_host_binding(&node_bpath)?.unwrap();
    assert_eq!(node_record.state, HostBindingState::Revoked);

    let _ = tokio::time::timeout(Duration::from_secs(5), node_session_task).await;
    let _ = cap_ctrl_task.await;
    cancel.cancel();
    let _ = node_srv_task.await;
    let _ = ctrl_srv_task.await;
    close_endpoint(&ctrl_ep).await;
    close_endpoint(&node_ep).await;
    Ok(())
}

#[tokio::test]
async fn workstation_daemon_exits_automatically_after_idle_window() -> Result<()> {
    let tmp = tempfile::tempdir_in("/tmp")?;
    let state_dir = tmp.path().join("ws-state");
    let run_dir = tmp.path().join("ws-run");
    let opts = ServeOptions {
        state_dir: Some(state_dir),
        run_dir: Some(run_dir.clone()),
        bin_dir: None,
        system_node: false,
        loopback_only: true,
        idle_timeout_override: Some(Duration::from_millis(120)),
        supervisor: None,
        restart_args: vec![],
    };
    let cancel = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(5), run_daemon(opts, cancel))
        .await
        .expect("workstation daemon should exit after idle timeout")?;
    assert!(!run_dir.join(KLEYAD_SOCKET_NAME).exists());
    Ok(())
}

const OLD_KLEYAD: &[u8] = b"#!/bin/sh\necho rev-old\n";
const NEW_KLEYAD: &[u8] = b"#!/bin/sh\necho rev-new\n";
const LAB_LIMIT: Duration = Duration::from_secs(20);

/// One paired controller and Node. The controller runs `rev-new` and the Node `rev-old`.
struct Lab {
    tmp: tempfile::TempDir,
    ctrl_id: Arc<HostIdentity>,
    node_id: Arc<HostIdentity>,
    binding: HostBinding,
    /// For the hosts that a test plays itself.
    records: TrustRecords,
}

impl Lab {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(bin.join("kleyad"), OLD_KLEYAD)?;
        std::fs::set_permissions(bin.join("kleyad"), std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(tmp.path().join("new-kleyad"), NEW_KLEYAD)?;
        for host in ["ctrl", "node"] {
            kleya_net::storage::private_dir(&tmp.path().join(host))?;
        }
        let ctrl_id = Arc::new(HostIdentity::generate_ephemeral()?);
        let node_id = Arc::new(HostIdentity::generate_ephemeral()?);
        let binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&random_32()?),
            delivery_key: None,
            controller: ctrl_id.endpoint_id(),
            node_endpoint: Some(node_id.endpoint_id()),
            node_pqc: Some(node_id.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&random_32()?)),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        };
        save_host_binding(&binding, &tmp.path().join("node/binding.json"))?;
        Ok(Self {
            tmp,
            ctrl_id,
            node_id,
            binding,
            records: TrustRecords::default(),
        })
    }

    fn bin(&self) -> PathBuf {
        self.tmp.path().join("bin")
    }

    fn node_binding_path(&self) -> PathBuf {
        self.tmp.path().join("node/binding.json")
    }

    fn new_kleyad(&self) -> PathBuf {
        self.tmp.path().join("new-kleyad")
    }

    /// Name, content and mode of every file beside the Node's `kleyad`.
    fn bin_listing(&self) -> Result<BTreeMap<String, (Vec<u8>, u32)>> {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(self.bin())? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let mode = entry.metadata()?.permissions().mode();
            files.insert(name, (std::fs::read(entry.path())?, mode));
        }
        Ok(files)
    }

    async fn controller(&self) -> Result<Daemon> {
        let handler = DaemonCoreHandler::new(self.tmp.path().join("ctrl"));
        Daemon::start(&self.ctrl_id, handler, "rev-new", self.tmp.path()).await
    }

    /// A Node of `revision` that starts now from the executable on disk.
    async fn node(&self, revision: &str) -> Result<Daemon> {
        let supervisor = CapabilitySupervisor::new(self.bin(), Arc::new(NoopUnits));
        self.node_with(revision, supervisor).await
    }

    async fn node_with(&self, revision: &str, supervisor: CapabilitySupervisor) -> Result<Daemon> {
        let mut handler = DaemonCoreHandler::new(self.tmp.path().join("node"));
        let seat = Arc::new(Seat::at(self.bin().join("kleyad"), revision));
        handler.updater = Some(Arc::new(CoreUpdater::new(seat, CancellationToken::new())));
        handler.supervisor = Some(Arc::new(supervisor));
        Daemon::start(&self.node_id, handler, revision, self.tmp.path()).await
    }

    fn admission<'a>(
        &'a self,
        binding: &'a mut HostBinding,
        path: &'a Path,
    ) -> ControllerAdmission<'a> {
        assert_eq!(binding.controller, self.ctrl_id.endpoint_id());
        ControllerAdmission {
            binding,
            record: self.records.at(path),
            purpose: AdmissionPurpose::Session,
            fingerprint: None,
            sealer: None,
            local_revision: "rev-new",
            allow_revision_mismatch: true,
            commitments: Commitments::default(),
        }
    }
}

/// A running `kleyad` with its bus, on a loopback endpoint.
struct Daemon {
    router: Arc<BusRouter>,
    handler: Arc<DaemonCoreHandler>,
    addrs: Vec<String>,
    socket: PathBuf,
    cancel: CancellationToken,
    serving: tokio::task::JoinHandle<Result<()>>,
}

impl Daemon {
    async fn start(
        id: &Arc<HostIdentity>,
        mut handler: DaemonCoreHandler,
        revision: &str,
        dir: &Path,
    ) -> Result<Self> {
        handler.revision = revision.to_owned();
        handler.allow_revision_mismatch = false;
        let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
        let endpoint = bind_endpoint(id.transport.clone(), alpns, true).await?;
        let addrs = loopback_addrs(&endpoint.bound_sockets());
        let router = Arc::new(BusRouter::new(endpoint, Arc::clone(id), revision.into()));
        let handler = Arc::new(handler);
        let run = tempfile::tempdir_in(dir)?.keep().join("run");
        let server = BusServer::bind(&run, Arc::clone(&router), Some(handler.clone()))?;
        let socket = server.control_socket_path();
        let cancel = CancellationToken::new();
        let serving = tokio::spawn(server.run(cancel.clone()));
        Ok(Self {
            router,
            handler,
            addrs,
            socket,
            cancel,
            serving,
        })
    }

    fn updater(&self) -> &CoreUpdater {
        self.handler.updater.as_deref().unwrap()
    }

    /// Send one request as `kleya` does, over the bus.
    async fn ask(
        &self,
        node: Option<&Daemon>,
        binding: &HostBinding,
        frame: CoreFrame,
        mut options: RemoteCoreOptions,
    ) -> std::result::Result<RemoteCoreAnswer, (BusErrorCode, String)> {
        if let Some(node) = node {
            options.direct_addrs.clone_from(&node.addrs);
        }
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Cli,
            revision: LOCAL_REVISION.to_owned(),
        };
        let mut client = BusClient::connect(&self.socket, &hello).await.unwrap();
        let request = BusRequest::RemoteCoreRequest {
            binding: Box::new(binding.clone()),
            frame,
            options: Box::new(options),
        };
        match client.request(&request).await.unwrap() {
            BusResponse::RemoteCoreReply {
                frame,
                node_revision,
                binding: Some(binding),
            } => Ok(RemoteCoreAnswer {
                binding: *binding,
                frame,
                node_revision,
            }),
            BusResponse::Error { code, reason } => Err((code, reason)),
            other => unreachable!("unexpected answer {other:?}"),
        }
    }

    /// Dial `peer` and serve it as this Node's controller, as the outbound loop does.
    async fn dial_controller(
        &self,
        peer: EndpointId,
        addrs: &[String],
        state: &Path,
    ) -> Result<()> {
        let peer = kleya_core::IrohEndpointId::from_bytes(peer.as_bytes());
        let addr = build_endpoint_addr(&peer, None, addrs)?;
        let conn = dial_alpn(self.router.endpoint(), addr, &AlpnName::core_v1()).await?;
        let mut binding = load_host_binding(state)?.unwrap();
        self.handler
            .run_node_core_session(&conn, &self.router, &mut binding, state, "boot")
            .await
    }

    async fn stop(self) {
        self.cancel.cancel();
        let _ = self.serving.await;
        close_endpoint(self.router.endpoint()).await;
    }
}

fn loopback_addrs(sockets: &[SocketAddr]) -> Vec<String> {
    let ipv4 = sockets.iter().filter(|s| s.is_ipv4());
    ipv4.map(|s| format!("127.0.0.1:{}", s.port())).collect()
}

fn admit_mismatch() -> RemoteCoreOptions {
    RemoteCoreOptions {
        allow_revision_mismatch: true,
        ..RemoteCoreOptions::default()
    }
}

fn install_core(body: &[u8], revision: &str) -> CoreFrame {
    CoreFrame::InstallCore {
        size: body.len() as u64,
        blake3: Blake3Digest::from_bytes(blake3::hash(body).as_bytes()),
        revision: revision.into(),
    }
}

fn pushing(path: &Path) -> RemoteCoreOptions {
    RemoteCoreOptions {
        install_binary_path: Some(path.display().to_string()),
        ..admit_mismatch()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_revision_answers_only_the_frames_of_an_update() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;

    let refused = ctrl
        .ask(
            Some(&node),
            &lab.binding,
            CoreFrame::ListCapabilities,
            RemoteCoreOptions::default(),
        )
        .await;
    let (code, reason) = refused.unwrap_err();
    assert_eq!(code, BusErrorCode::RevisionMismatch);
    for part in ["rev-old", "rev-new", "kleya node update box-1"] {
        assert!(reason.contains(part), "{reason}");
    }
    let parked = ctrl
        .ask(Some(&node), &lab.binding, CoreFrame::Park, admit_mismatch())
        .await
        .unwrap();
    assert_eq!(parked.frame, CoreFrame::Parked);
    assert_eq!(parked.node_revision, "rev-old");
    assert_eq!(ctrl.handler.parked_session_count().await, 0);
    let denied = ctrl
        .ask(
            Some(&node),
            &lab.binding,
            CoreFrame::ListCapabilities,
            admit_mismatch(),
        )
        .await;
    assert_eq!(denied.unwrap_err().0, BusErrorCode::Invalid);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_does_not_run_gives_no_answer() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let direct_addrs = node.addrs.clone();
    let park = || {
        let options = RemoteCoreOptions {
            direct_addrs: direct_addrs.clone(),
            ..RemoteCoreOptions::default()
        };
        ctrl.ask(None, &lab.binding, CoreFrame::Park, options)
    };
    park().await.unwrap();
    node.stop().await;
    let answer = tokio::time::timeout(Duration::from_secs(40), park()).await;
    let (code, reason) = answer.unwrap().unwrap_err();
    assert_eq!(code, BusErrorCode::NoAnswer, "{reason}");
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_core_replaces_kleyad_and_the_next_process_confirms_it() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;
    let installed = ctrl
        .ask(
            Some(&node),
            &lab.binding,
            install_core(NEW_KLEYAD, "rev-new"),
            pushing(&lab.new_kleyad()),
        )
        .await
        .unwrap();
    assert_eq!(installed.frame, CoreFrame::Ok);
    assert!(node.updater().update_ready());
    assert_eq!(lab.bin_listing()?.len(), 3);

    // The process that installed the update starts no further session, so it cannot confirm.
    let again = ctrl
        .ask(Some(&node), &lab.binding, CoreFrame::Park, admit_mismatch())
        .await;
    assert_eq!(again.unwrap_err().0, BusErrorCode::NoAnswer);
    let state = lab.node_binding_path();
    let dialed = node.dial_controller(lab.ctrl_id.iroh_id(), &ctrl.addrs, &state);
    let error = dialed.await.unwrap_err().to_string();
    assert!(error.contains("restarting into an update"), "{error}");
    assert!(node.updater().seat().pending().exists());
    node.stop().await;

    let restarted = lab.node("rev-new").await?;
    assert!(restarted.updater().seat().on_probation());
    let back = ctrl
        .ask(
            Some(&restarted),
            &lab.binding,
            CoreFrame::Park,
            admit_mismatch(),
        )
        .await
        .unwrap();
    assert_eq!(back.node_revision, "rev-new");
    assert!(!restarted.updater().seat().on_probation());
    let files = lab.bin_listing()?;
    assert_eq!(files["kleyad"].0, NEW_KLEYAD);
    assert_eq!(files["kleyad.previous"].0, OLD_KLEYAD);
    assert_eq!(files.len(), 2);
    // Equal revisions are parked, whether or not the request admitted another one.
    assert_eq!(ctrl.handler.parked_session_count().await, 1);
    restarted.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// What the controller does after it has sent the whole binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    ReadsAndCloses,
    DisconnectsUnread,
    NeverCloses,
}

/// Which host dials the connection of an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialer {
    Controller,
    Node,
}

/// Install an update over a connection that `dialer` opened, end it as `ending` says, and return
/// whether the controller got its answer. Panics if the Node does not restart in time.
async fn update_and_restart(dialer: Dialer, ending: Ending) -> Result<bool> {
    let lab = Lab::new()?;
    let node = lab.node("rev-old").await?;
    let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
    let endpoint = bind_endpoint(lab.ctrl_id.transport.clone(), alpns, true).await?;
    let ctrl_addrs = loopback_addrs(&endpoint.bound_sockets());

    let state = lab.node_binding_path();
    let exchange = async {
        let conn = match dialer {
            Dialer::Controller => {
                let addr = build_endpoint_addr(&lab.node_id.endpoint_id(), None, &node.addrs)?;
                dial_alpn(&endpoint, addr, &AlpnName::core_v1()).await?
            }
            Dialer::Node => endpoint.accept().await.unwrap().await.unwrap(),
        };
        let mut binding = lab.binding.clone();
        let path = lab.tmp.path().join("ctrl/binding.json");
        let mut admission = lab.admission(&mut binding, &path);
        let session = controller_handshake(&conn, &mut admission).await?;
        let mut control = session.unwrap().control;
        control.send(&install_core(NEW_KLEYAD, "rev-new")).await?;
        let mut body = conn.open_uni().await.unwrap();
        body.write_all(NEW_KLEYAD).await.unwrap();
        body.finish().unwrap();
        let mut answered = false;
        if ending == Ending::DisconnectsUnread {
            while !node.updater().update_ready() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        } else {
            answered = control.receive().await? == CoreFrame::Ok;
        }
        assert!(node.updater().update_ready());
        if ending != Ending::NeverCloses {
            conn.close(0u32.into(), b"done");
        }
        // That it waits for at most `CLOSE_DRAIN_TIMEOUT` is tested in `update.rs` with a paused
        // clock. Here many updates flush files on the threads of one runtime, which a slow disk
        // holds up.
        tokio::time::timeout(LAB_LIMIT, node.updater().restarting())
            .await
            .unwrap();
        Ok::<_, Error>(answered)
    };
    let served = async {
        if dialer == Dialer::Node {
            let peer = lab.ctrl_id.iroh_id();
            let _ = node.dial_controller(peer, &ctrl_addrs, &state).await;
        }
        std::future::pending::<()>().await;
    };
    let answered = tokio::select! {
        done = exchange => done?,
        () = served => false,
    };
    assert_eq!(lab.bin_listing()?["kleyad"].0, NEW_KLEYAD);
    assert!(node.updater().seat().pending().exists());
    node.stop().await;
    close_endpoint(&endpoint).await;
    Ok(answered)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_restart_follows_however_the_session_ends() -> Result<()> {
    const RUNS: usize = 20;
    for dialer in [Dialer::Controller, Dialer::Node] {
        for ending in [
            Ending::ReadsAndCloses,
            Ending::DisconnectsUnread,
            Ending::NeverCloses,
        ] {
            let mut runs = tokio::task::JoinSet::new();
            for _ in 0..RUNS {
                runs.spawn(update_and_restart(dialer, ending));
            }
            let mut answered = 0;
            while let Some(run) = runs.join_next().await {
                answered += usize::from(run.unwrap()?);
            }
            let expected = if ending == Ending::DisconnectsUnread {
                0
            } else {
                RUNS
            };
            assert_eq!(answered, expected, "{dialer:?} {ending:?}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_core_updates_give_their_reason_and_change_nothing() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;
    let before = lab.bin_listing()?;
    let failing = b"#!/bin/sh\nexit 1\n";
    let failing_path = lab.tmp.path().join("failing");
    std::fs::write(&failing_path, failing)?;
    let mut wrong_digest = install_core(NEW_KLEYAD, "rev-new");
    if let CoreFrame::InstallCore { blake3, .. } = &mut wrong_digest {
        *blake3 = Blake3Digest::from_bytes(&[7; 32]);
    }
    for (frame, path, expected) in [
        (wrong_digest, lab.new_kleyad(), "BLAKE3"),
        (
            install_core(NEW_KLEYAD, "rev-other"),
            lab.new_kleyad(),
            "rev-new instead of rev-other",
        ),
        (
            install_core(failing, "rev-new"),
            failing_path,
            "does not run",
        ),
    ] {
        let answer = ctrl
            .ask(Some(&node), &lab.binding, frame, pushing(&path))
            .await
            .unwrap();
        assert_refusal(&answer.frame, expected);
        assert_eq!(lab.bin_listing()?, before);
        assert_eq!(ctrl.handler.parked_session_count().await, 0);
    }

    let bin = std::fs::Permissions::from_mode(0o775);
    std::fs::set_permissions(lab.bin(), bin)?;
    let answer = ctrl
        .ask(
            Some(&node),
            &lab.binding,
            install_core(NEW_KLEYAD, "rev-new"),
            pushing(&lab.new_kleyad()),
        )
        .await
        .unwrap();
    assert_refusal(&answer.frame, "trusted bin_dir");
    assert_eq!(lab.bin_listing()?, before);
    assert!(!node.updater().update_ready());
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The controller does not follow its own announcement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn body_that_differs_from_its_announcement_changes_nothing() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;
    let before = lab.bin_listing()?;
    let size = NEW_KLEYAD.len() as u64;
    let longer = [NEW_KLEYAD, b"x"].concat();
    for (size, body, expected) in [
        (0, NEW_KLEYAD, "out of bounds"),
        (268_435_457, NEW_KLEYAD, "out of bounds"),
        (size, &NEW_KLEYAD[1..], "ended after"),
        (size, &longer[..], "longer than"),
    ] {
        let conn = dial_from(&ctrl, &lab.node_id, &node.addrs).await?;
        let mut control = lab.greet(&conn).await?;
        let frame = CoreFrame::InstallCore {
            size,
            blake3: Blake3Digest::from_bytes(blake3::hash(NEW_KLEYAD).as_bytes()),
            revision: "rev-new".into(),
        };
        control.send(&frame).await?;
        let mut stream = conn.open_uni().await.unwrap();
        // The Node may stop the stream before it has all of it.
        let _ = stream.write_all(body).await;
        let _ = stream.finish();
        assert_refusal(&control.receive().await?, expected);
        conn.close(0u32.into(), b"done");
        assert_eq!(lab.bin_listing()?, before);
    }

    assert!(!node.updater().update_ready());
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

fn assert_refusal(frame: &CoreFrame, expected: &str) {
    let CoreFrame::Error { code, reason } = frame else {
        unreachable!("expected a refusal with '{expected}', got {frame:?}");
    };
    assert_eq!(*code, CoreErrorCode::Io, "{reason}");
    assert!(reason.contains(expected), "{reason}");
}

async fn dial_from(from: &Daemon, to: &HostIdentity, addrs: &[String]) -> Result<Connection> {
    let addr = build_endpoint_addr(&to.endpoint_id(), None, addrs)?;
    dial_alpn(from.router.endpoint(), addr, &AlpnName::core_v1()).await
}

impl Lab {
    /// Complete the controller side of the handshake on `conn`.
    async fn greet(&self, conn: &Connection) -> Result<CoreControl> {
        let mut binding = self.binding.clone();
        let path = self.tmp.path().join("ctrl/binding.json");
        let mut admission = self.admission(&mut binding, &path);
        Ok(controller_handshake(conn, &mut admission)
            .await?
            .unwrap()
            .control)
    }

    /// Complete the Node side of the handshake on `conn`.
    async fn prove(&self, conn: &Connection) -> Result<CoreControl> {
        let mut binding = self.binding.clone();
        let path = self.tmp.path().join("node/scripted.json");
        let record = self.records.at(&path);
        node_handshake(
            conn,
            &self.node_id,
            &mut binding,
            record,
            "boot",
            "rev-new",
            None,
        )
        .await
    }

    /// Accept one connection of the controller as a Node that does what a test scripts.
    async fn scripted_node(
        &self,
        endpoint: &kleya_net::Endpoint,
    ) -> Result<(Connection, CoreControl)> {
        let conn = endpoint.accept().await.unwrap().await.unwrap();
        let control = self.prove(&conn).await?;
        raise_receive_limits(&conn);
        Ok((conn, control))
    }

    /// Take one pushed body as `script` says, then wait for the controller.
    async fn follow(&self, endpoint: &kleya_net::Endpoint, script: Script) -> Result<()> {
        const PART_BYTES: usize = 1024 * 1024;
        let (conn, mut control) = self.scripted_node(endpoint).await?;
        assert!(control.receive().await?.carries_binary());
        if script != Script::RefuseBeforeStream {
            let mut body = conn.accept_uni().await.unwrap();
            if script == Script::CutAfterBody {
                body.read_to_end(PART_BYTES).await.unwrap();
            } else {
                body.read_exact(&mut vec![0u8; PART_BYTES]).await.unwrap();
            }
        }
        if matches!(script, Script::CutInBody | Script::CutAfterBody) {
            conn.close(0u32.into(), b"cut");
        } else {
            let refusal = CoreFrame::Error {
                code: CoreErrorCode::Io,
                reason: "no space left".into(),
            };
            control.send(&refusal).await?;
        }
        conn.closed().await;
        Ok(())
    }

    async fn node_endpoint(&self) -> Result<(kleya_net::Endpoint, Vec<String>)> {
        let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
        let endpoint = bind_endpoint(self.node_id.transport.clone(), alpns, true).await?;
        let addrs = loopback_addrs(&endpoint.bound_sockets());
        Ok((endpoint, addrs))
    }
}

/// How a scripted Node treats a pushed body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    RefuseBeforeStream,
    RefuseAfterPart,
    CutInBody,
    CutAfterBody,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_push_tells_whether_the_node_had_the_whole_binary() -> Result<()> {
    // More than the 64 MiB a receiver buffers, so that the whole body cannot be sent unread.
    const BODY_BYTES: u64 = 80 * 1024 * 1024;
    for script in [
        Script::RefuseBeforeStream,
        Script::RefuseAfterPart,
        Script::CutInBody,
        Script::CutAfterBody,
    ] {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        let (path, size) = match script {
            Script::CutAfterBody => (lab.new_kleyad(), NEW_KLEYAD.len() as u64),
            _ => (lab.tmp.path().join("large"), BODY_BYTES),
        };
        if size == BODY_BYTES {
            std::fs::File::create(&path)?.set_len(size)?;
        }
        let frame = CoreFrame::InstallCore {
            size,
            blake3: Blake3Digest::from_bytes(&[1; 32]),
            revision: "rev-new".into(),
        };
        let options = RemoteCoreOptions {
            direct_addrs: addrs,
            ..pushing(&path)
        };
        let node = lab.follow(&endpoint, script);
        let ask = ctrl.ask(None, &lab.binding, frame, options);
        let both = async { tokio::join!(ask, node) };
        let (answer, scripted) = tokio::time::timeout(LAB_LIMIT, both).await.unwrap();
        scripted?;
        match script {
            Script::RefuseBeforeStream | Script::RefuseAfterPart => {
                assert_refusal(&answer.unwrap().frame, "no space left");
            }
            Script::CutInBody => assert_eq!(answer.unwrap_err().0, BusErrorCode::Io),
            Script::CutAfterBody => assert_eq!(answer.unwrap_err().0, BusErrorCode::Stale),
        }
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_handshake_is_io_when_lost_and_unauthorized_when_refused() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;

    // The connection is cut after `Challenge`.
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..admit_mismatch()
    };
    let node = async {
        let conn = endpoint.accept().await.unwrap().await.unwrap();
        let mut control = CoreControl::open(&conn).await?;
        revision::send(&mut control.tx, "rev-new").await?;
        let hello = CoreFrame::Hello {
            host_id: lab.binding.host_id.clone(),
            nonce: lab.binding.nonce.clone(),
            boot: "boot".into(),
        };
        control.send(&hello).await?;
        revision::receive(&mut control.rx).await?;
        assert!(matches!(
            control.receive().await?,
            CoreFrame::Challenge { .. }
        ));
        conn.close(0u32.into(), b"cut");
        Ok::<_, Error>(())
    };
    let ask = ctrl.ask(None, &lab.binding, CoreFrame::Park, options.clone());
    let (answer, scripted) = tokio::join!(ask, node);
    scripted?;
    assert_eq!(answer.unwrap_err().0, BusErrorCode::Io);

    // A Node that holds another pairing key signs correctly but cannot prove the pairing.
    let node = async {
        let conn = endpoint.accept().await.unwrap().await.unwrap();
        let mut other = lab.binding.clone();
        other.pairing_key = Some(Blake3Digest::from_bytes(&[3; 32]));
        let path = lab.tmp.path().join("node/other.json");
        let record = lab.records.at(&path);
        node_handshake(
            &conn,
            &lab.node_id,
            &mut other,
            record,
            "b",
            "rev-new",
            None,
        )
        .await
    };
    let ask = ctrl.ask(None, &lab.binding, CoreFrame::Park, options.clone());
    let (answer, proved) = tokio::join!(ask, node);
    assert!(proved.is_err());
    assert_eq!(answer.unwrap_err().0, BusErrorCode::Unauthorized);

    let mut revoked = lab.binding.clone();
    revoked.state = HostBindingState::Revoked;
    let answer = ctrl.ask(None, &revoked, CoreFrame::Park, options).await;
    assert_eq!(answer.unwrap_err().0, BusErrorCode::Unauthorized);
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_closes_a_connection_that_opens_with_anything_but_a_challenge() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;
    let binding = std::fs::read(lab.node_binding_path())?;
    let files = lab.bin_listing()?;
    let mut park = Vec::new();
    kleya_ipc::write_frame(&mut park, &CoreFrame::Park).await?;
    let mut install = Vec::new();
    kleya_ipc::write_frame(&mut install, &install_core(NEW_KLEYAD, "rev-new")).await?;
    let openings: [&[u8]; 4] = [&[0xFF], &[0xFF, 0x4B, 0x55, 0x01], &park, &install];
    for opening in openings {
        let conn = dial_from(&ctrl, &lab.node_id, &node.addrs).await?;
        let mut control = CoreControl::accept(&conn).await?;
        revision::receive(&mut control.rx).await?;
        revision::send(&mut control.tx, "rev-new").await?;
        assert!(matches!(control.receive().await?, CoreFrame::Hello { .. }));
        control.tx.write_all(opening).await.unwrap();
        let closed = tokio::time::timeout(LAB_LIMIT, conn.closed()).await;
        assert!(closed.is_ok(), "still open after {opening:?}");
        assert_eq!(std::fs::read(lab.node_binding_path())?, binding);
        assert_eq!(lab.bin_listing()?, files);
    }
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn push_does_not_hold_up_requests_to_other_nodes() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (stalled, stalled_addrs) = lab.node_endpoint().await?;

    // A second Node of the same controller.
    let mut other = Lab::new()?;
    other.ctrl_id = Arc::clone(&lab.ctrl_id);
    other.binding.controller = lab.ctrl_id.endpoint_id();
    save_host_binding(&other.binding, &other.node_binding_path())?;
    let other_node = other.node("rev-new").await?;

    let options = RemoteCoreOptions {
        direct_addrs: stalled_addrs,
        ..pushing(&lab.new_kleyad())
    };
    let frame = install_core(NEW_KLEYAD, "rev-new");
    let push = ctrl.ask(None, &lab.binding, frame, options);
    let node = async {
        let (_conn, mut control) = lab.scripted_node(&stalled).await?;
        assert!(matches!(
            control.receive().await?,
            CoreFrame::InstallCore { .. }
        ));
        // The transfer is under way and stays unanswered.
        let handler = &ctrl.handler;
        assert_eq!(handler.request_count(), 0);
        assert_eq!(handler.session_setup_count(), 0);
        let options = RemoteCoreOptions::default();
        let parked = ctrl.ask(Some(&other_node), &other.binding, CoreFrame::Park, options);
        let parked = tokio::time::timeout(LAB_LIMIT, parked).await.unwrap();
        assert_eq!(parked.unwrap().frame, CoreFrame::Parked);
        Ok::<_, Error>(())
    };
    let (pushed, scripted) = tokio::join!(push, node);
    scripted?;
    assert_eq!(pushed.unwrap_err().0, BusErrorCode::Stale);
    other_node.stop().await;
    ctrl.stop().await;
    close_endpoint(&stalled).await;
    Ok(())
}

/// Units whose first restart lasts until `release`.
#[derive(Default)]
struct HeldUnits {
    restarts: AtomicUsize,
    release: tokio::sync::Notify,
}

#[async_trait]
impl UnitController for HeldUnits {
    async fn restart(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        if self.restarts.fetch_add(1, Ordering::SeqCst) == 0 {
            self.release.notified().await;
        }
        Ok(())
    }
    async fn is_running(&self, _cap: &CapabilityName, _inst: &str) -> Result<bool> {
        Ok(true)
    }
    async fn enable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        Ok(())
    }
    async fn disable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
        Ok(())
    }
}

fn install_noded(body: &[u8]) -> CoreFrame {
    CoreFrame::InstallCapability {
        capability: CapabilityName::new("nodes").unwrap(),
        size: body.len() as u64,
        blake3: Blake3Digest::from_bytes(blake3::hash(body).as_bytes()),
        revision: "rev-new".into(),
        restart_mode: RestartMode::RestartUnit,
    }
}

/// Announce and send `body` on a session of its own, as a controller does.
async fn push_on(conn: &Connection, control: &mut CoreControl, frame: &CoreFrame, body: &[u8]) {
    control.send(frame).await.unwrap();
    let mut stream = conn.open_uni().await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.finish().unwrap();
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(LAB_LIMIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    assert!(waited.await.is_ok(), "{what}");
}

/// The new `kleya-noded` never registers, so it must be rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capability_installation_ends_with_its_rollback_without_the_controller() -> Result<()> {
    const NEW_NODED: &[u8] = b"new-noded";
    let lab = Lab::new()?;
    let noded = lab.bin().join("kleya-noded");
    std::fs::write(&noded, b"old-noded")?;
    let before = lab.bin_listing()?;
    let units = Arc::new(HeldUnits::default());
    let supervisor = CapabilitySupervisor::new(lab.bin(), units.clone())
        .with_probation(Duration::from_millis(100));
    let node = lab.node_with("rev-old", supervisor).await?;
    let ctrl = lab.controller().await?;

    let conn = dial_from(&ctrl, &lab.node_id, &node.addrs).await?;
    let mut control = lab.greet(&conn).await?;
    push_on(&conn, &mut control, &install_noded(NEW_NODED), NEW_NODED).await;
    let restarts = || units.restarts.load(Ordering::SeqCst);
    eventually("the unit was not restarted", || restarts() == 1).await;
    assert_eq!(std::fs::read(&noded)?, NEW_NODED);
    conn.close(0u32.into(), b"gone");

    // The next session proves that the Node has ended the first one. A new kleyad must wait,
    // because its restart would end the installation before the rollback.
    let conn = dial_from(&ctrl, &lab.node_id, &node.addrs).await?;
    let mut control = lab.greet(&conn).await?;
    let core = install_core(NEW_KLEYAD, "rev-new");
    push_on(&conn, &mut control, &core, NEW_KLEYAD).await;
    assert_refusal(&control.receive().await?, "still being installed");
    assert!(!node.updater().update_ready());
    assert_eq!(std::fs::read(&noded)?, NEW_NODED);

    units.release.notify_one();
    eventually("the binary was not rolled back", || restarts() == 2).await;
    assert_eq!(lab.bin_listing()?, before);

    // After the rollback the Node takes a new kleyad, and then nothing more.
    let accepted = async {
        loop {
            push_on(&conn, &mut control, &core, NEW_KLEYAD).await;
            if control.receive().await? == CoreFrame::Ok {
                return Ok::<_, Error>(());
            }
        }
    };
    tokio::time::timeout(LAB_LIMIT, accepted).await.unwrap()?;
    let supervisor = node.handler.supervisor.as_ref().unwrap();
    let staged = tempfile::NamedTempFile::new_in(lab.bin())?.into_temp_path();
    let capability = CapabilityName::new("nodes")?;
    let late = supervisor
        .install_binary(
            &capability,
            staged,
            "rev-new",
            RestartMode::StageOnly,
            &node.router,
        )
        .await;
    assert!(late.unwrap_err().to_string().contains("being installed"));
    assert_eq!(std::fs::read(&noded)?, b"old-noded");
    conn.close(0u32.into(), b"done");
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

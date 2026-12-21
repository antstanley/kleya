#![allow(missing_docs, clippy::unwrap_used, clippy::too_many_lines)]

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, Error, IpcVersion, PluginName,
    Result,
};
use kleya_daemon::{
    core_session::DaemonCoreHandler,
    serve::{run_daemon, ServeOptions},
    supervision::{CapabilitySupervisor, UnitController},
    LOCAL_REVISION,
};
use kleya_ipc::{
    claim_stream, BusClient, BusClientKind, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreFrame, HostBinding, HostBindingState, NodeKind,
    PrivateUnixListener, RestartMode, StreamDirection, KLEYAD_SOCKET_NAME,
};
use kleya_net::{
    enroll_helper::{ControllerSealer, ProcessEnrollOpener, SealContext},
    identity::{random_32, save_host_binding, HostIdentity},
    router::{BusRouter, BusServer},
    transport::{bind_endpoint, build_endpoint_addr, close_endpoint, dial_alpn},
};
use std::{net::SocketAddr, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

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
        let mut s = cap_ctrl_listener.accept().await?;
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
    let (paired_binding, list_reply) = ctrl_handler
        .execute_remote_core_frame(
            pending_binding,
            CoreFrame::ListCapabilities,
            None,
            Some(&FixedSealer),
            None,
            Arc::clone(&ctrl_router),
        )
        .await
        .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;
    assert_eq!(paired_binding.state, HostBindingState::Paired);
    assert!(
        matches!(list_reply, CoreFrame::Capabilities { ref capabilities } if capabilities.len() == 1)
    );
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
            binding: paired_binding.clone(),
            frame: CoreFrame::CapabilityControl {
                capability: CapabilityName::new("nodes")?,
                instance: "default".into(),
                payload_b64: STANDARD.encode(b"opaque-grant-bytes"),
            },
            options: kleya_ipc::RemoteCoreOptions::default(),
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
    let (_, install_reply) = ctrl_handler
        .execute_remote_core_frame(
            paired_binding.clone(),
            CoreFrame::InstallCapability {
                capability: CapabilityName::new("spaces")?,
                size: staged_bytes.len() as u64,
                blake3: staged_digest,
                revision: "rev-spaced-2".into(),
                restart_mode: RestartMode::StageOnly,
            },
            None,
            None,
            Some(staged_bytes),
            Arc::clone(&ctrl_router),
        )
        .await
        .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;
    assert_eq!(install_reply, CoreFrame::Ok);
    assert_eq!(std::fs::read(bin_dir.join("kleya-spaced"))?, staged_bytes);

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
    assert!(verified_peer_pqc.is_some());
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

    // 5. `CoreFrame::Revoke` via `RemoteCoreRequest` persists Revoked AND immediately closes
    // all active sessions for that controller on the Node!
    let revoke_reply = cli
        .request(&BusRequest::RemoteCoreRequest {
            binding: paired_binding,
            frame: CoreFrame::Revoke,
            options: kleya_ipc::RemoteCoreOptions::default(),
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
    assert!(node_router
        .verified_paired_pqc(&ctrl_id.iroh_id())
        .is_none());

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
        restart_args: vec![],
    };
    let cancel = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(5), run_daemon(opts, cancel))
        .await
        .expect("workstation daemon should exit after idle timeout")?;
    assert!(!run_dir.join(KLEYAD_SOCKET_NAME).exists());
    Ok(())
}

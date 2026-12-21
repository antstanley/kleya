#![allow(missing_docs, clippy::unwrap_used, clippy::too_many_lines)]

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, Error, IpcVersion, PluginName,
    Result,
};
use kleya_daemon::{core_session::DaemonCoreHandler, LOCAL_REVISION};
use kleya_ipc::{
    claim_stream, BusClient, BusClientKind, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreFrame, HostBinding, HostBindingState, NodeKind,
    PrivateUnixListener, StreamDirection,
};
use kleya_net::{
    enroll_helper::{ControllerSealer, ProcessEnrollOpener, SealContext},
    handshake::{controller_handshake, ControllerAdmission},
    identity::{random_32, HostIdentity},
    router::{BusRouter, BusServer},
    transport::{bind_endpoint, close_endpoint, dial_alpn},
};
use std::{net::SocketAddr, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

struct FixedSealer {
    secret_out: std::sync::Mutex<Option<[u8; 32]>>,
}

#[async_trait]
impl ControllerSealer for FixedSealer {
    async fn seal(&self, _ctx: &SealContext<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
        *self.secret_out.lock().unwrap() = Some(*secret);
        Ok(secret.to_vec())
    }
}

#[tokio::test]
async fn end_to_end_pqc_enroll_helper_capability_control_and_paired_node_enforcement() -> Result<()>
{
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

    // Create a real mock `enroll-provider/v1` executable that echoes `envelope_b64` back as `secret_b64`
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
    let node_router = Arc::new(BusRouter::new(
        node_ep.clone(),
        Arc::clone(&node_id),
        LOCAL_REVISION.to_owned(),
    ));

    let node_server = BusServer::bind(&node_run, Arc::clone(&node_router), None)?;
    let node_sock = node_server.control_socket_path();
    let node_streams = node_server.streams_socket_path();

    let ctrl_server = BusServer::bind(&ctrl_run, Arc::clone(&ctrl_router), None)?;
    let ctrl_sock = ctrl_server.control_socket_path();
    let ctrl_streams = ctrl_server.streams_socket_path();

    let cancel = CancellationToken::new();
    let node_srv_task = tokio::spawn(node_server.run(cancel.clone()));
    let ctrl_srv_task = tokio::spawn(ctrl_server.run(cancel.clone()));

    // Register a mock `nodes` capability on the Node (paired-controller-only)
    // and a mock `spaces` capability control socket for CapabilityControl forwarding
    let cap_ctrl_sock = node_run.join("space-demo.sock");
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

    // Check HostInfo and ListCapabilities over kleyad.sock
    let cli_hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Cli,
        revision: LOCAL_REVISION.to_owned(),
    };
    let mut cli = BusClient::connect(&node_sock, &cli_hello).await?;
    let info = cli.request(&BusRequest::HostInfo).await?;
    assert!(matches!(
        info,
        BusResponse::HostInfo {
            ref endpoint_id,
            ref fingerprint,
            ..
        } if endpoint_id == &node_id.endpoint_id() && fingerprint == &node_id.fingerprint()
    ));
    let caps = cli.request(&BusRequest::ListCapabilities).await?;
    assert!(
        matches!(caps, BusResponse::Capabilities { ref capabilities } if capabilities.len() == 1)
    );

    // Run real `kleya/core/1` secret enrollment via spawned ProcessEnrollOpener
    let nonce = Blake3Digest::from_bytes(&random_32()?);
    let mut ctrl_binding = HostBinding {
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
    let mut node_binding = ctrl_binding.clone();
    let ctrl_bpath = ctrl_state.join("binding.json");
    let node_bpath = node_state.join("binding.json");

    // Dial controller from Node on kleya/core/1
    let ctrl_ep_direct = bind_endpoint(
        ctrl_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await?;
    let direct_addrs: Vec<String> = ctrl_ep_direct
        .bound_sockets()
        .into_iter()
        .filter(SocketAddr::is_ipv4)
        .map(|s| format!("127.0.0.1:{}", s.port()))
        .collect();
    let ctrl_addr =
        kleya_net::transport::build_endpoint_addr(&ctrl_id.endpoint_id(), None, &direct_addrs)?;
    let _ = ctrl_addrs;

    let core_alpn = AlpnName::core_v1();
    let (node_core_conn, ctrl_core_conn) =
        tokio::try_join!(dial_alpn(&node_ep, ctrl_addr, &core_alpn), async {
            ctrl_ep_direct
                .accept()
                .await
                .unwrap()
                .await
                .map_err(|_| Error::Io(std::io::Error::other("accept")))
        })?;

    let opener = Arc::new(ProcessEnrollOpener::new(bin_dir, PluginName::new("mock")?));
    let sealer = FixedSealer {
        secret_out: std::sync::Mutex::new(None),
    };
    let node_handler = DaemonCoreHandler {
        state_dir: node_state.clone(),
        supervisor: None,
        opener: Some(opener),
        seat: None,
    };

    let mut admission = ControllerAdmission {
        binding: &mut ctrl_binding,
        binding_path: &ctrl_bpath,
        fingerprint: None,
        sealer: Some(&sealer),
        local_revision: LOCAL_REVISION,
        allow_revision_mismatch: false,
    };

    let node_router_ref = Arc::clone(&node_router);
    let node_core_task = tokio::spawn(async move {
        node_handler
            .run_node_core_session(
                &node_core_conn,
                &node_router_ref,
                &mut node_binding,
                &node_bpath,
                "boot-e2e",
            )
            .await
    });

    let (mut ctrl_ch, boot) = controller_handshake(&ctrl_core_conn, &mut admission)
        .await?
        .expect("controller handshake succeeded");
    assert_eq!(boot, "boot-e2e");
    assert_eq!(ctrl_binding.state, HostBindingState::Paired);

    // Send CoreFrame::CapabilityControl through the live paired kleya/core/1 session!
    ctrl_ch
        .send(&CoreFrame::CapabilityControl {
            capability: CapabilityName::new("nodes")?,
            instance: "default".into(),
            payload_b64: STANDARD.encode(b"opaque-grant-bytes"),
        })
        .await?;
    let CoreFrame::CapabilityControlReply { payload_b64 } = ctrl_ch.receive().await? else {
        panic!("expected CapabilityControlReply");
    };
    assert_eq!(
        STANDARD.decode(payload_b64).unwrap(),
        b"OK:opaque-grant-bytes"
    );

    // Now that ctrl_id is actively paired on node_router, dialing kleya/node/1 from ctrl_router MUST succeed!
    let mut ctrl_cli = BusClient::connect(&ctrl_sock, &cap_hello).await?;
    let BusResponse::SessionOpened {
        session_id,
        channel_binding: controller_binding,
        ..
    } = ctrl_cli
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
        channel_binding: node_binding_cb,
        verified_peer_pqc,
        ..
    } = tokio::time::timeout(Duration::from_secs(5), noded.recv())
        .await
        .unwrap()?
    else {
        panic!("expected noded SessionOpened");
    };
    assert_eq!(controller_binding, node_binding_cb);
    assert!(verified_peer_pqc.is_some());

    // Stream data end-to-end across kleyad-streams.sock
    let BusResponse::StreamReady {
        claim_token: c_tok, ..
    } = ctrl_cli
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

    // Clean shutdown
    drop(ctrl_ch);
    let _ = tokio::time::timeout(Duration::from_secs(5), node_core_task).await;
    let _ = cap_ctrl_task.await;
    cancel.cancel();
    let _ = node_srv_task.await;
    let _ = ctrl_srv_task.await;
    close_endpoint(&ctrl_ep_direct).await;
    close_endpoint(&ctrl_ep).await;
    close_endpoint(&node_ep).await;
    Ok(())
}

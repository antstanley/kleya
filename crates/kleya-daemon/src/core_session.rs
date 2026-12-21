//! `kleya/core/1` authenticated session loop, zero-knowledge `CoreFrame::CapabilityControl`
//! forwarding, capability supervision dispatch, and controller `RemoteCoreRequest` bridging.

use crate::{
    supervision::CapabilitySupervisor,
    update::{self, Seat},
    LOCAL_REVISION,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{AlpnName, Error, Result};
use kleya_ipc::{
    BusErrorCode, CoreErrorCode, CoreFrame, HostBinding, HostBindingState, RestartMode, FRAME_MAX,
};
use kleya_net::{
    enroll_helper::EnrollOpener,
    handshake::{controller_handshake, node_handshake, ControllerAdmission, CoreControl, Greeted},
    identity::{load_host_binding, revoke_binding, save_host_binding},
    router::{forward_capability_control, BusRouter, CoreSessionHandler},
    transport::{build_endpoint_addr, dial_alpn},
    Connection,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Execute one authenticated `kleya/core/1` Node-side session loop, forwarding
/// `CoreFrame::CapabilityControl` opaquely to `<run>/caps/<cap>/<instance>.sock`
/// without parsing or decrypting capability payloads.
pub async fn serve_core_session<
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
>(
    ch: &mut CoreControl<W, R>,
    router: &BusRouter,
    supervisor: Option<&CapabilitySupervisor>,
    binding: &mut HostBinding,
    binding_path: &Path,
) -> Result<()> {
    loop {
        let Ok(frame) = ch.receive().await else {
            return Ok(());
        };
        let reply = match frame {
            CoreFrame::Park => CoreFrame::Parked,
            CoreFrame::ListCapabilities => CoreFrame::Capabilities {
                capabilities: router.list_capabilities(),
            },
            CoreFrame::CapabilityControl {
                capability,
                instance,
                payload_b64,
            } => handle_capability_control(router, &capability, &instance, &payload_b64).await,
            CoreFrame::EnableCapability {
                capability,
                instance,
            } => match supervisor {
                Some(sup) => match sup.enable(&capability, &instance).await {
                    Ok(()) => CoreFrame::Ok,
                    Err(e) => CoreFrame::Error {
                        code: CoreErrorCode::Io,
                        reason: sanitize_reason(&e),
                    },
                },
                None => CoreFrame::Error {
                    code: CoreErrorCode::NotFound,
                    reason: "capability supervision unavailable".into(),
                },
            },
            CoreFrame::DisableCapability {
                capability,
                instance,
            } => match supervisor {
                Some(sup) => match sup.disable(&capability, &instance).await {
                    Ok(()) => CoreFrame::Ok,
                    Err(e) => CoreFrame::Error {
                        code: CoreErrorCode::Io,
                        reason: sanitize_reason(&e),
                    },
                },
                None => CoreFrame::Error {
                    code: CoreErrorCode::NotFound,
                    reason: "capability supervision unavailable".into(),
                },
            },
            CoreFrame::InstallCapability {
                capability,
                size,
                blake3,
                revision,
                restart_mode,
            } => {
                let _ = (capability, size, blake3, revision, restart_mode);
                CoreFrame::Error {
                    code: CoreErrorCode::Io,
                    reason: "use stream-backed core session for install-capability".into(),
                }
            }
            CoreFrame::Revoke => {
                if let Err(e) = revoke_binding(binding, binding_path) {
                    CoreFrame::Error {
                        code: CoreErrorCode::Io,
                        reason: sanitize_reason(&e),
                    }
                } else {
                    let _ = ch.send(&CoreFrame::Ok).await;
                    return Ok(());
                }
            }
            _ => CoreFrame::Error {
                code: CoreErrorCode::Invalid,
                reason: "unexpected core control frame".into(),
            },
        };
        ch.send(&reply).await?;
    }
}

/// Handle `CoreFrame::InstallCapability` by reading `size` bytes from a dedicated
/// unidirectional QUIC stream and handing them to [`CapabilitySupervisor`].
pub async fn handle_install_capability_stream(
    conn: &Connection,
    router: &BusRouter,
    supervisor: &CapabilitySupervisor,
    capability: &kleya_core::CapabilityName,
    size: u64,
    blake3: &kleya_core::Blake3Digest,
    restart_mode: RestartMode,
) -> CoreFrame {
    if size == 0 || size > kleya_ipc::protocol::CAPABILITY_BINARY_BYTES_MAX {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary size out of bounds".into(),
        };
    }
    let Ok(mut rx) = conn.accept_uni().await else {
        return CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "missing unidirectional binary stream".into(),
        };
    };
    let Ok(limit) = usize::try_from(size) else {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary size exceeds addressable memory".into(),
        };
    };
    let Ok(bytes) = rx.read_to_end(limit).await else {
        return CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "failed to read capability binary stream".into(),
        };
    };
    if bytes.len() != limit {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary stream length mismatch".into(),
        };
    }
    match supervisor
        .install_binary(capability, &bytes, blake3, restart_mode, router)
        .await
    {
        Ok(()) => CoreFrame::Ok,
        Err(e) => CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: sanitize_reason(&e),
        },
    }
}

async fn handle_capability_control(
    router: &BusRouter,
    capability: &kleya_core::CapabilityName,
    instance: &str,
    payload_b64: &str,
) -> CoreFrame {
    if kleya_ipc::validate_instance_id(instance).is_err() {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "invalid capability instance identifier".into(),
        };
    }
    let Some(desc) = router.find_capability(capability, instance) else {
        return CoreFrame::Error {
            code: CoreErrorCode::NotFound,
            reason: format!("capability {capability}/{instance} is not registered"),
        };
    };
    let Ok(raw) = STANDARD.decode(payload_b64) else {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability control payload_b64 is not valid base64".into(),
        };
    };
    if raw.is_empty() || raw.len() > FRAME_MAX {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability control payload exceeds FRAME_MAX".into(),
        };
    }
    match forward_capability_control(Path::new(&desc.control_socket), &raw).await {
        Ok(reply_bytes) => CoreFrame::CapabilityControlReply {
            payload_b64: STANDARD.encode(reply_bytes),
        },
        Err(e) => CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: sanitize_reason(&e),
        },
    }
}

fn sanitize_reason(err: &Error) -> String {
    let text = match err {
        Error::ConfigInvalid { reason } => reason.clone(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::Other => e.to_string(),
        Error::Io(e) => e.kind().to_string(),
        _ => "internal error".into(),
    };
    let cleaned: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    if cleaned.is_empty() {
        "internal error".into()
    } else {
        cleaned
    }
}

/// Core handler wired into [`kleya_net::BusServer`] inside `kleyad`.
pub struct DaemonCoreHandler {
    /// Persistent state directory holding `bindings/` trust records.
    pub state_dir: PathBuf,
    /// Optional capability supervisor for `InstallCapability` / `EnableCapability` / `DisableCapability`.
    pub supervisor: Option<Arc<CapabilitySupervisor>>,
    /// Optional workload enrollment opener (`kleya-enroll-<provider>`) on Node hosts.
    pub opener: Option<Arc<dyn EnrollOpener>>,
    /// Optional self-update seat for `FF 4B 55 01` pushes.
    pub seat: Option<Arc<Seat>>,
}

impl DaemonCoreHandler {
    fn binding_path(&self, binding: &HostBinding) -> PathBuf {
        self.state_dir
            .join("bindings")
            .join(binding.provider.as_str())
            .join(format!("{}.json", binding.host_id))
    }

    /// Execute one Node-side `kleya/core/1` handshake and serve loop on `conn`.
    pub async fn run_node_core_session(
        &self,
        conn: &Connection,
        router: &BusRouter,
        binding: &mut HostBinding,
        binding_path: &Path,
        boot: &str,
    ) -> Result<bool> {
        let greeted = node_handshake(
            conn,
            router.identity(),
            binding,
            binding_path,
            boot,
            LOCAL_REVISION,
            self.opener.as_deref(),
        )
        .await?;
        match greeted {
            Greeted::Update(mut ch) => {
                let Some(seat) = &self.seat else {
                    return Ok(false);
                };
                let paired = binding.state == HostBindingState::Paired;
                update::accept_update(&mut ch, seat, paired).await
            }
            Greeted::Session(mut ch) => {
                if let Some(seat) = &self.seat {
                    seat.confirm()?;
                }
                if let Some(pqc) = binding.node_pqc.clone() {
                    router.mark_peer_paired(conn.remote_id(), pqc);
                }
                let res = serve_core_session(
                    &mut ch,
                    router,
                    self.supervisor.as_deref(),
                    binding,
                    binding_path,
                )
                .await;
                router.unmark_peer_paired(&conn.remote_id());
                res?;
                Ok(false)
            }
        }
    }
}

#[async_trait]
impl CoreSessionHandler for DaemonCoreHandler {
    async fn handle_incoming_core(&self, conn: Connection, router: Arc<BusRouter>) {
        // Look for a matching persisted binding in state_dir/binding.json (Node mode)
        // or state_dir/bindings/ (controller mode).
        let node_binding_path = self.state_dir.join("binding.json");
        if let Ok(Some(mut binding)) = load_host_binding(&node_binding_path) {
            if binding.state == HostBindingState::Paired {
                let mut admission = ControllerAdmission {
                    binding: &mut binding,
                    binding_path: &node_binding_path,
                    fingerprint: None,
                    sealer: None,
                    local_revision: LOCAL_REVISION,
                    allow_revision_mismatch: kleya_net::revision::mismatch_allowed(),
                };
                if let Ok(Some((mut ch, _boot))) = controller_handshake(&conn, &mut admission).await
                {
                    if let Some(pqc) = admission.binding.node_pqc.clone() {
                        router.mark_peer_paired(conn.remote_id(), pqc);
                    }
                    let _ = serve_core_session(
                        &mut ch,
                        &router,
                        self.supervisor.as_deref(),
                        admission.binding,
                        &node_binding_path,
                    )
                    .await;
                    router.unmark_peer_paired(&conn.remote_id());
                }
            }
        }
    }

    async fn handle_remote_core_request(
        &self,
        binding: HostBinding,
        frame: CoreFrame,
        router: Arc<BusRouter>,
    ) -> std::result::Result<CoreFrame, (BusErrorCode, String)> {
        binding
            .validate()
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        let Some(node_ep) = binding.node_endpoint.clone() else {
            return Err((
                BusErrorCode::Invalid,
                "remote core request requires a paired node_endpoint".into(),
            ));
        };
        let bpath = self.binding_path(&binding);
        if let Some(parent) = bpath.parent() {
            let _ = kleya_net::storage::private_dir(parent);
        }
        let _ = save_host_binding(&binding, &bpath);

        let addr = build_endpoint_addr(&node_ep, None, &[])
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        let conn = dial_alpn(router.endpoint(), addr, &AlpnName::core_v1())
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        let mut ch = CoreControl::open(&conn)
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        ch.send(&frame)
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        ch.receive()
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{Blake3Digest, CapabilityName, IpcVersion, PluginName};
    use kleya_ipc::{CapabilityAuthPolicy, CapabilityDescriptor, NodeKind, PrivateUnixListener};
    use kleya_net::{identity::HostIdentity, transport::bind_endpoint};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn capability_control_forwards_opaque_bytes_verbatim_without_parsing() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let cap_sock = tmp.path().join("run").join("space-demo.sock");
        let cap_listener = PrivateUnixListener::bind(cap_sock.clone())?;

        // Mock capability socket echoing opaque non-JSON binary bytes with a prefix
        let cap_server = tokio::spawn(async move {
            let mut s = cap_listener.accept().await?;
            let len = s.read_u32().await? as usize;
            let mut req = vec![0u8; len];
            s.read_exact(&mut req).await?;
            let mut reply = b"ACK:".to_vec();
            reply.extend_from_slice(&req);
            let rlen = u32::try_from(reply.len()).unwrap();
            s.write_all(&rlen.to_be_bytes()).await?;
            s.write_all(&reply).await?;
            s.flush().await?;
            Ok::<_, Error>(())
        });

        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(ep, id.clone(), "testrev".into());
        let (tx, _rx) = mpsc::unbounded_channel();
        router
            .register_capability(
                CapabilityDescriptor {
                    capability: CapabilityName::new("spaces")?,
                    instance: "demo".into(),
                    alpn: AlpnName::space_v1(),
                    route_key: Some(Blake3Digest::from_bytes(&[0x33; 32])),
                    auth_policy: CapabilityAuthPolicy::CapabilityE2e,
                    control_socket: cap_sock.to_string_lossy().into_owned(),
                    revision: "testrev".into(),
                    ipc_version: IpcVersion::V1,
                },
                tx,
            )
            .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;

        let mut binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[0x11; 32]),
            delivery_key: None,
            controller: id.endpoint_id(),
            node_endpoint: Some(id.endpoint_id()),
            node_pqc: Some(id.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&[0x22; 32])),
            enrollment: kleya_core::remote::Enrollment::Fingerprint,
            state: HostBindingState::Paired,
        };
        let bpath = tmp.path().join("binding.json");

        let (c_half, n_half) = tokio::io::duplex(64 * 1024);
        let (c_rx, c_tx) = tokio::io::split(c_half);
        let (n_rx, n_tx) = tokio::io::split(n_half);
        let mut ctrl_ch = CoreControl { tx: c_tx, rx: c_rx };
        let mut node_ch = CoreControl { tx: n_tx, rx: n_rx };

        // Arbitrary binary (non-UTF8 / non-JSON) payload proving kleyad is zero-knowledge!
        let opaque_payload = vec![0x00, 0xFF, 0xDE, 0xAD, 0xBE, 0xEF];
        let client = async {
            ctrl_ch
                .send(&CoreFrame::CapabilityControl {
                    capability: CapabilityName::new("spaces")?,
                    instance: "demo".into(),
                    payload_b64: STANDARD.encode(&opaque_payload),
                })
                .await?;
            let reply = ctrl_ch.receive().await?;
            let CoreFrame::CapabilityControlReply { payload_b64 } = reply else {
                return Err(Error::Io(std::io::Error::other(
                    "expected CapabilityControlReply",
                )));
            };
            let decoded = STANDARD
                .decode(payload_b64)
                .map_err(|_| Error::Io(std::io::Error::other("bad b64")))?;
            let mut expected = b"ACK:".to_vec();
            expected.extend_from_slice(&opaque_payload);
            assert_eq!(decoded, expected);

            // Unknown capability instance returns NotFound cleanly
            ctrl_ch
                .send(&CoreFrame::CapabilityControl {
                    capability: CapabilityName::new("spaces")?,
                    instance: "missing".into(),
                    payload_b64: STANDARD.encode(b"hi"),
                })
                .await?;
            let missing = ctrl_ch.receive().await?;
            assert!(matches!(
                missing,
                CoreFrame::Error {
                    code: CoreErrorCode::NotFound,
                    ..
                }
            ));

            // Revoke persists Revoked state and closes session
            ctrl_ch.send(&CoreFrame::Revoke).await?;
            assert_eq!(ctrl_ch.receive().await?, CoreFrame::Ok);
            Ok::<_, Error>(())
        };

        let server = serve_core_session(&mut node_ch, &router, None, &mut binding, &bpath);
        tokio::try_join!(client, server)?;
        assert_eq!(binding.state, HostBindingState::Revoked);
        assert_eq!(
            load_host_binding(&bpath)?.map(|b| b.state),
            Some(HostBindingState::Revoked)
        );
        cap_server
            .await
            .map_err(|_| Error::Io(std::io::Error::other("join")))??;
        Ok(())
    }
}

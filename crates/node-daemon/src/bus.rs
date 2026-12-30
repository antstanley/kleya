//! `kleyad.sock` capability registration, jittered reconnect backoff (`200ms..=2s`),
//! and `kleyad-streams.sock` stream-claiming dispatcher for `kleya-noded`.

use crate::{
    credentials::RunCredentials,
    failure, invalid,
    library_credentials::LibraryCredentials,
    programs::Programs,
    session::{
        close_session_on_bus, library, sanitize_reason, serve_session, ControlChannel,
        SessionContext, SessionStreams,
    },
    tasks::{launch::TaskStarter, Tasks},
    LOCAL_REVISION,
};
use kleya_core::{AlpnName, CapabilityName, IpcVersion, Result};
use kleya_ipc::{
    claim_stream, ensure_capability_socket_dir, read_frame, resolve_runtime_dir, BusClient,
    BusClientKind, BusHello, BusRequest, BusResponse, CapabilityAuthPolicy, CapabilityDescriptor,
    PrivateUnixListener, StreamDirection, KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use library_store::private_dir;
use node_core::{
    library::limits::{LIBRARY_CONTROL_BYTES_MAX, LIBRARY_CONTROL_LOCK_SECONDS},
    NodeControlReply, NodeControlRequest, NodeReadinessProbe, OpReplayRing, StreamRole, HEALTH_OK,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Minimum reconnect delay (`200 ms`).
pub const RECONNECT_MIN: Duration = Duration::from_millis(200);
/// Maximum reconnect delay (`2 s`).
pub const RECONNECT_MAX: Duration = Duration::from_secs(2);
const CAPABILITY_NAME: &str = "nodes";
const CAPABILITY_INSTANCE: &str = "default";
const UNI_STREAM_QUEUE_MAX: usize = 16;
const BI_STREAM_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const LOCAL_CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

// A refusal has to arrive before the connection is given up.
const _: () = assert!(LIBRARY_CONTROL_LOCK_SECONDS < LOCAL_CONTROL_TIMEOUT.as_secs());
const _: () = assert!(RECONNECT_MIN.as_millis() == 200);
const _: () = assert!(RECONNECT_MAX.as_millis() == 2000);

/// Runtime options for [`run_node_daemon`].
#[derive(Debug, Clone)]
pub struct NodeDaemonOptions {
    /// Readiness probe strategy (`cloud-init`, `immediate`, or `command`).
    pub readiness: NodeReadinessProbe,
    /// Private state directory (`machine.json`, `pending-machine.json`, `machine.lock`).
    pub state_dir: PathBuf,
    /// Development user's home directory.
    pub home_dir: PathBuf,
    /// Optional explicit path to `kleyad.sock` (derives `run_dir` from its parent).
    pub kleyad_socket: Option<PathBuf>,
    /// Optional explicit runtime directory override.
    pub run_dir: Option<PathBuf>,
    /// Use Linux system Node defaults (`/run/kleya`) when true.
    pub system_node: bool,
    /// Executable of `kleya-noded` through which programs are started, on Linux only. Without
    /// one they are started directly, and sessions have no control groups.
    pub helper: Option<PathBuf>,
    /// How the supervisors of tasks are started.
    pub task_starter: TaskStarter,
}

/// Compute jittered exponential reconnect backoff strictly within `200ms..=2000ms`.
#[must_use]
pub fn next_backoff(current: &mut Duration, seed: u64) -> Duration {
    let base = (*current).clamp(RECONNECT_MIN, RECONNECT_MAX);
    let headroom = RECONNECT_MAX.saturating_sub(base);
    let jitter_window = (base / 4).min(headroom);
    let jitter_ms = if jitter_window.as_millis() == 0 {
        0
    } else {
        let cap = u64::try_from(jitter_window.as_millis()).unwrap_or(1);
        seed % (cap + 1)
    };
    let wait = (base + Duration::from_millis(jitter_ms)).min(RECONNECT_MAX);
    *current = (base * 2).min(RECONNECT_MAX);
    debug_assert!(wait >= RECONNECT_MIN && wait <= RECONNECT_MAX);
    wait
}

fn jitter_seed(attempt: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut hasher = blake3::Hasher::new();
    hasher.update(&attempt.to_le_bytes());
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    let out = hasher.finalize();
    let bytes: [u8; 8] = [
        out.as_bytes()[0],
        out.as_bytes()[1],
        out.as_bytes()[2],
        out.as_bytes()[3],
        out.as_bytes()[4],
        out.as_bytes()[5],
        out.as_bytes()[6],
        out.as_bytes()[7],
    ];
    u64::from_le_bytes(bytes)
}

fn resolve_sockets(opts: &NodeDaemonOptions) -> Result<(PathBuf, PathBuf, PathBuf)> {
    if let Some(sock) = &opts.kleyad_socket {
        let run_dir = sock
            .parent()
            .ok_or_else(|| failure("kleyad_socket missing parent directory"))?
            .to_path_buf();
        let streams = run_dir.join(KLEYAD_STREAMS_SOCKET_NAME);
        return Ok((run_dir, sock.clone(), streams));
    }
    let run_dir = resolve_runtime_dir(opts.run_dir.as_deref(), opts.system_node)?;
    let kleyad_sock = run_dir.join(KLEYAD_SOCKET_NAME);
    let streams_sock = run_dir.join(KLEYAD_STREAMS_SOCKET_NAME);
    Ok((run_dir, kleyad_sock, streams_sock))
}

/// Serve `<run>/caps/nodes/default.sock`, which gets the payload of `CoreFrame::CapabilityControl`.
async fn serve_control_socket(
    listener: PrivateUnixListener,
    ctx: Arc<SessionContext>,
    cancel: CancellationToken,
) {
    loop {
        let stream = tokio::select! {
            () = cancel.cancelled() => return,
            stream = listener.accept() => stream,
        };
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            let answered = handle_local_control(stream, &ctx);
            let _ = tokio::time::timeout(LOCAL_CONTROL_TIMEOUT, answered).await;
        });
    }
}

/// Answer one request. Neither the answer nor the log quotes it, because it can have secrets.
async fn answer_control(payload: Zeroizing<Vec<u8>>, ctx: &SessionContext) -> NodeControlReply {
    let size = payload.len();
    let request = serde_json::from_slice(&payload);
    drop(payload);
    let done = match request {
        Err(_) => Err(invalid("not a request of this revision")),
        Ok(NodeControlRequest::Health {}) => {
            return NodeControlReply::Health {
                capability: CAPABILITY_NAME.into(),
                instance: CAPABILITY_INSTANCE.into(),
                revision: LOCAL_REVISION.into(),
                status: HEALTH_OK.into(),
            }
        }
        Ok(NodeControlRequest::RunCredentials { id, packet }) => ctx.credentials.keep(id, packet),
        Ok(NodeControlRequest::LibraryCredentials { .. }) if size > LIBRARY_CONTROL_BYTES_MAX => {
            Err(invalid("the credentials are too large"))
        }
        Ok(NodeControlRequest::LibraryCredentials { library, packet }) => {
            library::keep_credentials(ctx, library, packet).await
        }
        Ok(NodeControlRequest::LibraryCredentialsRevoke {}) => {
            ctx.library_credentials.wipe();
            Ok(())
        }
    };
    done.map_or_else(
        |error| NodeControlReply::Invalid {
            reason: sanitize_reason(&error),
        },
        |()| NodeControlReply::Ok,
    )
}

async fn handle_local_control(mut stream: UnixStream, ctx: &SessionContext) -> Result<()> {
    let len = stream.read_u32().await? as usize;
    if len == 0 || len > kleya_ipc::FRAME_MAX {
        return Err(failure("invalid capability control payload length"));
    }
    let mut payload = Zeroizing::new(vec![0u8; len]);
    stream.read_exact(&mut payload).await?;
    let reply = answer_control(payload, ctx).await;
    let reply = serde_json::to_vec(&reply)
        .map_err(|_| failure("failed to encode capability status reply"))?;
    let reply_len = u32::try_from(reply.len()).map_err(|_| failure("reply length overflow"))?;
    stream.write_all(&reply_len.to_be_bytes()).await?;
    stream.write_all(&reply).await?;
    stream.flush().await?;
    Ok(())
}

/// Run `kleya-noded`, maintaining capability registration with `kleyad` across restarts
/// until `cancel` is triggered.
///
/// # Errors
///
/// Returns startup directory or socket binding errors.
pub async fn run_node_daemon(opts: NodeDaemonOptions, cancel: CancellationToken) -> Result<()> {
    private_dir(&opts.state_dir)?;
    let (run_dir, kleyad_sock, streams_sock) = resolve_sockets(&opts)?;
    let cap_name = CapabilityName::new(CAPABILITY_NAME)?;
    let control_sock_path = ensure_capability_socket_dir(&run_dir, &cap_name, CAPABILITY_INSTANCE)?;
    let control_listener = PrivateUnixListener::bind(control_sock_path.clone())?;

    let programs = Programs::prepare(opts.helper.clone(), &opts.state_dir);
    let tasks = Tasks::new(&opts.state_dir, &run_dir, opts.task_starter.clone());
    tasks.tidy().await;
    let ctx = Arc::new(SessionContext {
        kleyad_sock: kleyad_sock.clone(),
        streams_sock: streams_sock.clone(),
        run_dir,
        home_dir: opts.home_dir.clone(),
        state_dir: opts.state_dir.clone(),
        readiness: opts.readiness.clone(),
        replay_ring: Arc::new(Mutex::new(OpReplayRing::default())),
        programs,
        credentials: RunCredentials::default(),
        library_credentials: LibraryCredentials::default(),
        tasks: Arc::new(tasks),
        last_refusal: Mutex::new(None),
    });
    let serve = serve_control_socket(control_listener, Arc::clone(&ctx), cancel.child_token());
    let ctrl_task = tokio::spawn(serve);

    let mut backoff = RECONNECT_MIN;
    let mut attempt: u64 = 0;

    while !cancel.is_cancelled() {
        attempt = attempt.saturating_add(1);
        match connect_and_serve(
            &kleyad_sock,
            &streams_sock,
            &control_sock_path,
            Arc::clone(&ctx),
            cancel.clone(),
        )
        .await
        {
            Ok(true) => {
                backoff = RECONNECT_MIN;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(error = %err, "kleya-noded bus connection dropped; will reconnect");
            }
        }
        if cancel.is_cancelled() {
            break;
        }
        let wait = next_backoff(&mut backoff, jitter_seed(attempt));
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(wait) => {}
        }
    }

    ctrl_task.abort();
    ctx.library_credentials.wipe();
    Ok(())
}

struct SessionChannels {
    bi_tx: Option<tokio::sync::oneshot::Sender<UnixStream>>,
    uni_tx: mpsc::Sender<(StreamRole, UnixStream)>,
}

async fn register_on_bus(kleyad_sock: &Path, control_sock: &Path) -> Result<BusClient> {
    let hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: LOCAL_REVISION.into(),
    };
    let mut client = BusClient::connect(kleyad_sock, &hello).await?;
    let descriptor = CapabilityDescriptor {
        capability: CapabilityName::new(CAPABILITY_NAME)?,
        instance: CAPABILITY_INSTANCE.into(),
        alpn: AlpnName::node_v1(),
        route_key: None,
        auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
        control_socket: control_sock
            .to_str()
            .ok_or_else(|| failure("non-UTF-8 control socket path"))?
            .to_owned(),
        revision: LOCAL_REVISION.into(),
        ipc_version: IpcVersion::V1,
    };
    match client
        .request(&BusRequest::RegisterCapability { descriptor })
        .await?
    {
        BusResponse::Ok => {
            tracing::info!(
                alpn = node_core::NODE_ALPN,
                socket = %kleyad_sock.display(),
                "kleya-noded registered with kleyad"
            );
            Ok(client)
        }
        BusResponse::Error { reason, .. } => Err(failure(&reason)),
        _ => Err(failure("unexpected registration response from kleyad")),
    }
}

fn dispatch_stream_ready(
    chan: &mut SessionChannels,
    streams_sock: &Path,
    direction: StreamDirection,
    claim_token: kleya_ipc::StreamClaimToken,
) {
    match direction {
        StreamDirection::Bi => {
            if let Some(bi_tx) = chan.bi_tx.take() {
                let ss = streams_sock.to_path_buf();
                tokio::spawn(async move {
                    if let Ok(stream) = claim_stream(&ss, &claim_token).await {
                        let _ = bi_tx.send(stream);
                    }
                });
            }
        }
        StreamDirection::Uni => {
            let uni_tx = chan.uni_tx.clone();
            let ss = streams_sock.to_path_buf();
            tokio::spawn(async move {
                if let Ok(mut stream) = claim_stream(&ss, &claim_token).await {
                    if let Ok(Ok(byte)) =
                        tokio::time::timeout(Duration::from_secs(5), stream.read_u8()).await
                    {
                        if let Some(role) = StreamRole::from_u8(byte) {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                uni_tx.send((role, stream)),
                            )
                            .await;
                        }
                    }
                }
            });
        }
    }
}

async fn connect_and_serve(
    kleyad_sock: &Path,
    streams_sock: &Path,
    control_sock: &Path,
    ctx: Arc<SessionContext>,
    cancel: CancellationToken,
) -> Result<bool> {
    let client = register_on_bus(kleyad_sock, control_sock).await?;
    let (mut reader, _writer) = client.into_split();
    let mut sessions: HashMap<String, SessionChannels> = HashMap::new();

    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => return Ok(true),
            res = read_frame::<_, BusResponse>(&mut reader) => match res {
                Ok(resp) => resp,
                Err(_) => return Ok(true),
            },
        };
        sessions.retain(|_, ch| !ch.uni_tx.is_closed());
        match event {
            BusResponse::SessionOpened { session_id, .. } => {
                let (bi_tx, bi_rx) = tokio::sync::oneshot::channel();
                let (uni_tx, uni_rx) = mpsc::channel(UNI_STREAM_QUEUE_MAX);
                sessions.insert(
                    session_id.clone(),
                    SessionChannels {
                        bi_tx: Some(bi_tx),
                        uni_tx,
                    },
                );
                let session_ctx = Arc::clone(&ctx);
                // Now, because a revocation can arrive before the session has begun.
                let pairing = ctx.tasks.pairing();
                let sid = session_id.clone();
                let ks = kleyad_sock.to_path_buf();
                let ss = streams_sock.to_path_buf();
                tokio::spawn(async move {
                    let Ok(Ok(ctrl_stream)) =
                        tokio::time::timeout(BI_STREAM_WAIT_TIMEOUT, bi_rx).await
                    else {
                        close_session_on_bus(&ks, &sid).await;
                        return;
                    };
                    let control = ControlChannel::new(ctrl_stream);
                    let streams = SessionStreams::new(sid.clone(), pairing, ks.clone(), ss, uni_rx);
                    if let Err(err) = serve_session(session_ctx, control, streams).await {
                        tracing::debug!(session_id = %sid, error = %err, "node session ended");
                        close_session_on_bus(&ks, &sid).await;
                    }
                });
            }
            BusResponse::StreamReady {
                session_id,
                direction,
                claim_token,
                ..
            } => {
                if let Some(chan) = sessions.get_mut(&session_id) {
                    dispatch_stream_ready(chan, streams_sock, direction, claim_token);
                }
            }
            BusResponse::ControllerRevoked => ctx.tasks.controller_revoked(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_bounded_between_200ms_and_2s() {
        let mut cur = RECONNECT_MIN;
        for seed in 0..20 {
            let d = next_backoff(&mut cur, seed * 997);
            assert!(d >= RECONNECT_MIN, "below 200ms: {d:?}");
            assert!(d <= RECONNECT_MAX, "above 2s: {d:?}");
        }
        assert_eq!(cur, RECONNECT_MAX);
    }
}

//! Owner-only `0600` control socket server (`<run>/caps/spaces/<space>.sock`) and client.
//!
//! Wire framing matches `kleya_net::router::forward_capability_control` byte-for-byte:
//! 4-byte big-endian length prefix (`1..=FRAME_MAX`) followed by UTF-8 JSON for
//! [`SpaceIpcRequest`] / [`SpaceIpcResponse`].

use crate::{
    limits::{IPC_CONNECTIONS_MAX, IPC_TIMEOUT},
    service::SpaceDaemon,
};
use kleya_core::CapabilityName;
use kleya_ipc::{connect_verified, ensure_capability_socket_dir, PrivateUnixListener, FRAME_MAX};
use space_core::{
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse},
    Result, SpaceError,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::Semaphore,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

const CAPABILITY_SPACES: &str = "spaces";

fn ipc_io(msg: impl Into<String>) -> SpaceError {
    SpaceError::Io(std::io::Error::other(msg.into()))
}

/// Compute and ensure the `0700` parent directory for `<run>/caps/spaces/<space>.sock`.
pub fn ensure_control_socket_path(run_dir: &Path, space: &str) -> Result<PathBuf> {
    let cap = CapabilityName::new(CAPABILITY_SPACES).map_err(|e| ipc_io(e.to_string()))?;
    ensure_capability_socket_dir(run_dir, &cap, space).map_err(|e| ipc_io(e.to_string()))
}

/// Bind the owner-only `0600` capability control listener at `socket_path`.
pub fn bind_control_listener(socket_path: PathBuf) -> Result<PrivateUnixListener> {
    PrivateUnixListener::bind(socket_path).map_err(|e| ipc_io(e.to_string()))
}

/// Spawn the accept loop servicing `SpaceIpcRequest` frames until `shutdown` cancels.
#[must_use]
pub fn spawn_ipc_server(
    listener: PrivateUnixListener,
    daemon: Arc<SpaceDaemon>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let permits = Arc::new(Semaphore::new(IPC_CONNECTIONS_MAX));
    tokio::spawn(async move {
        loop {
            let permit = tokio::select! {
                () = shutdown.cancelled() => return,
                acquired = Arc::clone(&permits).acquire_owned() => match acquired {
                    Ok(p) => p,
                    Err(_) => return,
                },
            };
            let stream = tokio::select! {
                () = shutdown.cancelled() => return,
                accepted = listener.accept() => match accepted {
                    Ok(s) => s,
                    Err(e) => {
                        debug!(error = %e, "control socket accept error");
                        drop(permit);
                        continue;
                    }
                },
            };
            let daemon = Arc::clone(&daemon);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = serve_connection(stream, daemon, shutdown).await {
                    debug!(error = %e, "control socket connection closed");
                }
            });
        }
    })
}

async fn read_raw_frame(stream: &mut UnixStream) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(SpaceError::Io(e)),
    }
    let len =
        usize::try_from(u32::from_be_bytes(len_buf)).map_err(|_| SpaceError::PayloadTooLarge {
            kind: "IPC frame",
            bytes: usize::MAX,
            max: FRAME_MAX,
        })?;
    if len == 0 || len > FRAME_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "IPC frame",
            bytes: len,
            max: FRAME_MAX,
        });
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

async fn write_raw_frame(stream: &mut UnixStream, payload: &[u8]) -> Result<()> {
    if payload.is_empty() || payload.len() > FRAME_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "IPC frame",
            bytes: payload.len(),
            max: FRAME_MAX,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| SpaceError::PayloadTooLarge {
        kind: "IPC frame",
        bytes: payload.len(),
        max: FRAME_MAX,
    })?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await?;
    Ok(())
}

fn encode_response(resp: &SpaceIpcResponse) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(resp).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode SpaceIpcResponse: {e}"),
    })?;
    if bytes.len() <= FRAME_MAX {
        return Ok(bytes);
    }
    let fallback = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: format!(
            "response size {} exceeds IPC FRAME_MAX {FRAME_MAX}",
            bytes.len()
        ),
    };
    serde_json::to_vec(&fallback).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode fallback error response: {e}"),
    })
}

async fn serve_connection(
    mut stream: UnixStream,
    daemon: Arc<SpaceDaemon>,
    shutdown: CancellationToken,
) -> Result<()> {
    loop {
        let Some(raw) = tokio::time::timeout(IPC_TIMEOUT, read_raw_frame(&mut stream))
            .await
            .map_err(|_| {
                SpaceError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "IPC read timed out",
                ))
            })??
        else {
            return Ok(());
        };

        let (resp, should_exit) = match serde_json::from_slice::<SpaceIpcRequest>(&raw) {
            Ok(req) => daemon.handle_ipc(req).await,
            Err(e) => (
                SpaceIpcResponse::Error {
                    code: SpaceIpcErrorCode::Invalid,
                    reason: format!("invalid SpaceIpcRequest JSON: {e}"),
                },
                false,
            ),
        };
        let encoded = encode_response(&resp)?;
        tokio::time::timeout(IPC_TIMEOUT, write_raw_frame(&mut stream, &encoded))
            .await
            .map_err(|_| {
                SpaceError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "IPC write timed out",
                ))
            })??;
        if should_exit {
            shutdown.cancel();
            return Ok(());
        }
    }
}

/// Send one [`SpaceIpcRequest`] to a local `kleya-spaced` control socket and read its reply.
pub async fn ipc_request(
    socket_path: &Path,
    request: &SpaceIpcRequest,
) -> Result<SpaceIpcResponse> {
    request.validate()?;
    let payload = serde_json::to_vec(request).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode SpaceIpcRequest: {e}"),
    })?;
    if payload.len() > FRAME_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "IPC request",
            bytes: payload.len(),
            max: FRAME_MAX,
        });
    }
    tokio::time::timeout(IPC_TIMEOUT, async {
        let mut stream = connect_verified(socket_path)
            .await
            .map_err(|e| ipc_io(e.to_string()))?;
        write_raw_frame(&mut stream, &payload).await?;
        let reply = read_raw_frame(&mut stream)
            .await?
            .ok_or_else(|| ipc_io("control socket closed before reply"))?;
        let resp: SpaceIpcResponse =
            serde_json::from_slice(&reply).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode SpaceIpcResponse: {e}"),
            })?;
        resp.validate()?;
        Ok(resp)
    })
    .await
    .map_err(|_| {
        SpaceError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "IPC request timed out",
        ))
    })?
}

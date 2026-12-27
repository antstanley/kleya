//! The socket on which `kleyad` asks for the state of a unit or for a restart.

use super::{account::Account, refuse, Supervisor};
use crate::push::within;
use kleya_core::{
    limits::{SUPERVISE_CONNECTIONS_MAX, SUPERVISE_IO_SECONDS, SUPERVISE_LINE_BYTES_MAX},
    Result,
};
use kleya_ipc::supervise::{
    SuperviseReply, SuperviseRequest, SUPERVISE_SOCKET_NAME, SUPERVISE_VERSION,
};
use rustix::process::geteuid;
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{lchown, PermissionsExt as _},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};

const IO_LIMIT: Duration = Duration::from_secs(SUPERVISE_IO_SECONDS);
/// Pause after a connection that could not be accepted, for example for want of descriptors.
const ACCEPT_PAUSE: Duration = Duration::from_millis(200);

/// Listen in `dir`, which only root can change, so that no name in it can lead elsewhere. The
/// socket itself belongs to `account`.
pub(super) fn bind(dir: &Path, account: &Account) -> Result<UnixListener> {
    let path = dir.join(SUPERVISE_SOCKET_NAME);
    let cannot = |e: io::Error| refuse(format!("cannot listen on {}: {e}", path.display()));
    // One can be left from before a restart of the container.
    match fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(cannot(e)),
        _ => {}
    }
    let listener = UnixListener::bind(&path).map_err(cannot)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(cannot)?;
    if geteuid().is_root() {
        lchown(&path, Some(account.uid), Some(account.gid)).map_err(cannot)?;
    }
    Ok(listener)
}

/// Answer requests until the task is aborted.
pub(super) async fn serve(listener: UnixListener, supervisor: Arc<Supervisor>) {
    let places = Arc::new(Semaphore::new(SUPERVISE_CONNECTIONS_MAX));
    loop {
        let Ok(place) = Arc::clone(&places).acquire_owned().await else {
            return;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                let supervisor = Arc::clone(&supervisor);
                tokio::spawn(async move {
                    if let Err(error) = answer(stream, &supervisor).await {
                        tracing::debug!("a request to the supervisor has no answer: {error}");
                    }
                    drop(place);
                });
            }
            Err(error) => {
                tracing::warn!("cannot accept a request to the supervisor: {error}");
                tokio::time::sleep(ACCEPT_PAUSE).await;
            }
        }
    }
}

fn late() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, "the other side was too slow")
}

/// Answer the one request of a connection. A request that is not valid gets no answer.
async fn answer(mut stream: UnixStream, supervisor: &Supervisor) -> io::Result<()> {
    let peer = stream.peer_cred()?.uid();
    if peer != 0 && peer != supervisor.account.uid {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "another user"));
    }
    let line = within(IO_LIMIT, read_line(&mut stream))
        .await
        .ok_or_else(late)??;
    let request = SuperviseRequest::parse(&line).map_err(io::Error::other)?;
    let reply = SuperviseReply {
        version: SUPERVISE_VERSION,
        state: supervisor.answer(request).await,
    };
    let mut line = serde_json::to_vec(&reply)?;
    line.push(b'\n');
    assert!(line.len() <= SUPERVISE_LINE_BYTES_MAX);
    within(IO_LIMIT, stream.write_all(&line))
        .await
        .ok_or_else(late)?
}

/// Read one line of at most [`SUPERVISE_LINE_BYTES_MAX`] bytes with its line feed.
pub(crate) async fn read_line(stream: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut limited = BufReader::new(stream.take(SUPERVISE_LINE_BYTES_MAX as u64));
    limited.read_until(b'\n', &mut line).await?;
    assert!(line.len() <= SUPERVISE_LINE_BYTES_MAX);
    if line.last() != Some(&b'\n') {
        return Err(io::Error::other("the line is too long or has no end"));
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_line_has_a_largest_length() {
        for (length, valid) in [(1, true), (1_023, true), (1_024, true), (1_025, false)] {
            let mut text = vec![b'x'; length - 1];
            text.push(b'\n');
            let read = read_line(text.as_slice()).await;
            assert_eq!(read.is_ok(), valid, "{length}");
        }
        assert!(read_line(&b"no end"[..]).await.is_err());
        assert!(read_line(&b""[..]).await.is_err());
    }
}

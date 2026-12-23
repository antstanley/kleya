//! The local socket a mount is served on, and who owns the sockets that connect to it.

use async_trait::async_trait;
use space_core::{Result, SpaceError};
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
};
#[cfg(target_os = "linux")]
use tokio::net::{TcpListener, TcpStream};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{UnixListener, UnixStream},
};

/// Kind of local endpoint to serve a mount on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NfsEndpoint {
    /// `127.0.0.1` with a port chosen by the system. Only Linux tells an unprivileged server who
    /// owns the other end of a TCP connection.
    #[cfg(target_os = "linux")]
    LoopbackTcp,
    /// Unix stream socket at this path, whose directory must be private to its owner.
    UnixSocket(PathBuf),
}

/// Address of a running server, as the mount command needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NfsAddress {
    /// Loopback TCP address.
    #[cfg(target_os = "linux")]
    Tcp(SocketAddrV4),
    /// Path of a Unix stream socket.
    Unix(PathBuf),
}

/// Byte stream of one connection.
pub(crate) trait Stream: AsyncRead + AsyncWrite + Send + Unpin {
    /// Whether the other end is still the socket that connected.
    ///
    /// Once a TCP client has reset its connection, another socket can have the same address.
    /// Until then it cannot, so the socket table shows the client of an open connection.
    fn is_open(&self) -> bool {
        true
    }
}

impl Stream for UnixStream {}

#[cfg(target_os = "linux")]
impl Stream for TcpStream {
    fn is_open(&self) -> bool {
        self.peer_addr().is_ok()
    }
}

/// How to find out which user owns the connecting socket.
pub(crate) enum PeerSocket {
    /// Look up the row of this connection in the kernel's socket table.
    #[cfg(target_os = "linux")]
    Tcp {
        peer: SocketAddrV4,
        server: SocketAddrV4,
    },
    /// Answer of the kernel for a Unix socket.
    Unix(io::Result<u32>),
}

impl PeerSocket {
    pub(crate) async fn owner(self) -> io::Result<u32> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Tcp { peer, server } => crate::peer::tcp_table::socket_owner(peer, server).await,
            Self::Unix(uid) => std::future::ready(uid).await,
        }
    }
}

/// A connection that has not been read from yet.
pub(crate) struct Accepted {
    pub(crate) stream: Box<dyn Stream>,
    pub(crate) peer: PeerSocket,
}

/// Source of connections.
#[async_trait]
pub(crate) trait Incoming: Send {
    async fn accept(&mut self) -> io::Result<Accepted>;
}

#[cfg(target_os = "linux")]
struct TcpIncoming {
    listener: TcpListener,
    address: SocketAddrV4,
}

#[cfg(target_os = "linux")]
#[async_trait]
impl Incoming for TcpIncoming {
    async fn accept(&mut self) -> io::Result<Accepted> {
        let (stream, peer) = self.listener.accept().await?;
        let SocketAddr::V4(peer) = peer else {
            return Err(io::Error::other("connection from an IPv6 address"));
        };
        let _ = stream.set_nodelay(true);
        Ok(Accepted {
            stream: Box::new(stream),
            peer: PeerSocket::Tcp {
                peer,
                server: self.address,
            },
        })
    }
}

/// Unix listener that removes its socket when it is dropped.
struct UnixIncoming {
    listener: UnixListener,
    path: PathBuf,
}

impl Drop for UnixIncoming {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[async_trait]
impl Incoming for UnixIncoming {
    async fn accept(&mut self) -> io::Result<Accepted> {
        let (stream, _) = self.listener.accept().await?;
        let peer = PeerSocket::Unix(stream.peer_cred().map(|cred| cred.uid()));
        Ok(Accepted {
            stream: Box::new(stream),
            peer,
        })
    }
}

/// Start to listen at `endpoint`.
pub(crate) async fn listen(endpoint: NfsEndpoint) -> Result<(Box<dyn Incoming>, NfsAddress)> {
    match endpoint {
        #[cfg(target_os = "linux")]
        NfsEndpoint::LoopbackTcp => {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let SocketAddr::V4(address) = listener.local_addr()? else {
                return Err(SpaceError::Io(io::Error::other("not an IPv4 listener")));
            };
            assert!(address.ip().is_loopback());
            assert_ne!(address.port(), 0);
            let incoming = TcpIncoming { listener, address };
            Ok((Box::new(incoming), NfsAddress::Tcp(address)))
        }
        NfsEndpoint::UnixSocket(path) => {
            let listener = bind_private_socket(&path)?;
            let incoming = UnixIncoming {
                listener,
                path: path.clone(),
            };
            Ok((Box::new(incoming), NfsAddress::Unix(path)))
        }
    }
}

/// Bind a `0600` socket in a directory that only its owner can enter, replacing a stale socket.
fn bind_private_socket(path: &Path) -> Result<UnixListener> {
    let refuse = |what: &str| SpaceError::Validation {
        reason: format!("NFS socket '{}' {what}", path.display()),
    };
    let parent = path
        .parent()
        .ok_or_else(|| refuse("has no parent directory"))?;
    let dir = fs::symlink_metadata(parent)?;
    if !dir.is_dir() || dir.permissions().mode() & 0o077 != 0 {
        return Err(refuse("is not in a directory private to its owner"));
    }
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => return Err(refuse("would replace something that is not a socket")),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_reset_connection_does_not_count_as_open() {
        let (mut incoming, address) = listen(NfsEndpoint::LoopbackTcp).await.unwrap();
        let NfsAddress::Tcp(address) = address else {
            panic!("expected a TCP address");
        };
        let client = TcpStream::connect(address).await.unwrap();
        let open = incoming.accept().await.unwrap();
        assert!(open.stream.is_open());
        // Dropping a socket with unread data resets its connection.
        let mut stream = open.stream;
        tokio::io::AsyncWriteExt::write_all(&mut stream, b"unread")
            .await
            .unwrap();
        client.readable().await.unwrap();
        drop(client);
        assert!(!stream.is_open());
    }

    #[tokio::test]
    async fn a_socket_is_private_replaces_a_stale_one_and_disappears() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("docs.sock");
        let endpoint = NfsEndpoint::UnixSocket(path.clone());
        let (first, address) = listen(endpoint.clone()).await.unwrap();
        assert_eq!(address, NfsAddress::Unix(path.clone()));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // A socket that a crashed process left behind is still there.
        std::mem::forget(first);
        let (second, _) = listen(endpoint).await.unwrap();
        drop(second);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_shared_directory_or_another_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.sock");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&path, b"mine").unwrap();
        assert!(bind_private_socket(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"mine");
        fs::remove_file(&path).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o710)).unwrap();
        assert!(bind_private_socket(&path).is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(bind_private_socket(&path).is_ok());
    }
}

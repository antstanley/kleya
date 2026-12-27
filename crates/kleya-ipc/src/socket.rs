//! Safe-Rust owner-only `0600` Unix domain socket binding, peer-UID verification
//! (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS), and inherited-fd cleanup.

use crate::paths::{ensure_private_dir, socket_path_fits};
use crate::protocol::StreamClaimToken;
use kleya_core::{
    limits::{ACCEPT_RETRY_DELAY_MAX_MS, ACCEPT_RETRY_DELAY_MIN_MS},
    Error, Result,
};
use std::{
    fs,
    future::Future,
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

/// Upper fallback bound when `/dev/fd` cannot be read during startup descriptor cleanup.
const FD_SCAN_MAX: i32 = 4096;
const ACCEPT_RETRY_DELAY_MIN: Duration = Duration::from_millis(ACCEPT_RETRY_DELAY_MIN_MS);
const ACCEPT_RETRY_DELAY_MAX: Duration = Duration::from_millis(ACCEPT_RETRY_DELAY_MAX_MS);

fn io_err(msg: &str) -> Error {
    Error::Io(io::Error::other(msg))
}

/// Close every file descriptor above stderr (`fd > 2`) inherited from a parent process.
/// Call before creating any async runtime or opening daemon sockets.
pub fn close_inherited_fds() {
    let listed = fs::read_dir("/dev/fd")
        .or_else(|_| fs::read_dir("/proc/self/fd"))
        .ok()
        .map(|dir| {
            dir.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .collect::<Vec<i32>>()
        });
    for fd in listed.unwrap_or_else(|| (0..FD_SCAN_MAX).collect()) {
        if fd > 2 {
            let _ = nix::unistd::close(fd);
        }
    }
}

/// Limit with which the kernel makes no core dump at all, in bytes.
///
/// With 0, Linux still gives the memory to a program that `core_pattern` names, such as
/// `systemd-coredump`, and only that program decides what to keep. With 1 it starts none, and no
/// file is that small.
const NO_CORE_DUMP_BYTES: u64 = if cfg!(target_os = "linux") { 1 } else { 0 };

/// Keep the memory of this process, and of those that it starts, out of core dumps.
///
/// Call before a secret is read. A crash would otherwise write it to the disk.
#[allow(clippy::unnecessary_min_or_max)] // On macOS the constant is 0.
pub fn forbid_core_dumps() -> Result<()> {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    // Nobody can raise a limit of 0 again, and somebody has chosen it.
    let allowed = getrlimit(Resource::Core).maximum;
    let bytes = allowed.map_or(NO_CORE_DUMP_BYTES, |most| most.min(NO_CORE_DUMP_BYTES));
    let none = Rlimit {
        current: Some(bytes),
        maximum: Some(bytes),
    };
    setrlimit(Resource::Core, none).map_err(|errno| Error::Io(errno.into()))
}

/// Keep other programs of the same user from reading the memory of this process, and the memory
/// out of core dumps.
///
/// Programs that this process starts are not affected, unlike with [`forbid_core_dumps`]. Its own
/// files in `/proc` belong to root from now on. It can still use `/proc/self/fd` and
/// `/proc/self/exe` and read what everybody may read, but not `/proc/self/environ`, and write
/// nothing there. Only Linux has this; elsewhere nothing changes.
#[allow(clippy::unnecessary_wraps, clippy::missing_const_for_fn)] // On macOS.
pub fn hide_memory() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{set_dumpable_behavior, DumpableBehavior};
        set_dumpable_behavior(DumpableBehavior::NotDumpable)
            .map_err(|errno| Error::Io(errno.into()))?;
    }
    Ok(())
}

/// Verify that the connected Unix socket peer has the same effective UID as this process.
pub fn verify_peer_uid(stream: &UnixStream) -> Result<u32> {
    let cred = stream.peer_cred()?;
    let expected = rustix::process::geteuid().as_raw();
    let actual = cred.uid();
    if actual != expected {
        return Err(io_err("unexpected local socket peer UID"));
    }
    debug_assert_eq!(actual, expected);
    Ok(actual)
}

/// Owner-only (`0600`) Unix socket listener that enforces same-UID peer credentials
/// on every accepted connection and removes the socket path on drop.
pub struct PrivateUnixListener {
    listener: UnixListener,
    path: PathBuf,
}

impl PrivateUnixListener {
    /// Bind a new `0600` Unix socket at `path`, ensuring the parent directory is `0700`
    /// and owned by this user, and refusing to remove non-socket or foreign-owned files.
    pub fn bind(path: PathBuf) -> Result<Self> {
        if !socket_path_fits(&path) {
            return Err(io_err("unix socket path exceeds platform SUN_LEN"));
        }
        let parent = path
            .parent()
            .ok_or_else(|| io_err("unix socket path missing parent directory"))?;
        ensure_private_dir(parent)?;

        let uid = rustix::process::geteuid().as_raw();
        match path.symlink_metadata() {
            Ok(meta) if !meta.is_symlink() && meta.file_type().is_socket() && meta.uid() == uid => {
                fs::remove_file(&path)?;
            }
            Ok(_) => {
                return Err(io_err(
                    "refusing to replace non-socket, symlink, or foreign file at socket path",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let bound_meta = path.symlink_metadata()?;
        assert!(bound_meta.file_type().is_socket());
        assert_eq!(bound_meta.mode() & 0o077, 0);
        Ok(Self { listener, path })
    }

    /// Borrow the bound socket path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Accept the next same-UID peer connection, silently dropping peers that disconnect
    /// before credentials are read or that fail UID verification.
    ///
    /// A failed `accept` is logged and tried again after a pause, so a caller has no error to
    /// handle. Cancelling this future loses no client.
    pub async fn accept(&self) -> UnixStream {
        let accept = || async { Ok(self.listener.accept().await?.0) };
        accept_trusted(accept, |stream| verify_peer_uid(stream).is_ok()).await
    }
}

/// Call `accept` until it yields a stream that is `trusted`. Pauses after an error, twice as long
/// after each further one, up to [`ACCEPT_RETRY_DELAY_MAX`].
async fn accept_trusted<S, F: Future<Output = io::Result<S>>>(
    mut accept: impl FnMut() -> F,
    trusted: impl Fn(&S) -> bool,
) -> S {
    let mut pause = ACCEPT_RETRY_DELAY_MIN;
    loop {
        match accept().await {
            Ok(stream) if trusted(&stream) => return stream,
            Ok(_) => pause = ACCEPT_RETRY_DELAY_MIN,
            Err(error) => {
                let retry_ms = pause.as_millis();
                tracing::warn!(%error, retry_ms, "cannot accept a local client; trying again");
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(ACCEPT_RETRY_DELAY_MAX);
            }
        }
        debug_assert!(pause >= ACCEPT_RETRY_DELAY_MIN && pause <= ACCEPT_RETRY_DELAY_MAX);
    }
}

impl Drop for PrivateUnixListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Connect to an owner-only (`0600`) Unix socket and verify both socket metadata and peer UID.
pub async fn connect_verified(path: &Path) -> Result<UnixStream> {
    let meta = path.symlink_metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.is_symlink()
        || !meta.file_type().is_socket()
        || meta.uid() != uid
        || (meta.mode() & 0o077 != 0)
    {
        return Err(io_err("refusing to connect to untrusted unix socket"));
    }
    let stream = UnixStream::connect(path).await?;
    verify_peer_uid(&stream)?;
    Ok(stream)
}

/// Claim a single bridged QUIC stream on `kleyad-streams.sock` using its single-use
/// 32-byte [`StreamClaimToken`].
pub async fn claim_stream(streams_sock: &Path, token: &StreamClaimToken) -> Result<UnixStream> {
    let raw = token.to_bytes()?;
    let mut stream = connect_verified(streams_sock).await?;
    stream.write_all(&raw).await?;
    let ack = stream.read_u8().await?;
    if ack != 0 {
        return Err(io_err("stream claim token rejected or expired"));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn private_listener_enforces_0600_and_peer_uid() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("run");
        let sock_path = dir.join("kleyad.sock");
        let listener = PrivateUnixListener::bind(sock_path.clone())?;

        let meta = sock_path.symlink_metadata()?;
        assert_eq!(meta.mode() & 0o777, 0o600);

        let server = async {
            let mut s = listener.accept().await;
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await?;
            s.write_all(&buf).await?;
            Ok::<_, Error>(())
        };
        let client = async {
            let mut c = connect_verified(&sock_path).await?;
            c.write_all(b"ping").await?;
            let mut buf = [0u8; 4];
            c.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"ping");
            Ok::<_, Error>(())
        };
        tokio::try_join!(server, client)?;
        drop(listener);
        assert!(!sock_path.exists());
        Ok(())
    }

    #[test]
    fn bind_refuses_regular_file_at_socket_path() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("run");
        ensure_private_dir(&dir)?;
        let regular = dir.join("kleyad.sock");
        fs::write(&regular, b"not a socket")?;
        assert!(PrivateUnixListener::bind(regular).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn connect_verified_refuses_group_accessible_socket() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("run");
        let sock_path = dir.join("leaky.sock");
        let _listener = PrivateUnixListener::bind(sock_path.clone())?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o660))?;
        assert!(connect_verified(&sock_path).await.is_err());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_accepts_are_retried_after_growing_pauses() {
        // `None` is a failure, `Some(false)` a client of another user.
        let script = |failures: usize| {
            let failed = std::iter::repeat_n(None, failures);
            failed.chain([Some(false), None, Some(true)])
        };
        for (failures, waited_ms) in [(0, 50), (1, 100), (5, 1_600), (6, 2_600), (8, 4_600)] {
            let mut results = script(failures);
            let started = tokio::time::Instant::now();
            let accept = || {
                let next = results.next().unwrap();
                std::future::ready(next.ok_or_else(|| io::Error::other("no descriptors left")))
            };
            assert!(accept_trusted(accept, |own_user| *own_user).await);
            assert_eq!(
                started.elapsed().as_millis(),
                waited_ms,
                "{failures} failures"
            );
            assert_eq!(results.next(), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn accept_can_be_cancelled_during_the_pause_without_losing_a_client() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let path = tmp.path().join("run").join("kleyad.sock");
        let listener = PrivateUnixListener::bind(path.clone())?;
        let _client = UnixStream::connect(&path).await?;
        let failing = || async { Err::<UnixStream, _>(io::Error::other("no descriptors left")) };
        let paused = accept_trusted(failing, |_| true);
        let cut = tokio::time::timeout(ACCEPT_RETRY_DELAY_MIN / 2, paused).await;
        assert!(cut.is_err());
        let accepted = tokio::time::timeout(ACCEPT_RETRY_DELAY_MIN, listener.accept()).await;
        assert!(accepted.is_ok());
        Ok(())
    }
}

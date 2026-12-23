//! Binary pushes over an authenticated `kleya/core/1` session: the Node's receiver, shared by
//! `CoreFrame::InstallCore` and `CoreFrame::InstallCapability`, and the controller's sender.
//!
//! Neither end reads a whole binary into memory, and neither waits without a limit. What waits in
//! the connection is bounded by its flow-control windows.

use blake3::Hasher;
use kleya_core::{
    limits::{
        BINARY_PUSH_ACCEPT_SECONDS_MAX, BINARY_PUSH_BODY_SECONDS_MAX,
        BINARY_PUSH_EXCHANGE_SECONDS_MAX,
    },
    Blake3Digest, Error, Result,
};
use kleya_ipc::{
    protocol::CAPABILITY_BINARY_BYTES_MAX, verify_trusted_bin_dir, BusErrorCode, CoreFrame,
};
use kleya_net::{handshake::CoreControl, storage};
use std::{fmt, fs, future::Future, io, path::Path, pin::pin, time::Duration};
use tempfile::TempPath;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::Instant,
};

/// Result of a controller-initiated `kleya/core/1` request bridged over the local bus.
pub type CoreRpcResult<T> = std::result::Result<T, (BusErrorCode, String)>;

/// Controller: every frame without a binary, and a Node's answer after it stopped a body.
pub const CORE_RPC_TIMEOUT: Duration = Duration::from_secs(60);

const ACCEPT_LIMIT: Duration = Duration::from_secs(BINARY_PUSH_ACCEPT_SECONDS_MAX);
const BODY_LIMIT: Duration = Duration::from_secs(BINARY_PUSH_BODY_SECONDS_MAX);
const EXCHANGE_LIMIT: Duration = Duration::from_secs(BINARY_PUSH_EXCHANGE_SECONDS_MAX);

/// Bytes read, hashed and written at a time.
const CHUNK_BYTES: usize = 64 * 1024;
const STAGED_PREFIX: &str = ".kleyad-update-";

const _: () = assert!(CORE_RPC_TIMEOUT.as_secs() < BINARY_PUSH_EXCHANGE_SECONDS_MAX);
const _: () = assert!(CHUNK_BYTES == 65_536);

pub(crate) fn failure(reason: impl Into<String>) -> Error {
    Error::Io(io::Error::other(reason.into()))
}

/// Run `work` until `deadline`. Work that is only done at the deadline itself is too late.
pub(crate) async fn until<T>(deadline: Instant, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => None,
        done = work => Some(done),
    }
}

/// Run `work` for less than `limit`.
pub(crate) async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    assert!(!limit.is_zero());
    until(Instant::now() + limit, work).await
}

/// Flush a directory after a rename or removal in it. That has happened, so a failure is no
/// refusal.
pub(crate) fn flush_renamed(dir: &Path) {
    if let Err(error) = fs::File::open(dir).and_then(|d| d.sync_all()) {
        tracing::warn!(%error, dir = %dir.display(), "cannot flush a changed directory");
    }
}

/// Remove files that an interrupted push left in `dir`.
pub(crate) fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let staged = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGED_PREFIX));
        if staged && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Create an owner-only file in `dir` that is deleted unless it is renamed.
pub(crate) fn stage_in(dir: &Path) -> Result<tempfile::NamedTempFile> {
    Ok(tempfile::Builder::new()
        .prefix(STAGED_PREFIX)
        .tempfile_in(dir)?)
}

/// Receive the binary announced as `size` bytes with digest `blake3` into a new file in `dir`.
///
/// `arrival` yields the next unidirectional stream of the session. The returned file is closed,
/// flushed, owner-only and has the announced digest. On any failure nothing stays in `dir`.
pub async fn receive_binary<R, E>(
    arrival: impl Future<Output = std::result::Result<R, E>>,
    dir: &Path,
    size: u64,
    blake3: &Blake3Digest,
) -> Result<TempPath>
where
    R: AsyncRead + Unpin,
    E: fmt::Display,
{
    if size == 0 || size > CAPABILITY_BINARY_BYTES_MAX {
        return Err(failure("announced binary size is out of bounds"));
    }
    verify_trusted_bin_dir(dir)
        .map_err(|e| failure(format!("cannot install beside the executable: {e}")))?;
    let mut body = match within(ACCEPT_LIMIT, arrival).await {
        Some(Ok(stream)) => stream,
        Some(Err(e)) => return Err(failure(format!("binary stream was lost: {e}"))),
        None => return Err(failure("binary stream did not arrive in time")),
    };
    let (file, staged) = stage_in(dir)
        .map_err(|e| failure(format!("cannot stage the binary: {e}")))?
        .into_parts();
    let mut file = File::from_std(file);
    let digest = within(BODY_LIMIT, receive_body(&mut body, &mut file, size))
        .await
        .ok_or_else(|| failure("binary did not arrive in time"))??;
    if &digest != blake3 {
        return Err(failure(format!(
            "binary arrived with BLAKE3 {digest} where {blake3} was announced"
        )));
    }
    // An executable that is still open for writing cannot be run.
    drop(file.into_std().await);
    assert_eq!(fs::metadata(&staged)?.len(), size);
    Ok(staged)
}

/// Copy exactly `size` bytes and the end of the stream to `file`, and return their digest.
async fn receive_body<R: AsyncRead + Unpin>(
    body: &mut R,
    file: &mut File,
    size: u64,
) -> Result<Blake3Digest> {
    let mut hasher = Hasher::new();
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut received = 0u64;
    loop {
        let count = body
            .read(&mut chunk)
            .await
            .map_err(|e| failure(format!("binary stream was lost: {e}")))?;
        if count == 0 {
            break;
        }
        received += count as u64;
        if received > size {
            return Err(failure(format!(
                "binary is longer than the announced {size} bytes"
            )));
        }
        hasher.update(&chunk[..count]);
        file.write_all(&chunk[..count]).await?;
    }
    if received < size {
        return Err(failure(format!(
            "binary ended after {received} of {size} bytes"
        )));
    }
    file.flush().await?;
    file.sync_all().await?;
    assert_eq!(hasher.count(), size);
    Ok(Blake3Digest::from_bytes(hasher.finalize().as_bytes()))
}

/// Binary a controller streams from its file.
pub struct PushSource {
    file: File,
    size: u64,
}

impl PushSource {
    /// Open a regular file of 1 to [`CAPABILITY_BINARY_BYTES_MAX`] bytes.
    pub fn open(path: &Path) -> Result<Self> {
        let (file, size) = storage::open_bounded(path, CAPABILITY_BINARY_BYTES_MAX)?;
        if size == 0 {
            return Err(Error::ConfigInvalid {
                reason: "install binary must not be empty".into(),
            });
        }
        assert!(size <= CAPABILITY_BINARY_BYTES_MAX);
        Ok(Self {
            file: File::from_std(file),
            size,
        })
    }

    /// Length of the file when it was opened.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// Why a controller could not send a whole body.
#[derive(Debug)]
pub enum BodyFailure {
    /// The local file could not be read.
    Source(Error),
    /// The Node stopped the stream, or the connection was lost.
    Stream(Error),
}

/// Send `source` on the stream that `opening` yields and finish the stream.
pub async fn send_body<W, E>(
    opening: impl Future<Output = std::result::Result<W, E>>,
    mut source: PushSource,
) -> std::result::Result<(), BodyFailure>
where
    W: AsyncWrite + Unpin,
    E: fmt::Display,
{
    let lost = |e: io::Error| BodyFailure::Stream(failure(format!("binary stream ended: {e}")));
    let mut stream = opening
        .await
        .map_err(|e| BodyFailure::Stream(failure(format!("cannot open a binary stream: {e}"))))?;
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut left = source.size;
    while left > 0 {
        let want = usize::try_from(left).map_or(CHUNK_BYTES, |l| l.min(CHUNK_BYTES));
        let count = match source.file.read(&mut chunk[..want]).await {
            Ok(0) => {
                return Err(BodyFailure::Source(failure(
                    "install binary became shorter while it was sent",
                )))
            }
            Ok(count) => count,
            Err(e) => return Err(BodyFailure::Source(e.into())),
        };
        stream.write_all(&chunk[..count]).await.map_err(lost)?;
        assert!(count as u64 <= left);
        left -= count as u64;
    }
    stream.shutdown().await.map_err(lost)
}

/// The Node cannot have acted on the request.
fn unsent(reason: impl fmt::Display) -> (BusErrorCode, String) {
    (BusErrorCode::Io, reason.to_string())
}

/// The Node had the whole request and may have acted on it.
fn unanswered(reason: impl fmt::Display) -> (BusErrorCode, String) {
    (BusErrorCode::Stale, reason.to_string())
}

/// Send a frame that carries no binary, and return the Node's answer.
pub async fn request<W, R>(
    ch: &mut CoreControl<W, R>,
    frame: &CoreFrame,
) -> CoreRpcResult<CoreFrame>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    assert!(!frame.carries_binary());
    let deadline = Instant::now() + CORE_RPC_TIMEOUT;
    send_frame(deadline, ch, frame).await?;
    final_answer(deadline, ch.receive()).await
}

async fn send_frame<W, R>(
    deadline: Instant,
    ch: &mut CoreControl<W, R>,
    frame: &CoreFrame,
) -> CoreRpcResult<()>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    match until(deadline, ch.send(frame)).await {
        Some(sent) => sent.map_err(unsent),
        None => Err(unsent("kleya/core/1 request could not be sent in time")),
    }
}

async fn final_answer(
    deadline: Instant,
    answer: impl Future<Output = Result<CoreFrame>>,
) -> CoreRpcResult<CoreFrame> {
    match until(deadline, answer).await {
        Some(answer) => answer.map_err(unanswered),
        None => Err(unanswered("the Node did not answer in time")),
    }
}

/// Send a frame that announces a binary, then the binary with `body`, and return the Node's
/// answer. A Node may refuse before it has the whole body, so both are watched together.
pub async fn push<W, R>(
    ch: &mut CoreControl<W, R>,
    frame: &CoreFrame,
    body: impl Future<Output = std::result::Result<(), BodyFailure>>,
) -> CoreRpcResult<CoreFrame>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    assert!(frame.carries_binary());
    let deadline = Instant::now() + EXCHANGE_LIMIT;
    send_frame(deadline, ch, frame).await?;
    // One read, never restarted: a frame read that is dropped half way loses its bytes.
    let mut answer = pin!(ch.receive());
    let sent = tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            return Err(unsent("the binary could not be sent in time"));
        }
        early = &mut answer => return refusal(early),
        sent = body => sent,
    };
    match sent {
        Ok(()) => final_answer(deadline, answer).await,
        Err(BodyFailure::Source(e)) => Err(unsent(e)),
        Err(BodyFailure::Stream(e)) => {
            let deadline = deadline.min(Instant::now() + CORE_RPC_TIMEOUT);
            match until(deadline, answer).await {
                Some(Ok(reason)) => refusal(Ok(reason)),
                Some(Err(_)) | None => Err(unsent(e)),
            }
        }
    }
}

/// Interpret an answer that came before the Node had the whole body.
fn refusal(answer: Result<CoreFrame>) -> CoreRpcResult<CoreFrame> {
    match answer {
        Ok(refused @ CoreFrame::Error { .. }) => Ok(refused),
        Ok(_) => Err(unsent("the Node answered before it had the whole binary")),
        Err(e) => Err(unsent(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::CapabilityName;
    use kleya_ipc::{CoreErrorCode, RestartMode};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{duplex, split, DuplexStream, ReadHalf, WriteHalf};

    type Control = CoreControl<WriteHalf<DuplexStream>, ReadHalf<DuplexStream>>;

    fn control_pair() -> (Control, Control) {
        let (ours, theirs) = duplex(64 * 1024);
        let [ours, theirs] = [ours, theirs].map(|stream| {
            let (rx, tx) = split(stream);
            CoreControl { tx, rx }
        });
        (ours, theirs)
    }

    fn digest_of(bytes: &[u8]) -> Blake3Digest {
        Blake3Digest::from_bytes(blake3::hash(bytes).as_bytes())
    }

    fn install_frame() -> CoreFrame {
        CoreFrame::InstallCapability {
            capability: CapabilityName::new("nodes").unwrap(),
            size: 4,
            blake3: digest_of(b"body"),
            revision: "rev1".into(),
            restart_mode: RestartMode::StageOnly,
        }
    }

    fn refused() -> CoreFrame {
        CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "no space".into(),
        }
    }

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    fn arrival<R>(stream: R) -> std::future::Ready<io::Result<R>> {
        std::future::ready(Ok(stream))
    }

    fn private_dir() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    fn files_in(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[tokio::test]
    async fn receiver_keeps_only_the_announced_bytes() -> Result<()> {
        let tmp = private_dir()?;
        let body: Vec<u8> = (0..=255u8).cycle().take(3 * CHUNK_BYTES + 7).collect();
        let size = body.len() as u64;
        let digest = digest_of(&body);

        let staged = receive_binary(arrival(&body[..]), tmp.path(), size, &digest).await?;
        assert_eq!(fs::read(&staged)?, body);
        assert_eq!(fs::metadata(&staged)?.permissions().mode() & 0o777, 0o600);
        drop(staged);
        assert_eq!(files_in(tmp.path()), 0);

        let longer = [&body[..], b"x"].concat();
        let refusals = [
            (&body[..body.len() - 1], size, &digest, "ended after"),
            (&longer[..], size, &digest, "longer than"),
            (&body[..], size, &digest_of(b"other"), "BLAKE3"),
            (&body[..], 0, &digest, "out of bounds"),
            (
                &body[..],
                CAPABILITY_BINARY_BYTES_MAX + 1,
                &digest,
                "out of bounds",
            ),
        ];
        for (sent, size, digest, reason) in refusals {
            let error = receive_binary(arrival(sent), tmp.path(), size, digest)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason), "{error}");
            assert_eq!(files_in(tmp.path()), 0, "{reason}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn receiver_refuses_an_untrusted_directory_before_it_takes_the_stream() -> Result<()> {
        let tmp = private_dir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777))?;
        let never = std::future::pending::<io::Result<&[u8]>>();
        let error = receive_binary(never, tmp.path(), 4, &digest_of(b"body")).await;
        assert!(error.unwrap_err().to_string().contains("trusted bin_dir"));
        assert_eq!(files_in(tmp.path()), 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn receiver_limits_are_exclusive() -> Result<()> {
        let tmp = private_dir()?;
        let digest = digest_of(b"body");
        for (delay, passes) in [(29, true), (30, false), (31, false)] {
            let late = async move {
                tokio::time::sleep(seconds(delay)).await;
                io::Result::Ok(&b"body"[..])
            };
            let received = receive_binary(late, tmp.path(), 4, &digest).await;
            assert_eq!(received.is_ok(), passes, "stream after {delay} s");
            drop(received);
            assert_eq!(files_in(tmp.path()), 0);
        }
        for (delay, passes) in [(899, true), (900, false), (901, false)] {
            let (mut sender, stream) = duplex(16);
            let send = async move {
                sender.write_all(b"bod").await?;
                tokio::time::sleep(seconds(delay)).await;
                sender.write_all(b"y").await
            };
            let receive = receive_binary(arrival(stream), tmp.path(), 4, &digest);
            let (received, _) = tokio::join!(receive, send);
            assert_eq!(received.is_ok(), passes, "body after {delay} s");
            drop(received);
            assert_eq!(files_in(tmp.path()), 0);
        }
        Ok(())
    }

    /// Answer the first frame of `node` with `answer` after `delay`.
    async fn answer_after(mut node: Control, delay: u64, answer: CoreFrame) -> Control {
        let _ = node.receive().await;
        tokio::time::sleep(seconds(delay)).await;
        let _ = node.send(&answer).await;
        node
    }

    #[tokio::test(start_paused = true)]
    async fn controller_limits_are_exclusive_and_tell_what_the_node_has() {
        let frame = install_frame();
        for (delay, passes) in [(59, true), (60, false), (61, false)] {
            let (mut ours, node) = control_pair();
            let (reply, _node) = tokio::join!(
                request(&mut ours, &CoreFrame::Park),
                answer_after(node, delay, CoreFrame::Parked)
            );
            let expected = passes.then_some(CoreFrame::Parked);
            assert_eq!(reply.as_ref().ok(), expected.as_ref(), "{delay} s");
            assert_eq!(
                reply.err().map(|e| e.0),
                expired(passes, BusErrorCode::Stale)
            );
        }
        for (delay, passes) in [(1_019, true), (1_020, false), (1_021, false)] {
            let (mut ours, node) = control_pair();
            let (reply, _node) = tokio::join!(
                push(&mut ours, &frame, async { Ok(()) }),
                answer_after(node, delay, CoreFrame::Ok)
            );
            assert_eq!(reply.is_ok(), passes, "{delay} s");
            assert_eq!(
                reply.err().map(|e| e.0),
                expired(passes, BusErrorCode::Stale)
            );

            // Without an answer, the end of the body decides what the Node may have done.
            let (mut ours, _node) = control_pair();
            let body = async move {
                tokio::time::sleep(seconds(delay)).await;
                Ok(())
            };
            let (code, _) = push(&mut ours, &frame, body).await.unwrap_err();
            let sent = if passes {
                BusErrorCode::Stale
            } else {
                BusErrorCode::Io
            };
            assert_eq!(code, sent, "body sent after {delay} s");
        }
        for (delay, passes) in [(59, true), (60, false), (61, false)] {
            let (mut ours, node) = control_pair();
            let stopped = async { Err(BodyFailure::Stream(failure("stopped"))) };
            let (reply, _node) = tokio::join!(
                push(&mut ours, &frame, stopped),
                answer_after(node, delay, refused())
            );
            assert_eq!(reply.is_ok(), passes, "{delay} s");
            assert_eq!(reply.err().map(|e| e.0), expired(passes, BusErrorCode::Io));
        }
    }

    fn expired(passes: bool, code: BusErrorCode) -> Option<BusErrorCode> {
        (!passes).then_some(code)
    }

    #[tokio::test(start_paused = true)]
    async fn early_answer_counts_only_as_a_refusal() {
        let frame = install_frame();
        let (mut ours, node) = control_pair();
        let (reply, _node) = tokio::join!(
            push(&mut ours, &frame, std::future::pending()),
            answer_after(node, 1, refused())
        );
        assert_eq!(reply, Ok(refused()));

        let (mut ours, node) = control_pair();
        let (reply, _node) = tokio::join!(
            push(&mut ours, &frame, std::future::pending()),
            answer_after(node, 1, CoreFrame::Ok)
        );
        assert_eq!(reply.unwrap_err().0, BusErrorCode::Io);

        // A local file that cannot be read ends the push at once.
        let (mut ours, _node) = control_pair();
        let unreadable = async { Err(BodyFailure::Source(failure("gone"))) };
        let reply = push(&mut ours, &frame, unreadable).await;
        assert_eq!(reply.unwrap_err().0, BusErrorCode::Io);
    }

    #[tokio::test]
    async fn sender_sends_the_opened_length_and_reports_a_shorter_file() -> Result<()> {
        let tmp = private_dir()?;
        let path = tmp.path().join("binary");
        let bytes: Vec<u8> = (0..=255u8).cycle().take(2 * CHUNK_BYTES + 1).collect();
        fs::write(&path, &bytes)?;

        let source = PushSource::open(&path)?;
        assert_eq!(source.size(), bytes.len() as u64);
        let (stream, mut sink) = duplex(4 * CHUNK_BYTES);
        assert!(send_body(arrival(stream), source).await.is_ok());
        let mut sent = Vec::new();
        sink.read_to_end(&mut sent).await?;
        assert_eq!(sent, bytes);

        let source = PushSource::open(&path)?;
        fs::write(&path, b"short")?;
        let (stream, _sink) = duplex(4 * CHUNK_BYTES);
        let cut = send_body(arrival(stream), source).await;
        assert!(matches!(cut, Err(BodyFailure::Source(_))));

        fs::write(&path, b"")?;
        assert!(PushSource::open(&path).is_err());
        assert!(PushSource::open(tmp.path()).is_err());
        fs::File::create(&path)?.set_len(CAPABILITY_BINARY_BYTES_MAX)?;
        assert!(PushSource::open(&path).is_ok());
        fs::File::create(&path)?.set_len(CAPABILITY_BINARY_BYTES_MAX + 1)?;
        assert!(PushSource::open(&path).is_err());
        Ok(())
    }
}

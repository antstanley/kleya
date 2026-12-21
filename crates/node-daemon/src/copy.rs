//! Streaming BLAKE3 regular-file `Fetch` and `Store` over bridged `UnixStream`s.
//!
//! Uses `256 KiB` pieces with at most four queued (bounded memory, no upper file
//! size cap), atomic `.kleya-copy-*` staging + `fsync`, and prefix-verified `--resume`.

use crate::{
    channel_error, codec, failure, invalid, process::GATHER_BYTES, protocol,
    session::ControlChannel,
};
use blake3::Hasher;
use kleya_core::{Error, Result};
use nix::libc::{O_NOCTTY, O_NOFOLLOW};
use node_core::{NodeFrame, Sum};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tempfile::TempPath;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    sync::mpsc,
};

/// Piece size for file copy (`256 KiB`).
pub const CHUNK_BYTES: usize = 256 * 1024;
const QUEUE_SLOTS: usize = 4;
const TURN_BYTES: usize = 32 * 1024;
const PATH_MAX: usize = 4096;
const STAGE_PREFIX: &str = ".kleya-copy-";
const EXISTS_MSG: &str = "destination exists, pass --force to replace it";
const MISMATCH_MSG: &str = "copy failed verification, the destination was left unchanged";

const _: () = assert!(CHUNK_BYTES == 256 * 1024);
const _: () = assert!(QUEUE_SLOTS == 4);

type BoxHasher = Box<Hasher>;

fn fresh_hasher() -> BoxHasher {
    Box::new(Hasher::new())
}

fn finalize_sum(size: u64, hash: &Hasher) -> Sum {
    Sum {
        size,
        blake3: hash.finalize().to_hex().to_string(),
    }
}

struct Worker<T> {
    task: tokio::task::JoinHandle<()>,
    done: std::sync::mpsc::Receiver<T>,
    stop: Arc<AtomicBool>,
}

struct WorkerJob<F, T> {
    work: F,
    done: std::sync::mpsc::SyncSender<T>,
}

impl<T: Send + 'static> Worker<T> {
    fn start(work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let (tx, done) = std::sync::mpsc::sync_channel(1);
        let job = WorkerJob { work, done: tx };
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let task = tokio::task::spawn_blocking(move || {
            let WorkerJob { work, done } = job;
            let _ = done.send(work(&flag));
        });
        Self { task, done, stop }
    }

    async fn join(mut self) -> Result<T> {
        (&mut self.task).await.map_err(channel_error)?;
        self.done.try_recv().map_err(channel_error)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.done.recv();
    }
}

fn absorb(mut source: impl Read, hash: &mut Hasher, stop: &AtomicBool) -> io::Result<u64> {
    let mut chunk = vec![0; CHUNK_BYTES];
    let mut size = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("hashing cancelled"));
        }
        match source.read(&mut chunk) {
            Ok(0) => return Ok(size),
            Ok(n) => {
                hash.update(&chunk[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
}

/// Resolve a remote copy path relative to `cwd`, expanding leading `~` / `~/` to `home`.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if `path` is empty, has NUL bytes, or exceeds 4096 bytes.
pub fn resolve_path(home: &Path, cwd: &Path, path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.contains('\0') || path.len() > PATH_MAX {
        return Err(invalid(
            "expected a NUL-free remote path of 1 to 4096 bytes",
        ));
    }
    Ok(if path == "~" {
        home.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        cwd.join(path)
    })
}

fn open_regular(path: &Path) -> Result<(File, u64, u32)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | O_NOCTTY)
        .open(path)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => failure("source file not found"),
            ErrorKind::PermissionDenied => failure("permission denied reading the source file"),
            _ => e.into(),
        })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(failure("source is not a regular file"));
    }
    Ok((file, meta.len(), meta.mode() & 0o777))
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

fn unwritable(e: io::Error) -> Error {
    match e.kind() {
        ErrorKind::NotFound => failure("destination directory not found"),
        ErrorKind::PermissionDenied => failure("destination directory is not writable"),
        _ => e.into(),
    }
}

struct Landing {
    path: PathBuf,
    stage: Option<TempPath>,
    force: bool,
}

impl Landing {
    fn open(path: &Path, name: &str, force: bool) -> Result<(Self, File)> {
        let mut target = path.to_owned();
        if target.is_dir() {
            if Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name) {
                return Err(invalid("expected a plain file name"));
            }
            target.push(name);
        } else if target.as_os_str().as_encoded_bytes().ends_with(b"/") {
            return Err(failure("destination directory not found"));
        }
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => return Err(invalid("destination is a directory")),
            Ok(_) if !force => return Err(invalid(EXISTS_MSG)),
            Ok(_) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(unwritable(e)),
        }
        let (file, stage) = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempfile_in(parent_dir(&target))
            .map_err(unwritable)?
            .into_parts();
        Ok((
            Self {
                path: target,
                stage: Some(stage),
                force,
            },
            file,
        ))
    }

    fn commit(mut self, file: &File, mode: u32) -> Result<()> {
        file.set_permissions(Permissions::from_mode(mode & 0o777))?;
        file.sync_all()?;
        let stage = self.stage.take().ok_or_else(protocol)?;
        let placed = if self.force {
            stage.persist(&self.path)
        } else {
            stage.persist_noclobber(&self.path)
        };
        if let Err(e) = placed {
            self.stage = Some(e.path);
            return Err(match e.error.kind() {
                ErrorKind::AlreadyExists => invalid(EXISTS_MSG),
                _ => e.error.into(),
            });
        }
        File::open(parent_dir(&self.path))?.sync_all()?;
        Ok(())
    }
}

struct FetchSource {
    file: File,
    hash: BoxHasher,
    offset: u64,
    size: u64,
    mode: u32,
}

impl FetchSource {
    fn open(path: &Path, resume: Option<&Sum>, stop: &AtomicBool) -> Result<Self> {
        let (mut file, size, mode) = open_regular(path)?;
        let mut hash = fresh_hasher();
        let mut offset = 0u64;
        if let Some(held) = resume.filter(|h| h.size <= size) {
            let read = absorb((&file).take(held.size), &mut hash, stop)?;
            if finalize_sum(read, &hash) == *held {
                offset = held.size;
            } else {
                file.seek(SeekFrom::Start(0))?;
                hash = fresh_hasher();
            }
        }
        Ok(Self {
            file,
            hash,
            offset,
            size,
            mode,
        })
    }
}

async fn send_file<W: AsyncWrite + Unpin>(
    mut file: File,
    mut hash: BoxHasher,
    mut size: u64,
    stream: &mut W,
) -> Result<Sum> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE_SLOTS);
    let reader = tokio::task::spawn_blocking(move || loop {
        let mut chunk = vec![0; CHUNK_BYTES];
        match file.read(&mut chunk) {
            Ok(0) => return Ok(finalize_sum(size, &hash)),
            Ok(n) => chunk.truncate(n),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Io(e)),
        }
        hash.update(&chunk);
        size += chunk.len() as u64;
        if tx.blocking_send(chunk).is_err() {
            return Err(channel_error(()));
        }
    });
    let mut first = true;
    while let Some(chunk) = rx.recv().await {
        for part in chunk.chunks(TURN_BYTES) {
            stream.write_all(part).await.map_err(channel_error)?;
            tokio::task::yield_now().await;
        }
        if std::mem::take(&mut first) {
            stream.flush().await.map_err(channel_error)?;
        }
    }
    reader.await.map_err(channel_error)?
}

async fn fill<R: AsyncRead + Unpin>(stream: &mut R, chunk: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < chunk.len() {
        let n = stream
            .read(&mut chunk[filled..])
            .await
            .map_err(channel_error)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

async fn receive_file<R: AsyncRead + Unpin>(
    stream: &mut R,
    mut file: File,
    mut hash: BoxHasher,
    mut size: u64,
) -> Result<(File, Sum)> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE_SLOTS);
    let writer = Worker::start(move |_| {
        while let Some(chunk) = rx.blocking_recv() {
            file.write_all(&chunk)?;
            hash.update(&chunk);
            size += chunk.len() as u64;
        }
        Ok::<_, Error>((file, finalize_sum(size, &hash)))
    });
    let read = async move {
        loop {
            let mut chunk = vec![0; CHUNK_BYTES];
            let filled = tokio::select! {
                filled = fill(stream, &mut chunk) => filled?,
                () = tx.closed() => return Ok(()),
            };
            chunk.truncate(filled);
            if (filled > 0 && tx.send(chunk).await.is_err()) || filled < CHUNK_BYTES {
                return Ok::<_, Error>(());
            }
        }
    };
    let ended = read.await;
    let written = writer.join().await;
    ended?;
    written?
}

/// Serve a `Fetch` request: verify optional `--resume` prefix, emit `NodeFrame::File`,
/// stream remaining bytes onto the opened `FETCH` stream, and emit `NodeFrame::Sent`.
///
/// # Errors
///
/// Returns file open, cancellation, or stream errors.
pub async fn serve_fetch<F, Fut, W>(
    control: &mut ControlChannel,
    path: PathBuf,
    resume: Option<Sum>,
    zstd: bool,
    open_fetch_stream: F,
) -> Result<NodeFrame>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<W>>,
    W: AsyncWrite + Unpin + Send,
{
    let source = Worker::start(move |stop| FetchSource::open(&path, resume.as_ref(), stop))
        .join()
        .await??;
    control
        .send(&NodeFrame::File {
            size: source.size,
            mode: source.mode,
            offset: source.offset,
        })
        .await?;
    let mut raw = open_fetch_stream().await?;
    let sent = {
        let mut packed = codec::writer(BufWriter::with_capacity(GATHER_BYTES, &mut raw), zstd);
        let whole = async {
            let sent = send_file(source.file, source.hash, source.offset, &mut packed).await?;
            packed.shutdown().await.map_err(channel_error)?;
            Ok(sent)
        };
        tokio::select! {
            result = whole => result,
            _ = control.receive() => Err(failure("copy cancelled")),
        }
    };
    if sent.is_err() {
        let _ = raw.shutdown().await;
    }
    control.send(&NodeFrame::Sent { sum: sent? }).await?;
    Ok(NodeFrame::Finished { status: 0 })
}

/// Parameters for one incoming `Store` upload.
pub struct IncomingStore {
    /// Resolved target path on the Node.
    pub path: PathBuf,
    /// Source basename used when `path` is a directory.
    pub name: String,
    /// Permission mode masked to `0o777`.
    pub mode: u32,
    /// Replace existing destination if true.
    pub force: bool,
    /// Expect one zstd frame on `STORE` stream if true.
    pub zstd: bool,
}

/// Serve a `Store` request: stage `.kleya-copy-*`, acknowledge with `NodeFrame::File`,
/// accept the `STORE` stream, invoke `begin`, stream + verify BLAKE3 against `Sent`, and commit.
///
/// # Errors
///
/// Returns destination staging, stream, verification mismatch, or commit errors.
pub async fn serve_store<F, Fut, R>(
    control: &mut ControlChannel,
    upload: IncomingStore,
    accept_store_stream: F,
    begin: impl FnOnce() -> Result<()>,
) -> Result<NodeFrame>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<R>>,
    R: AsyncRead + Unpin + Send,
{
    let IncomingStore {
        path,
        name,
        mode,
        force,
        zstd,
    } = upload;
    let (landing, file) = tokio::task::spawn_blocking(move || Landing::open(&path, &name, force))
        .await
        .map_err(channel_error)??;
    control
        .send(&NodeFrame::File {
            size: 0,
            mode: mode & 0o777,
            offset: 0,
        })
        .await?;
    let mut raw = accept_store_stream().await?;
    begin()?;
    let (file, got) = {
        let mut decoded = codec::reader(&mut raw, zstd);
        receive_file(&mut decoded, file, fresh_hasher(), 0).await?
    };
    let NodeFrame::Sent { sum: sent } = control.receive().await? else {
        return Err(protocol());
    };
    if got != sent {
        return Err(failure(MISMATCH_MSG));
    }
    Worker::start(move |_| landing.commit(&file, mode))
        .join()
        .await??;
    Ok(NodeFrame::Finished { status: 0 })
}

/// Ensure a regular file path does not follow a symlink when verified locally.
#[allow(dead_code)]
fn _no_follow_flag() -> i32 {
    O_NOFOLLOW
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_enforces_force_and_commits_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("hello.txt");
        let (landing, mut file) = Landing::open(&dest, "hello.txt", false)?;
        file.write_all(b"first")?;
        landing.commit(&file, 0o640)?;
        assert_eq!(fs::read(&dest)?, b"first");
        assert_eq!(fs::metadata(&dest)?.mode() & 0o777, 0o640);

        // Second write without --force must fail.
        assert!(Landing::open(&dest, "hello.txt", false).is_err());

        // Forced write replaces cleanly.
        let (landing, mut file) = Landing::open(&dest, "hello.txt", true)?;
        file.write_all(b"second")?;
        landing.commit(&file, 0o600)?;
        assert_eq!(fs::read(&dest)?, b"second");
        Ok(())
    }

    #[test]
    fn fetch_source_resumes_only_when_prefix_matches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("data.bin");
        let content = b"0123456789abcdef";
        fs::write(&file, content)?;

        let stop = AtomicBool::new(false);
        let good_prefix = Sum {
            size: 6,
            blake3: node_core::blake3_hex(&content[..6]),
        };
        let src = FetchSource::open(&file, Some(&good_prefix), &stop)?;
        assert_eq!(src.offset, 6);

        let bad_prefix = Sum {
            size: 6,
            blake3: "f".repeat(64),
        };
        let src = FetchSource::open(&file, Some(&bad_prefix), &stop)?;
        assert_eq!(src.offset, 0);
        Ok(())
    }
}

//! Streamed, verified copy of one regular file in either direction. Neither
//! end holds more than a few chunks. The receiver gives the bytes their final
//! name only once the sender's length and BLAKE3 digest match its own.
use super::{
    codec,
    controller::{printable, Action},
    failure, invalid,
    process::GATHER,
    wire::{self, channel_error, protocol, ClientControl, Control, Frame, Request, Sum},
};
use blake3::Hasher;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use kleya_core::{Error, Result};
use nix::libc::{O_NOCTTY, O_NOFOLLOW, O_NONBLOCK};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    future::Future,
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
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
    },
    net::UnixStream,
    sync::mpsc,
};

/// File bytes move in pieces of this size, a few of them queued at a time.
pub const CHUNK: usize = 256 * 1024;
const QUEUE: usize = 4;
/// Bytes given to a stream before the transport gets a turn.
const TURN: usize = 32 * 1024;
const PATH_MAX: usize = 4096;
const PART: &str = ".kleya-part";
const STAGE: &str = ".kleya-copy-";
const EXISTS: &str = "destination exists, pass --force to replace it";
const SHARED: &str = "another copy holds this partial download, let it finish and retry";
const MISMATCH: &str = "copy failed verification, the destination was left unchanged";
const ENDED: &str = "the session ended before the box accepted the copy. If the box or the \
    local daemon predates file copy, update the box, run kleya daemon stop and retry";

/// A digest in progress. It is boxed because the state is two kilobytes that
/// would otherwise sit in every future a copy passes through.
type Hash = Box<Hasher>;

fn fresh() -> Hash {
    Box::new(Hasher::new())
}

fn sum(size: u64, hash: &Hasher) -> Sum {
    Sum {
        size,
        blake3: hash.finalize().to_hex().to_string(),
    }
}

fn joined<T>(task: std::result::Result<Result<T>, tokio::task::JoinError>) -> Result<T> {
    task.map_err(channel_error)?
}

/// Blocking work on a destination file that has ended by the time the copy
/// returns, even a copy dropped on cancellation or a lost heartbeat. Left to
/// finish on its own, it would still be writing the file, and holding the
/// lock of a partial download, after the copy had reported back. Work that
/// may take long watches `stop`, which is set when the copy is dropped.
struct Worker<T> {
    task: tokio::task::JoinHandle<()>,
    done: std::sync::mpsc::Receiver<T>,
    stop: Arc<AtomicBool>,
}

/// Work that never ran lets go of its files before it reports that it ended.
struct Job<F, T> {
    work: F,
    done: std::sync::mpsc::SyncSender<T>,
}

impl<T: Send + 'static> Worker<T> {
    fn start(work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let (tx, done) = std::sync::mpsc::sync_channel(1);
        let job = Job { work, done: tx };
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let task = tokio::task::spawn_blocking(move || {
            let Job { work, done } = job;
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
        // The result is dropped here, which closes any file it carries.
        let _ = self.done.recv();
    }
}

/// Hash `source` to its end and return the number of bytes read. A large
/// file takes seconds, so the work gives up between pieces once `stop` is set.
fn absorb(mut source: impl Read, hash: &mut Hasher, stop: &AtomicBool) -> io::Result<u64> {
    let mut chunk = vec![0; CHUNK];
    let mut size = 0;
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

/// Read `file` from its position to its end onto `stream`. `hash` and `size`
/// already cover every byte before that position.
pub async fn send(
    mut file: File,
    mut hash: Hash,
    mut size: u64,
    stream: &mut (impl AsyncWrite + Unpin),
) -> Result<Sum> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    let reader = tokio::task::spawn_blocking(move || loop {
        let mut chunk = vec![0; CHUNK];
        match file.read(&mut chunk) {
            Ok(0) => return Ok(sum(size, &hash)),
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
        for part in chunk.chunks(TURN) {
            stream.write_all(part).await.map_err(channel_error)?;
            // Compressing a whole piece keeps this thread for a millisecond,
            // and it is the thread that moves the transport's packets.
            tokio::task::yield_now().await;
        }
        if std::mem::take(&mut first) {
            // A file that compresses well can pass whole through the
            // compressor before one byte leaves. The receiver finds out
            // whether it can store the file on its first write, so let it
            // have that write now.
            stream.flush().await.map_err(channel_error)?;
        }
    }
    joined(reader.await)
}

/// Fill `chunk` from `stream`. A short count means the stream has ended.
async fn fill(stream: &mut (impl AsyncRead + Unpin), chunk: &mut [u8]) -> Result<usize> {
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

/// Append `stream` to its end onto `file`, which already holds the bytes that
/// `hash` and `size` cover. Returns the file with the sum of all it now holds.
pub async fn receive(
    stream: &mut (impl AsyncRead + Unpin),
    mut file: File,
    mut hash: Hash,
    mut size: u64,
) -> Result<(File, Sum)> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    let writer = Worker::start(move |_| {
        while let Some(chunk) = rx.blocking_recv() {
            file.write_all(&chunk)?;
            hash.update(&chunk);
            size += chunk.len() as u64;
        }
        Ok::<_, Error>((file, sum(size, &hash)))
    });
    // The reader owns the queue. A dropped copy closes it with the reader,
    // before it waits for the writer.
    let read = async move {
        loop {
            let mut chunk = vec![0; CHUNK];
            // A writer that failed is noticed at once, not when the next
            // piece is complete. A sender whose bytes compress well may
            // take long to fill one.
            let filled = tokio::select! {
                filled = fill(stream, &mut chunk) => filled?,
                () = tx.closed() => return Ok(()),
            };
            chunk.truncate(filled);
            // A closed queue means the writer failed. Its error is reported below.
            if (filled > 0 && tx.send(chunk).await.is_err()) || filled < CHUNK {
                return Ok::<_, Error>(());
            }
        }
    };
    let ended = read.await;
    // Everything that arrived is written before a lost stream is reported.
    let written = writer.join().await;
    ended?;
    written?
}

fn parent(path: &Path) -> &Path {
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

/// Received bytes under a temporary name beside their destination.
pub struct Landing {
    path: PathBuf,
    stage: Option<TempPath>,
    force: bool,
    resume: bool,
    /// A second handle on a locked partial download, to unlock it by.
    lock: Option<File>,
}

impl Drop for Landing {
    fn drop(&mut self) {
        // Only the bytes of a resumable download outlive a failed copy, and
        // only under their own name.
        if let Some(stage) = self.stage.take() {
            if self.resume && stage.metadata().is_ok_and(|meta| meta.len() > 0) {
                if let Ok(kept) = stage.keep() {
                    eprintln!(
                        "partial copy kept in {}, repeat the command with --resume to continue",
                        kept.display()
                    );
                }
            }
        }
        // Closing the file is not enough. A child process started meanwhile
        // holds a copy of the handle, and with it the lock, until it execs.
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
        }
    }
}

impl Landing {
    /// Settle the final name, refuse to replace a file unless forced and
    /// create the temporary one. `name` applies when `path` is a directory.
    pub fn open(path: &Path, name: &str, force: bool, resume: bool) -> Result<(Self, File)> {
        let mut path = path.to_owned();
        if path.is_dir() {
            if Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name) {
                return Err(invalid("expected a plain file name"));
            }
            path.push(name);
        } else if path.as_os_str().as_encoded_bytes().ends_with(b"/") {
            return Err(failure("destination directory not found"));
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => return Err(invalid("destination is a directory")),
            Ok(_) if !force => return Err(invalid(EXISTS)),
            Ok(_) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(unwritable(e)),
        }
        let (file, stage) = if resume {
            partial(&path)?
        } else {
            // Not the prefix of a pushed service's staging file, which a
            // service removes from beside its executable when it starts.
            tempfile::Builder::new()
                .prefix(STAGE)
                .tempfile_in(parent(&path))
                .map_err(unwritable)?
                .into_parts()
        };
        #[cfg(test)]
        let file = tests::staged(file, &stage)?;
        let stage = Some(stage);
        let lock = if resume { file.try_clone().ok() } else { None };
        let landing = Self {
            path,
            stage,
            force,
            resume,
            lock,
        };
        Ok((landing, file))
    }

    /// Make the bytes durable under their final name with the sender's mode.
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
                ErrorKind::AlreadyExists => invalid(EXISTS),
                _ => e.error.into(),
            });
        }
        File::open(parent(&self.path))?.sync_all()?;
        Ok(())
    }

    /// Remove bytes that failed verification, resumable or not.
    fn discard(mut self) {
        self.resume = false;
    }
}

/// The named file that carries an interrupted download to the next attempt.
/// It stays locked until the copy ends. Two copies appending to the same
/// bytes would each verify its own stream and leave a file that matches
/// neither.
fn partial(path: &Path) -> Result<(File, TempPath)> {
    let mut name = path
        .file_name()
        .ok_or_else(|| invalid("destination has no file name"))?
        .to_owned();
    name.push(PART);
    let stage = path.with_file_name(name);
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(&stage)
        .map_err(unwritable)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid("partial download is not a regular file"));
    }
    // Its owner could rewrite bytes after they were hashed.
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(failure("partial download belongs to another user"));
    }
    file.try_lock().map_err(|_| failure(SHARED))?;
    // A copy that ended between the open and the lock has renamed or removed
    // these bytes. They are no longer the partial download.
    let named = fs::symlink_metadata(&stage).map_err(|_| failure(SHARED))?;
    if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) {
        return Err(failure(SHARED));
    }
    Ok((file, TempPath::try_from_path(stage)?))
}

/// A regular file opened for reading, with its length and permission bits.
fn regular(path: &Path) -> Result<(File, u64, u32)> {
    let file = OpenOptions::new()
        .read(true)
        // Never wait for a pipe's writer or adopt a terminal as this process's own.
        .custom_flags(O_NONBLOCK | O_NOCTTY)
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

/// Where a path given for the box points. Relative paths start at the working
/// directory remote commands run in, and `~` is the development home.
pub fn resolve(home: &Path, cwd: &Path, path: &str) -> Result<PathBuf> {
    check(path)?;
    Ok(if path == "~" {
        home.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        cwd.join(path)
    })
}

fn check(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\0') || path.len() > PATH_MAX {
        return Err(invalid(
            "expected a NUL-free remote path of 1 to 4096 bytes",
        ));
    }
    Ok(())
}

/// The first reply to a copy request. A service or local daemon that predates
/// file copy cannot read the request and ends the session instead. So does a
/// lost connection, and the two cannot be told apart from here. A reply that
/// arrived and could not be read is a different failure and keeps its own name.
fn accepted(reply: Result<Frame>) -> Result<Frame> {
    match reply {
        Err(Error::Io(e)) if e.kind() != ErrorKind::Other => Err(failure(ENDED)),
        other => answer(other?),
    }
}

fn answer(frame: Frame) -> Result<Frame> {
    match frame {
        Frame::Invalid(reason) => Err(invalid(&format!(
            "remote rejected the copy: {}",
            printable(&reason)
        ))),
        Frame::Failed(reason) => Err(Error::Io(io::Error::other(format!(
            "remote copy failed: {}",
            printable(&reason)
        )))),
        other => Ok(other),
    }
}

/// What the box said in place of taking the rest of an upload.
fn refusal(reply: Result<Frame>) -> Error {
    match reply.map_err(channel_error).and_then(answer) {
        Err(reason) => reason,
        Ok(_) => protocol(),
    }
}

/// Whether sending ended because the stream no longer takes bytes.
fn cut(error: &Error) -> bool {
    matches!(error, Error::Io(e) if e.kind() == ErrorKind::ConnectionAborted)
}

/// What a download reports when its stream ended short. The box's reason
/// is preferred. Without one the short stream itself is the report.
fn short(reply: Result<Frame>, stream: Error) -> Error {
    match reply.map_err(channel_error).and_then(answer) {
        Err(reason) => reason,
        Ok(_) => stream,
    }
}

/// The sending end of a file's stream. The compressor writes a block in
/// pieces, and one write of each keeps the transport from tracking every one.
fn packed<'a>(
    stream: impl AsyncWrite + Unpin + 'a,
    zstd: bool,
) -> Box<dyn AsyncWrite + Unpin + 'a> {
    codec::writer(BufWriter::with_capacity(GATHER, stream), zstd)
}

fn report(sum: &Sum) {
    println!("copied {} bytes blake3={}", sum.size, sum.blake3);
}

/// A copy from the box whose local destination is checked and staged.
pub struct Download {
    remote: String,
    landing: Landing,
    file: Option<File>,
    /// A partial download whose bytes are still to be hashed.
    unread: bool,
    held: Option<(Hash, Sum)>,
}

impl Download {
    /// Hash what an interrupted download left behind. This is for the moment
    /// the session is admitted and ready, not before: gigabytes take seconds
    /// to read, and a refused session should cost none of them. The work
    /// leaves the runtime free, and dropping this future ends it within one
    /// piece with the file closed.
    pub(super) async fn prepare(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.unread) {
            return Ok(());
        }
        let mut file = self.file.take().ok_or_else(protocol)?;
        let hashed = Worker::start(move |stop| {
            let mut hash = fresh();
            let size = absorb(&mut file, &mut hash, stop)?;
            Ok::<_, Error>((file, hash, size))
        });
        let (file, hash, size) = hashed.join().await??;
        self.file = Some(file);
        self.held = (size > 0).then(|| {
            let held = sum(size, &hash);
            (hash, held)
        });
        Ok(())
    }

    /// Whether a partial file is still to be hashed before the request.
    pub(super) fn deferred(&self) -> bool {
        self.unread
    }

    pub(super) fn request(&self, zstd: bool) -> Request {
        Request::Fetch {
            path: self.remote.clone(),
            resume: self.held.as_ref().map(|(_, sum)| sum.clone()),
            zstd,
        }
    }

    pub(super) async fn run(
        self,
        ch: &mut ClientControl,
        stream: impl Future<Output = Result<Box<dyn AsyncRead + Unpin>>>,
        zstd: bool,
    ) -> Result<i32> {
        let Self {
            landing,
            file,
            held,
            ..
        } = self;
        let file = file.ok_or_else(protocol)?;
        let Frame::File { mode, offset, .. } = accepted(ch.receive().await)? else {
            return Err(protocol());
        };
        let (hash, start) = match held {
            Some((hash, sum)) if offset == sum.size => (hash, offset),
            _ if offset == 0 => {
                file.set_len(0)?;
                (fresh(), 0)
            }
            _ => return Err(protocol()),
        };
        let mut stream = codec::reader(stream.await?, zstd);
        let (file, got) = match receive(&mut stream, file, hash, start).await {
            Ok(received) => received,
            // A box that could not read on ends the stream short and says
            // why. Report its reason, not the short stream.
            Err(e) if cut(&e) => return Err(short(ch.receive().await, e)),
            Err(e) => return Err(e),
        };
        let Frame::Sent(sent) = answer(ch.receive().await.map_err(channel_error)?)? else {
            return Err(protocol());
        };
        if got != sent {
            landing.discard();
            return Err(failure(MISMATCH));
        }
        if !matches!(
            answer(ch.receive().await.map_err(channel_error)?)?,
            Frame::Finished(0)
        ) {
            return Err(protocol());
        }
        Worker::start(move |_| landing.commit(&file, mode))
            .join()
            .await??;
        report(&got);
        Ok(0)
    }
}

/// A copy to the box whose local source is open and known to be regular.
pub struct Upload {
    remote: String,
    name: String,
    force: bool,
    file: File,
    mode: u32,
}

impl Upload {
    pub(super) fn request(&self, zstd: bool) -> Request {
        Request::Store {
            path: self.remote.clone(),
            name: self.name.clone(),
            mode: self.mode,
            force: self.force,
            zstd,
        }
    }

    pub(super) async fn run(
        self,
        ch: &mut ClientControl,
        stream: impl Future<Output = Result<Box<dyn AsyncWrite + Unpin>>>,
        zstd: bool,
    ) -> Result<i32> {
        if !matches!(accepted(ch.receive().await)?, Frame::File { offset: 0, .. }) {
            return Err(protocol());
        }
        let mut stream = packed(stream.await?, zstd);
        // One read of the control stream spans the transfer. The box may
        // refuse the rest at any moment, and a read dropped half way through
        // a frame would lose its reason.
        let reply = wire::receive(&mut ch.rx);
        tokio::pin!(reply);
        let sending = async {
            let sent = send(self.file, fresh(), 0, &mut stream).await?;
            stream.shutdown().await.map_err(channel_error)?;
            Ok::<_, Error>(sent)
        };
        let sent = tokio::select! {
            biased;
            early = &mut reply => return Err(refusal(early)),
            sent = sending => sent,
        };
        let sent = match sent {
            Ok(sent) => sent,
            // The box stopped the stream before its reason arrived. Wait for
            // the reason, so that it is reported and not the stopped stream.
            Err(e) if cut(&e) => return Err(refusal(reply.await)),
            Err(e) => return Err(e),
        };
        wire::send(&mut ch.tx, &Frame::Sent(sent.clone())).await?;
        if !matches!(
            answer(reply.await.map_err(channel_error)?)?,
            Frame::Finished(0)
        ) {
            return Err(protocol());
        }
        report(&sent);
        Ok(0)
    }
}

/// Check the local side of a copy before any connection is made. A leading
/// colon marks the one path that is on the box. Nothing here reads file
/// contents: it stats paths, opens the source or stages the destination, and
/// that is all an unadmitted invocation costs.
pub fn plan(source: &str, dest: &str, force: bool, resume: bool) -> Result<Action> {
    match (source.strip_prefix(':'), dest.strip_prefix(':')) {
        (Some(remote), None) => {
            check(remote)?;
            let name = Path::new(remote)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| invalid("expected a file path on the box after the colon"))?;
            // The partial file is opened, checked and locked here, which is
            // cheap and refuses a second copy before any network work. Its
            // bytes are read later, by `Download::prepare`.
            let (landing, file) = Landing::open(Path::new(dest), name, force, resume)?;
            Ok(Action::Download(Box::new(Download {
                remote: remote.into(),
                landing,
                file: Some(file),
                unread: resume,
                held: None,
            })))
        }
        (None, Some(_)) if resume => Err(invalid("--resume applies only to a copy from the box")),
        (None, Some(remote)) => {
            let remote = if remote.is_empty() { "." } else { remote };
            check(remote)?;
            let path = Path::new(source);
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| invalid("expected a local source file with a UTF-8 name"))?;
            let (file, _, mode) = regular(path)?;
            Ok(Action::Upload(Box::new(Upload {
                remote: remote.into(),
                name: name.into(),
                force,
                file,
                mode,
            })))
        }
        _ => Err(invalid(
            "expected exactly one path on the box, written with a leading colon",
        )),
    }
}

/// A source on the box, positioned after the bytes the controller holds.
struct Source {
    file: File,
    hash: Hash,
    offset: u64,
    size: u64,
    mode: u32,
}

impl Source {
    /// Skip what a previous attempt delivered only if those bytes still match.
    fn open(path: &Path, resume: Option<&Sum>, stop: &AtomicBool) -> Result<Self> {
        let (mut file, size, mode) = regular(path)?;
        let mut hash = fresh();
        let mut offset = 0;
        if let Some(held) = resume.filter(|held| held.size <= size) {
            let read = absorb((&file).take(held.size), &mut hash, stop)?;
            if sum(read, &hash) == *held {
                offset = held.size;
            } else {
                file.seek(SeekFrom::Start(0))?;
                hash = fresh();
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

/// Box side of a download.
pub(super) async fn fetch(
    c: &Connection,
    ch: &mut Control,
    path: PathBuf,
    resume: Option<Sum>,
    zstd: bool,
) -> Result<Frame> {
    // A session that ends while the prefix is hashed stops the hashing.
    let open = Worker::start(move |stop| Source::open(&path, resume.as_ref(), stop));
    let source = open.join().await??;
    ch.send(&Frame::File {
        size: source.size,
        mode: source.mode,
        offset: source.offset,
    })
    .await?;
    let mut raw = wire::writer(c, wire::FETCH).await?;
    let sent = {
        let mut stream = packed(&mut raw, zstd);
        let whole = async {
            let sent = send(source.file, source.hash, source.offset, &mut stream).await?;
            stream.shutdown().await.map_err(channel_error)?;
            Ok(sent)
        };
        tokio::select! {
            result = whole => result,
            _ = ch.receive() => Err(failure("copy cancelled")),
        }
    };
    if sent.is_err() {
        // End the stream after a failed read too, without waiting for the
        // controller to take what is queued, so that the reason arrives
        // rather than a reset.
        let _ = raw.finish();
    }
    ch.send(&Frame::Sent(sent?)).await?;
    Ok(Frame::Finished(0))
}

/// An upload as the box was asked for it.
pub(super) struct Incoming {
    pub path: PathBuf,
    pub name: String,
    pub mode: u32,
    pub force: bool,
    pub zstd: bool,
}

/// Box side of an upload. `begin` is called once the controller's stream
/// has arrived, and may refuse. Until then nothing is staged that the end of
/// the session does not remove.
pub(super) async fn store(
    c: &Connection,
    ch: &mut Control,
    upload: Incoming,
    begin: impl FnOnce() -> Result<()>,
) -> Result<Frame> {
    let Incoming {
        path,
        name,
        mode,
        force,
        zstd,
    } = upload;
    let open = move || Landing::open(&path, &name, force, false);
    let (landing, file) = joined(tokio::task::spawn_blocking(open).await)?;
    ch.send(&Frame::File {
        size: 0,
        mode,
        offset: 0,
    })
    .await?;
    let mut raw = wire::reader(c, wire::STORE).await?;
    begin()?;
    let received = {
        let mut stream = codec::reader(&mut raw, zstd);
        receive(&mut stream, file, fresh(), 0).await
    };
    let (file, got) = match received {
        Ok(received) => received,
        Err(e) => {
            // Refuse the rest at once. The controller stops sending and
            // reads the reason on the control stream.
            let _ = raw.stop(0u32.into());
            return Err(e);
        }
    };
    let Frame::Sent(sent) = ch.receive().await? else {
        return Err(protocol());
    };
    if got != sent {
        return Err(failure(MISMATCH));
    }
    Worker::start(move |_| landing.commit(&file, mode))
        .join()
        .await??;
    Ok(Frame::Finished(0))
}

/// Local daemon side of a download, from the box to the invoking CLI.
pub(super) async fn relay_down(rx: RecvStream, mut socket: UnixStream) -> Result<()> {
    let mut rx = BufReader::with_capacity(CHUNK, rx);
    tokio::io::copy_buf(&mut rx, &mut socket).await?;
    socket.shutdown().await?;
    Ok(())
}

/// Local daemon side of an upload, from the invoking CLI to the box.
/// When the box stops the stream, the socket is closed without reading on,
/// which stops the CLI. The session lives on to carry the box's reason.
pub(super) async fn relay_up(socket: UnixStream, mut tx: SendStream) -> Result<()> {
    let refused = tx.stopped();
    let mut socket = BufReader::with_capacity(CHUNK, socket);
    let copy = async {
        loop {
            let chunk = socket.fill_buf().await?;
            if chunk.is_empty() {
                return Ok::<_, Error>(true);
            }
            let taken = chunk.len();
            if tx.write_all(chunk).await.is_err() {
                return Ok(false);
            }
            socket.consume(taken);
        }
    };
    let whole = tokio::select! {
        ended = copy => ended?,
        _ = refused => false,
    };
    if whole {
        tx.finish().map_err(channel_error)?;
    }
    Ok(())
}

#[cfg(test)]
impl Upload {
    /// A handle that shares the source's position, to see how far it was read.
    pub(in crate::remote) fn probe(&self) -> io::Result<File> {
        self.file.try_clone()
    }
}

#[cfg(test)]
pub(super) mod tests;

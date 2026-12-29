//! `kleya space artifact`: files in `artifacts/` that appear there complete or not at all.

mod inside;

use super::{
    access::INTERRUPTED, check_has_files, map_space_err, map_space_ipc_error, mounted_space_root,
    send_local_space_ipc,
};
use crate::{caller::Kleya, clap_args::SpaceArtifactCommand, envelope::print_json_list, output};
use inside::Root;
use kleya_core::{
    limits::{ARTIFACT_INTERRUPT_SECONDS_MAX, ARTIFACT_UNSTORED_BYTES_MAX, STREAM_COPY_BUF_BYTES},
    Error, Result,
};
use rustix::fs::OFlags;
use space_core::{
    artifacts::{
        validate_artifact_key, validate_new_artifact_key, ArtifactEntry, ARTIFACTS_DIR,
        STAGED_ARTIFACT_PREFIX,
    },
    limits::{ARTIFACT_STAGED_AGE_MAX_SECONDS, IPC_VERSION_V1},
    model::{SpaceIpcRequest, SpaceIpcResponse},
};
use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempPath;
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

/// Beginning of the name of a file that `get` has not finished.
const FETCHED_PREFIX: &str = ".kleya-get-";
/// Random characters that end the name of an unfinished file.
const STAGED_SUFFIX_CHARS: usize = 6;
const INTERRUPT_LIMIT: Duration = Duration::from_secs(ARTIFACT_INTERRUPT_SECONDS_MAX);

pub(super) async fn run(action: SpaceArtifactCommand, cancel: &CancellationToken) -> Result<i32> {
    let cancel = &cancelled_by_terminate(cancel);
    match action {
        SpaceArtifactCommand::Publish { name, file, key } => {
            let key = key.map_or_else(|| name_of(&file), Ok)?;
            validate_new_artifact_key(&key).map_err(map_space_err)?;
            let artifacts = mounted_space_root(&name, cancel).await?.join(ARTIFACTS_DIR);
            let done = format!("published {ARTIFACTS_DIR}/{key}");
            in_thread(cancel, INTERRUPT_LIMIT, done, move |cancel| {
                publish(&artifacts, &file, &key, cancel)
            })
            .await
        }
        SpaceArtifactCommand::List { name, json } => {
            check_has_files(&name, cancel).await?;
            let files = tokio::select! {
                files = list(&name) => files?,
                () = cancel.cancelled() => return Ok(INTERRUPTED),
            };
            show(&name, &files, json)?;
            Ok(0)
        }
        SpaceArtifactCommand::Get { name, key, dest } => {
            validate_artifact_key(&key).map_err(map_space_err)?;
            let artifacts = mounted_space_root(&name, cancel).await?.join(ARTIFACTS_DIR);
            let done = format!("fetched {ARTIFACTS_DIR}/{key} -> {}", dest.display());
            // Nothing has to be removed there, and nobody may ever read from a pipe.
            let limit = if is_stream(&dest) {
                Duration::ZERO
            } else {
                INTERRUPT_LIMIT
            };
            in_thread(cancel, limit, done, move |cancel| {
                get(&artifacts, &key, &dest, cancel)
            })
            .await
        }
    }
}

/// Token that SIGTERM cancels too, so that a copy that is told to end leaves no file either.
fn cancelled_by_terminate(cancel: &CancellationToken) -> CancellationToken {
    let either = cancel.child_token();
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        return either;
    };
    let cancelled = either.clone();
    tokio::spawn(async move {
        if terminate.recv().await.is_some() {
            tracing::warn!("SIGTERM received; cancelling outstanding work");
            cancelled.cancel();
        }
    });
    either
}

/// Copy files in a thread, so that an interrupt is noticed meanwhile. After one, the thread has
/// until `limit` to remove what it leaves unfinished. It may wait for a daemon that is gone.
async fn in_thread(
    cancel: &CancellationToken,
    limit: Duration,
    done: String,
    copy: impl FnOnce(&CancellationToken) -> Result<Copied> + Send + 'static,
) -> Result<i32> {
    let for_copy = cancel.clone();
    let copied = tokio::task::spawn_blocking(move || copy(&for_copy));
    let is_late = async {
        cancel.cancelled().await;
        tokio::time::sleep(limit).await;
    };
    let copied = tokio::select! {
        biased;
        copied = copied => copied.map_err(io::Error::other)??,
        () = is_late => {
            if !limit.is_zero() {
                output::hint(
                    "the copy waits for kleya-spaced, which does not answer, and can leave a \
                     hidden file",
                );
            }
            Copied::Interrupted
        }
    };
    match copied {
        Copied::Whole => {
            output::line(done)?;
            Ok(0)
        }
        Copied::Interrupted => Ok(INTERRUPTED),
    }
}

/// How a copy ended. After an interrupt, nothing has changed.
#[derive(Debug, PartialEq, Eq)]
enum Copied {
    Whole,
    Interrupted,
}

fn failed(what: &str, path: &Path, err: &io::Error) -> Error {
    let text = format!("cannot {what} '{}': {err}", path.display());
    Error::Io(io::Error::new(err.kind(), text))
}

fn refused(reason: String) -> Error {
    Error::ConfigInvalid { reason }
}

/// Key of a file for which none is given.
fn name_of(file: &Path) -> Result<String> {
    let name = file.file_name().and_then(|name| name.to_str());
    name.map(str::to_owned).ok_or_else(|| {
        refused(format!(
            "'{}' has no name that can be a key; give one with --key",
            file.display()
        ))
    })
}

/// Write `source` to a new file in `artifacts`, and give it its key once it is complete.
fn publish(
    artifacts: &Path,
    source: &Path,
    key: &str,
    cancel: &CancellationToken,
) -> Result<Copied> {
    let root = Root::new(artifacts)?;
    // Do not copy all of it first.
    check_no_dir(&root.path().join(key), false)?;
    let from = Source::open(source)?;
    remove_abandoned(root.path(), SystemTime::now());
    let Some(staged) = stage(from, root.path(), STAGED_ARTIFACT_PREFIX, cancel)? else {
        return Ok(Copied::Interrupted);
    };
    root.rename_to(&staged.path, key)?;
    staged.keep()?;
    Ok(Copied::Whole)
}

/// Refuse a directory as the place for a file.
fn check_no_dir(path: &Path, follow: bool) -> Result<()> {
    let found = if follow {
        path.metadata()
    } else {
        path.symlink_metadata()
    };
    if found.is_ok_and(|meta| meta.is_dir()) {
        return Err(refused(format!("'{}' is a directory", path.display())));
    }
    Ok(())
}

/// Open a file to read it. A pipe that has just taken its place is not waited for.
fn open_at_once(path: &Path) -> io::Result<File> {
    let flags = OFlags::NONBLOCK.bits().cast_signed();
    File::options().read(true).custom_flags(flags).open(path)
}

/// Remove files that a `publish` has left which was killed. One that goes on has locked its file,
/// however long ago it has written to it, and whatever has happened to the clock.
fn remove_abandoned(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_staged = name.to_str().is_some_and(is_staged_name)
            && entry.file_type().is_ok_and(|kind| kind.is_file());
        if !is_staged || !is_abandoned(&entry.path(), now) {
            continue;
        }
        if let Err(err) = fs::remove_file(entry.path()) {
            tracing::debug!(path = %entry.path().display(), error = %err, "left in place");
        }
    }
}

/// Whether `publish` has made up this name. A program can use the prefix for something else.
fn is_staged_name(name: &str) -> bool {
    name.strip_prefix(STAGED_ARTIFACT_PREFIX)
        .is_some_and(|rest| {
            rest.len() == STAGED_SUFFIX_CHARS && rest.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

/// Whether nobody has written to the file for a day, and nobody goes on with it.
fn is_abandoned(path: &Path, now: SystemTime) -> bool {
    let Ok(file) = open_at_once(path) else {
        return false;
    };
    // The clock can have been set back since the last write.
    let written = file.metadata().and_then(|meta| meta.modified()).ok();
    let age = written.and_then(|written| now.duration_since(written).ok());
    let limit = Duration::from_secs(ARTIFACT_STAGED_AGE_MAX_SECONDS);
    age.is_some_and(|age| age >= limit) && file.try_lock().is_ok()
}

/// A copy that has no name of its own yet. Without one it is removed when it is dropped.
struct Staged {
    // Closed first: an NFS client only renames a file that is removed while it is open. Until
    // then it is locked.
    file: File,
    path: TempPath,
}

impl Staged {
    fn new(dir: &Path, prefix: &str) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        let builder = builder.prefix(prefix).rand_bytes(STAGED_SUFFIX_CHARS);
        let (file, path) = builder.tempfile_in(dir)?.into_parts();
        // Without locks nothing is ever taken for abandoned.
        let _ = file.lock();
        Ok(Self { file, path })
    }

    /// Leave the file alone, which has been renamed.
    fn keep(self) -> Result<()> {
        let path = self.path.to_path_buf();
        let kept = self.path.keep();
        kept.map_err(|err| failed("keep", &path, &err.error))?;
        Ok(())
    }
}

/// What shows that the content of a file has changed: its length and the time of its last write.
type Version = (u64, i64, i64);

/// A regular file that is open to be copied.
struct Source {
    file: File,
    path: PathBuf,
    /// When it was opened.
    version: Version,
}

impl Source {
    /// Open the file at `path`, and nothing that would have to be waited for.
    fn open(path: &Path) -> Result<Self> {
        let is_file = fs::metadata(path).map(|meta| meta.is_file());
        if !is_file.map_err(|err| failed("read", path, &err))? {
            return Err(refused(format!("'{}' is not a file", path.display())));
        }
        let file = open_at_once(path).map_err(|err| failed("read", path, &err))?;
        Self::new(file, path)
    }

    fn new(file: File, path: &Path) -> Result<Self> {
        let meta = file.metadata().map_err(|err| failed("read", path, &err))?;
        if !meta.is_file() {
            return Err(refused(format!("'{}' is not a file", path.display())));
        }
        Ok(Self {
            file,
            path: path.to_owned(),
            version: (meta.len(), meta.mtime(), meta.mtime_nsec()),
        })
    }

    /// Fail if the content has changed since the file was opened. What was read of it may then
    /// belong to no version that there ever was.
    fn check_unchanged(&self) -> Result<()> {
        let meta = self.file.metadata();
        let meta = meta.map_err(|err| failed("read", &self.path, &err))?;
        if (meta.len(), meta.mtime(), meta.mtime_nsec()) != self.version {
            let changed = io::Error::other("it has changed meanwhile");
            return Err(failed("copy", &self.path, &changed));
        }
        Ok(())
    }
}

/// Copy a file to a new one in `dir`, and return that once its content is stored. `None` means
/// that an interrupt came first.
fn stage(
    mut from: Source,
    dir: &Path,
    prefix: &str,
    cancel: &CancellationToken,
) -> Result<Option<Staged>> {
    let mut to = Staged::new(dir, prefix).map_err(|err| failed("write to", dir, &err))?;
    let Some(len) = copy(&mut from, &mut to.file, cancel, dir)? else {
        return Ok(None);
    };
    finish(&from.file, &to.file, len).map_err(|err| failed("write to", dir, &err))?;
    from.check_unchanged()?;
    Ok(Some(to))
}

/// Copy all of `from`, and return its length.
fn copy(
    from: &mut Source,
    to: &mut File,
    cancel: &CancellationToken,
    dir: &Path,
) -> Result<Option<u64>> {
    let mut buffer = vec![0; STREAM_COPY_BUF_BYTES];
    // A pipe or device cannot be asked to store anything.
    let stores = to.metadata().is_ok_and(|meta| meta.is_file());
    let (mut copied, mut unstored) = (0, 0);
    while !cancel.is_cancelled() {
        let read = match from.file.read(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            read => read.map_err(|err| failed("read", &from.path, &err))?,
        };
        if read == 0 {
            return Ok(Some(copied));
        }
        to.write_all(&buffer[..read])
            .map_err(|err| failed("write to", dir, &err))?;
        copied += read as u64;
        unstored += read as u64;
        if stores && unstored >= ARTIFACT_UNSTORED_BYTES_MAX {
            to.sync_data()
                .map_err(|err| failed("write to", dir, &err))?;
            unstored = 0;
        }
    }
    Ok(None)
}

/// Give the copy its mode, and have it stored. A full disk can become known only here.
fn finish(from: &File, to: &File, len: u64) -> io::Result<()> {
    to.set_permissions(from.metadata()?.permissions())?;
    to.sync_all()?;
    let stored = to.metadata()?.len();
    if stored != len {
        let text = format!("it has {stored} bytes after {len} were written");
        return Err(io::Error::other(text));
    }
    Ok(())
}

/// Whether `dest` takes content as it comes, like a pipe or device.
fn is_stream(dest: &Path) -> bool {
    fs::metadata(dest).is_ok_and(|meta| !meta.is_file() && !meta.is_dir())
}

/// Copy an artifact to `dest`, which has all of it or stays as it was.
fn get(artifacts: &Path, key: &str, dest: &Path, cancel: &CancellationToken) -> Result<Copied> {
    let root = Root::new(artifacts)?;
    let mut from = Source::new(root.open_file(key)?, &root.path().join(key))?;
    if is_stream(dest) {
        let mut to = File::options()
            .write(true)
            .open(dest)
            .map_err(|err| failed("write to", dest, &err))?;
        let copied = copy(&mut from, &mut to, cancel, dest)?;
        return Ok(copied.map_or(Copied::Interrupted, |_| Copied::Whole));
    }
    check_no_dir(dest, true)?;
    // A link stays one.
    let dest = dest.canonicalize().unwrap_or_else(|_| dest.to_owned());
    let dir = dest.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir = dir.unwrap_or(Path::new("."));
    let Some(staged) = stage(from, dir, FETCHED_PREFIX, cancel)? else {
        return Ok(Copied::Interrupted);
    };
    fs::rename(&staged.path, &dest).map_err(|err| failed("write to", &dest, &err))?;
    staged.keep()?;
    Ok(Copied::Whole)
}

/// Every file in `artifacts/`, in the order of its path.
///
/// The daemon says which are published. The mount cannot: an NFS client goes on for some time by
/// what it knew of a file.
async fn list(space: &str) -> Result<Vec<ArtifactEntry>> {
    let mut found: Vec<ArtifactEntry> = Vec::new();
    loop {
        let request = SpaceIpcRequest::ListArtifacts {
            ipc_version: IPC_VERSION_V1,
            after: found.last().map(|last| last.key.clone()),
        };
        match send_local_space_ipc(space, &request).await? {
            SpaceIpcResponse::Artifacts { artifacts, more } => {
                found.extend(artifacts);
                if !more {
                    break;
                }
            }
            SpaceIpcResponse::Error { code, reason } => {
                return Err(map_space_ipc_error(code, space, None, reason));
            }
            _ => {
                return Err(Error::Io(io::Error::other(
                    "unexpected answer to a listing",
                )))
            }
        }
    }
    found.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    Ok(found)
}

/// Print the published files, and name on stderr what is not published.
fn show(space: &str, files: &[ArtifactEntry], json: bool) -> Result<()> {
    let published = files.iter().filter(|file| file.published);
    if json {
        let items: Vec<serde_json::Value> = published
            .map(|file| serde_json::json!({ "key": file.key }))
            .collect();
        print_json_list(&items)?;
    } else {
        for file in published {
            output::line(&file.key)?;
        }
    }
    let mut others = files.iter().filter(|file| !file.published);
    if let Some(first) = others.next() {
        let more = match others.count() {
            0 => "is".to_owned(),
            more => format!("and {more} more are"),
        };
        output::hint(format_args!(
            "'{ARTIFACTS_DIR}/{}' {more} not published, because a program wrote to that path \
             directly; use: {Kleya} space artifact publish {space} <FILE> --key <KEY>",
            first.key
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;

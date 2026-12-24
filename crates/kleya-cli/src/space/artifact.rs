//! `kleya space artifact`: files in `artifacts/` that appear there complete or not at all.

use super::{
    access::INTERRUPTED, map_space_err, map_space_ipc_error, mounted_space_root,
    send_local_space_ipc,
};
use crate::{clap_args::SpaceArtifactCommand, envelope::print_json_list, output};
use kleya_core::{
    limits::{ARTIFACT_UNSTORED_BYTES_MAX, STREAM_COPY_BUF_BYTES},
    Error, Result,
};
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
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempPath;
use tokio_util::sync::CancellationToken;

/// Beginning of the name of a file that `get` has not finished.
const FETCHED_PREFIX: &str = ".kleya-get-";

pub(super) async fn run(action: SpaceArtifactCommand, cancel: &CancellationToken) -> Result<i32> {
    match action {
        SpaceArtifactCommand::Publish { name, file, key } => {
            let key = key.map_or_else(|| name_of(&file), Ok)?;
            validate_new_artifact_key(&key).map_err(map_space_err)?;
            let artifacts = mounted_space_root(&name).await?.join(ARTIFACTS_DIR);
            let done = format!("published {ARTIFACTS_DIR}/{key}");
            in_thread(cancel, done, move |cancel| {
                publish(&artifacts, &file, &key, cancel)
            })
            .await
        }
        SpaceArtifactCommand::List { name, json } => {
            mounted_space_root(&name).await?;
            show(&name, &list(&name).await?, json)?;
            Ok(0)
        }
        SpaceArtifactCommand::Get { name, key, dest } => {
            validate_artifact_key(&key).map_err(map_space_err)?;
            let artifacts = mounted_space_root(&name).await?.join(ARTIFACTS_DIR);
            let done = format!("fetched {ARTIFACTS_DIR}/{key} -> {}", dest.display());
            in_thread(cancel, done, move |cancel| {
                get(&artifacts, &key, &dest, cancel)
            })
            .await
        }
    }
}

/// Copy files in a thread, so that an interrupt is noticed meanwhile, and wait until the thread
/// has removed what it leaves unfinished.
async fn in_thread(
    cancel: &CancellationToken,
    done: String,
    copy: impl FnOnce(&CancellationToken) -> Result<Copied> + Send + 'static,
) -> Result<i32> {
    let cancel = cancel.clone();
    let copied = tokio::task::spawn_blocking(move || copy(&cancel)).await;
    match copied.map_err(io::Error::other)?? {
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
    let root = artifacts
        .canonicalize()
        .map_err(|err| failed("open", artifacts, &err))?;
    remove_abandoned(&root, SystemTime::now());
    let Some(staged) = stage(source, &root, STAGED_ARTIFACT_PREFIX, cancel)? else {
        return Ok(Copied::Interrupted);
    };
    let dest = root.join(key);
    let dir = dest.parent().unwrap_or(&root);
    make_dirs(&root, dir)?;
    staged
        .persist(&dest)
        .map_err(|err| failed("publish", &dest, &err.error))?;
    Ok(Copied::Whole)
}

/// Create the directories down to `dir`. Another host can have published a symbolic link, which
/// must not lead a file out of `root`.
fn make_dirs(root: &Path, dir: &Path) -> Result<()> {
    assert!(dir.starts_with(root));
    let existing = dir.ancestors().find(|dir| dir.exists()).unwrap_or(root);
    check_inside(root, existing)?;
    fs::create_dir_all(dir).map_err(|err| failed("create", dir, &err))?;
    check_inside(root, dir)?;
    Ok(())
}

/// The path without symbolic links, if it is in `root`.
fn check_inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let real = path
        .canonicalize()
        .map_err(|err| failed("open", path, &err))?;
    if !real.starts_with(root) {
        return Err(refused(format!(
            "'{}' leads out of the artifacts of the space, to '{}'",
            path.display(),
            real.display()
        )));
    }
    Ok(real)
}

/// Remove files that a `publish` has left which was killed. One that goes on writes to its file.
fn remove_abandoned(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let limit = Duration::from_secs(ARTIFACT_STAGED_AGE_MAX_SECONDS);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_staged = name
            .to_str()
            .is_some_and(|name| name.starts_with(STAGED_ARTIFACT_PREFIX));
        // The clock can have been set back since the last write.
        let written = entry.metadata().and_then(|meta| meta.modified()).ok();
        let age = written.and_then(|written| now.duration_since(written).ok());
        if is_staged && age.is_some_and(|age| age >= limit) {
            if let Err(err) = fs::remove_file(entry.path()) {
                tracing::debug!(path = %entry.path().display(), error = %err, "left in place");
            }
        }
    }
}

/// Copy `source` to a new file in `dir`, and return it once its content is stored. It is removed
/// when it is dropped. `None` means that an interrupt came first.
fn stage(
    source: &Path,
    dir: &Path,
    prefix: &str,
    cancel: &CancellationToken,
) -> Result<Option<TempPath>> {
    let is_file = fs::metadata(source).map(|meta| meta.is_file());
    if !is_file.map_err(|err| failed("read", source, &err))? {
        return Err(refused(format!("'{}' is not a file", source.display())));
    }
    let mut from = File::open(source).map_err(|err| failed("read", source, &err))?;
    let staged = tempfile::Builder::new().prefix(prefix).tempfile_in(dir);
    let staged = staged.map_err(|err| failed("write to", dir, &err))?;
    // An NFS client only renames a file that is removed while it is open.
    let (mut to, staged) = staged.into_parts();
    let copied = copy(&mut from, &mut to, cancel, source, dir);
    let stored = copied.and_then(|len| {
        let Some(len) = len else {
            return Ok(false);
        };
        let finished = finish(&from, &to, len);
        finished.map_err(|err| failed("write to", dir, &err))?;
        Ok(true)
    });
    drop(to);
    Ok(stored?.then_some(staged))
}

/// Copy all of `from`, and return its length.
fn copy(
    from: &mut File,
    to: &mut File,
    cancel: &CancellationToken,
    source: &Path,
    dir: &Path,
) -> Result<Option<u64>> {
    let mut buffer = vec![0; STREAM_COPY_BUF_BYTES];
    // A pipe or device cannot be asked to store anything.
    let stores = to.metadata().is_ok_and(|meta| meta.is_file());
    let (mut copied, mut unstored) = (0, 0);
    while !cancel.is_cancelled() {
        let read = match from.read(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            read => read.map_err(|err| failed("read", source, &err))?,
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

/// Copy an artifact to `dest`, which has all of it or stays as it was.
fn get(artifacts: &Path, key: &str, dest: &Path, cancel: &CancellationToken) -> Result<Copied> {
    let root = artifacts
        .canonicalize()
        .map_err(|err| failed("open", artifacts, &err))?;
    let source = check_inside(&root, &root.join(key))?;
    // A link stays one, and a device or pipe takes the content as it comes.
    let dest = dest.canonicalize().unwrap_or_else(|_| dest.to_owned());
    if fs::metadata(&dest).is_ok_and(|meta| !meta.is_file() && !meta.is_dir()) {
        let mut from = File::open(&source).map_err(|err| failed("read", &source, &err))?;
        let mut to = File::options()
            .write(true)
            .open(&dest)
            .map_err(|err| failed("write to", &dest, &err))?;
        let copied = copy(&mut from, &mut to, cancel, &source, &dest)?;
        return Ok(copied.map_or(Copied::Interrupted, |_| Copied::Whole));
    }
    let dir = dest.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir = dir.unwrap_or(Path::new("."));
    let Some(staged) = stage(&source, dir, FETCHED_PREFIX, cancel)? else {
        return Ok(Copied::Interrupted);
    };
    staged
        .persist(&dest)
        .map_err(|err| failed("write to", &dest, &err.error))?;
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
             directly; use: kleya space artifact publish {space} <FILE> --key <KEY>",
            first.key
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;

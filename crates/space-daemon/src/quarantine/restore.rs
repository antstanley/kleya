//! Brings the edits of a quarantine back to a workspace that this host holds.
//!
//! A file goes to its path if the workspace has nothing there, or still has the version from which
//! the edit was made. Otherwise what is there stays, and the file is put beside it. Nothing is
//! deleted. All content is on this host before the first file changes, and one transaction gives
//! the files their names, so the workspace never depends on the quarantine.

use super::{Edits, Files, SnapshotFile};
use crate::limits::{RESTORE_CHUNKS_AHEAD, RESTORE_FETCHES_MAX};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::{LOCAL_EXTENT_BYTES, MODE_MASK},
    model::{
        InodePayload, IrohEndpointId, RestoreOutcome, RestoreReport, RestoredFile, WorkspaceName,
    },
    shared::conflict_name,
    Result, SpaceError,
};
use space_nfs::{
    beside_tasks,
    proto::FType3,
    storage::{EditMark, StoredInode},
    NewFile, NewObject, SharedChange, SpaceVfs, Staged,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::task::JoinSet;

/// Names that are tried for a file that cannot have its own.
const CONFLICT_NAMES_MAX: usize = 1_024;

/// One restore. Paths are relative to the workspace, unless something else is said.
pub(crate) struct Restore<'a> {
    pub(crate) vfs: &'a Arc<SpaceVfs>,
    /// The workspace that gets the files.
    pub(crate) workspace: &'a WorkspaceName,
    /// The host that made the edits.
    pub(crate) host: &'a IrohEndpointId,
    pub(crate) files: &'a Files,
    pub(crate) base: Option<&'a Files>,
    pub(crate) edits: &'a Edits,
}

/// Content that is on this host, and has no name yet.
enum Fetched {
    /// It is part of the snapshot itself.
    Here,
    Object(NewObject),
}

/// The content of files by their paths.
#[derive(Default)]
pub(crate) struct Contents {
    here: BTreeMap<String, Fetched>,
    /// Files whose content is nowhere.
    missing: BTreeSet<String>,
}

/// Where a file goes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    /// The workspace has it already.
    There,
    /// Its own path.
    Own,
    /// This path, beside what has its own.
    Beside(String),
    /// None, because its content is gone.
    Nowhere,
}

/// Whether the workspace still has `file` as it is at a path, or may have changed it.
///
/// A file whose content is in no snapshot yet counts as changed.
fn is_unchanged(here: &StoredInode, file: &SnapshotFile) -> bool {
    let is_same = match (&file.payload, here.ftype) {
        (InodePayload::Symlink { target }, FType3::Lnk) => {
            here.symlink_target.as_ref() == Some(target)
        }
        (payload, FType3::Reg) => here.remote_payload.as_ref() == Some(payload),
        _ => false,
    };
    is_same && here.mode & MODE_MASK == file.mode & MODE_MASK
}

impl Restore<'_> {
    /// Say what would be done if the content of the files at `missing` is gone. This changes
    /// nothing.
    pub(crate) fn preview(&self, missing: &BTreeSet<String>) -> Result<RestoreReport> {
        let mut report = RestoreReport::default();
        self.vfs.change_shared(|change| {
            let places = self.places(change, missing)?;
            report = self.report(change, &places)?;
            Ok(None::<()>)
        })?;
        Ok(report)
    }

    /// Bring the content that the workspace lacks to this host.
    pub(crate) async fn fetch_missing(&self, contents: &mut Contents) -> Result<()> {
        let wanted = beside_tasks(|| self.wanted(contents))?;
        self.fetch(wanted, contents).await
    }

    /// Drop what was fetched and not needed after all.
    pub(crate) fn discard(&self, contents: Contents) -> Result<()> {
        for content in contents.here.into_values() {
            if let Fetched::Object(object) = content {
                self.vfs.drop_object(&object)?;
            }
        }
        Ok(())
    }

    /// Edited files that the workspace lacks and that nobody has looked for yet.
    fn wanted(&self, contents: &Contents) -> Result<Vec<String>> {
        let mut wanted = Vec::new();
        self.vfs.change_shared(|change| {
            for (path, place) in self.places(change, &contents.missing)? {
                let has_place = matches!(place, Place::Own | Place::Beside(_));
                if has_place && !contents.here.contains_key(path) {
                    wanted.push(path.to_owned());
                }
            }
            Ok(None::<()>)
        })?;
        Ok(wanted)
    }

    /// Give each file its name, or return `None` if one that is needed is not in `contents`,
    /// because the workspace has changed. It is not durable yet.
    pub(crate) fn apply(&self, contents: &mut Contents) -> Result<Option<RestoreReport>> {
        let Contents { here, missing } = contents;
        let mut used = Vec::new();
        let mut report = None;
        self.vfs.change_shared(|change| {
            let places = self.places(change, missing)?;
            let done = self.report(change, &places)?;
            for (path, place) in &places {
                let to = match place {
                    Place::There | Place::Nowhere => continue,
                    Place::Own => path,
                    Place::Beside(copy) => copy.as_str(),
                };
                let Some(content) = here.get(*path) else {
                    return Ok(None);
                };
                self.put(change, &self.full(to), path, content)?;
                used.push((*path).to_owned());
            }
            report = Some(done);
            if used.is_empty() {
                return Ok(None);
            }
            change.mark(&[EditMark::Workspace(self.workspace.clone())])?;
            Ok(Some(()))
        })?;
        if report.is_some() {
            for path in used {
                here.remove(&path);
            }
        }
        Ok(report)
    }

    fn put(
        &self,
        change: &mut SharedChange<'_>,
        to: &str,
        path: &str,
        content: &Fetched,
    ) -> Result<()> {
        let file = self.file(path)?;
        match content {
            Fetched::Here => change.put(to, small(file)?.with_mtime(file.mtime_ns)),
            Fetched::Object(object) => {
                let new = NewFile {
                    mode: file.mode,
                    mtime_ns: file.mtime_ns,
                    payload: file.payload.clone(),
                    manifest: file.manifest.clone(),
                };
                change.put_object(to, object, new)
            }
        }
    }

    /// Path in the Space of a path in the workspace.
    fn full(&self, path: &str) -> String {
        format!("ws/{}/{path}", self.workspace)
    }

    fn file(&self, path: &str) -> Result<&SnapshotFile> {
        self.files.get(path).ok_or_else(|| SpaceError::NotFound {
            key: path.to_owned(),
        })
    }

    /// Where each edited file goes.
    fn places(
        &self,
        change: &SharedChange<'_>,
        missing: &BTreeSet<String>,
    ) -> Result<Vec<(&str, Place)>> {
        let mut taken = BTreeSet::new();
        let mut places = Vec::with_capacity(self.edits.changed.len());
        for path in &self.edits.changed {
            let place = match self.place(change, path, &taken)? {
                Place::Own | Place::Beside(_) if missing.contains(path) => Place::Nowhere,
                place => place,
            };
            match &place {
                Place::There | Place::Nowhere => {}
                Place::Own => drop(taken.insert(path.clone())),
                Place::Beside(copy) => drop(taken.insert(copy.clone())),
            }
            places.push((path.as_str(), place));
        }
        assert_eq!(places.len(), self.edits.changed.len());
        Ok(places)
    }

    fn place(
        &self,
        change: &SharedChange<'_>,
        path: &str,
        taken: &BTreeSet<String>,
    ) -> Result<Place> {
        let file = self.file(path)?;
        let full = self.full(path);
        // What has the place of the file: something at its path, or at that of a directory.
        let blocked = change.obstacle(&full)?.map(str::to_owned);
        let blocked = match blocked {
            Some(blocked) => blocked,
            None => match change.inode(&full)? {
                None if !taken.contains(path) => return Ok(Place::Own),
                None => full.clone(),
                Some(here) if is_unchanged(&here, file) => return Ok(Place::There),
                Some(here) => {
                    let base = self.base.and_then(|base| base.get(path));
                    if base.is_some_and(|base| is_unchanged(&here, base)) {
                        return Ok(Place::Own);
                    }
                    full.clone()
                }
            },
        };
        let top = self.full("");
        let blocked = blocked.strip_prefix(&top).unwrap_or(path);
        let rest = path.strip_prefix(blocked).unwrap_or_default();
        for number in 1..=CONFLICT_NAMES_MAX {
            let copy = format!("{}{rest}", conflict_name(blocked, self.host, number));
            let full = self.full(&copy);
            if taken.contains(&copy) || change.obstacle(&full)?.is_some() {
                continue;
            }
            match change.inode(&full)? {
                None => return Ok(Place::Beside(copy)),
                // An earlier restore has put it there.
                Some(here) if is_unchanged(&here, file) => return Ok(Place::There),
                Some(_) => {}
            }
        }
        Err(SpaceError::Conflict {
            reason: format!("'{path}' has {CONFLICT_NAMES_MAX} conflict copies"),
        })
    }

    fn report(&self, change: &SharedChange<'_>, places: &[(&str, Place)]) -> Result<RestoreReport> {
        let mut report = RestoreReport::default();
        report.knows_base = self.base.is_some();
        let mut files = Vec::new();
        for (path, place) in places {
            let result = match place {
                Place::There => {
                    report.unchanged += 1;
                    continue;
                }
                Place::Nowhere => RestoreOutcome::Missing,
                Place::Own => RestoreOutcome::Written,
                Place::Beside(copy) => RestoreOutcome::Beside { copy: copy.clone() },
            };
            let path = (*path).to_owned();
            files.push(RestoredFile { result, path });
        }
        for path in &self.edits.deleted {
            let is_kept =
                change.obstacle(&self.full(path))?.is_none() && change.exists(&self.full(path))?;
            if is_kept {
                files.push(RestoredFile {
                    result: RestoreOutcome::Kept,
                    path: path.clone(),
                });
            }
        }
        // Those that need a look come first, as there may not be room for all.
        files.sort_unstable();
        for file in files {
            report.add(file);
        }
        Ok(report)
    }

    /// Bring the content of the files at `paths` to this host.
    async fn fetch(&self, paths: Vec<String>, contents: &mut Contents) -> Result<()> {
        let mut waiting = paths.into_iter();
        let mut fetching = JoinSet::new();
        let mut failed = None;
        loop {
            while fetching.len() < RESTORE_FETCHES_MAX && failed.is_none() {
                let Some(path) = waiting.next() else { break };
                let (vfs, file) = (Arc::clone(self.vfs), self.file(&path)?.clone());
                fetching.spawn(async move {
                    let content = fetch_file(&vfs, &file).await;
                    (path, content)
                });
            }
            let Some(done) = fetching.join_next().await else {
                break;
            };
            // After a failure the others are waited for, because what they have stored is dropped.
            match done.map_err(std::io::Error::other)? {
                (path, Ok(Some(content))) => drop(contents.here.insert(path, content)),
                (path, Ok(None)) => drop(contents.missing.insert(path)),
                (_, Err(error)) => drop(failed.get_or_insert(error)),
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

/// A symbolic link, or a file whose content is in its entry.
fn small(file: &SnapshotFile) -> Result<Staged> {
    match &file.payload {
        InodePayload::Symlink { target } => Staged::symlink(file.mode, target.clone()),
        InodePayload::Inline { data_b64 } => {
            let data = B64.decode(data_b64).map_err(|err| SpaceError::Validation {
                reason: format!("a file in a snapshot is damaged: {err}"),
            })?;
            if data.len() as u64 != file.size {
                return Err(wrong_size());
            }
            Ok(Staged::stored(file.mode, data, file.payload.clone()))
        }
        _ => Err(SpaceError::Validation {
            reason: "a snapshot has no content for a file".into(),
        }),
    }
}

fn wrong_size() -> SpaceError {
    SpaceError::Validation {
        reason: "a file in a snapshot has another size than its entry says".into(),
    }
}

/// Bring the content of `file` here. `None` says that a part of it is nowhere.
async fn fetch_file(vfs: &SpaceVfs, file: &SnapshotFile) -> Result<Option<Fetched>> {
    if file.chunks().is_empty() {
        return small(file).map(|_| Some(Fetched::Here));
    }
    let mut object = beside_tasks(|| vfs.begin_object())?;
    let copied = copy_chunks(vfs, file, &mut object).await;
    if !matches!(copied, Ok(true)) {
        beside_tasks(|| vfs.drop_object(&object))?;
    }
    Ok(copied?.then_some(Fetched::Object(object)))
}

/// Copy the content of `file` chunk by chunk, because it need not fit into memory. Returns `false`
/// if a chunk is nowhere.
async fn copy_chunks(vfs: &SpaceVfs, file: &SnapshotFile, object: &mut NewObject) -> Result<bool> {
    let chunks = file.chunks();
    let mut buffer: Vec<u8> = Vec::new();
    let mut copied = 0;
    for (at, digest) in chunks.iter().enumerate() {
        let ahead = chunks.iter().skip(at + 1).take(RESTORE_CHUNKS_AHEAD);
        vfs.flights().prefetch(&ahead.copied().collect::<Vec<_>>());
        let chunk = match vfs.flights().read_for_flush(digest).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok(false),
            Err(error) => return Err(SpaceError::Io(std::io::Error::other(error))),
        };
        copied += chunk.len() as u64;
        buffer.extend_from_slice(&chunk);
        let whole = buffer.len() - buffer.len() % LOCAL_EXTENT_BYTES;
        let rest = buffer.split_off(whole);
        append(vfs, object, &std::mem::replace(&mut buffer, rest))?;
    }
    append(vfs, object, &buffer)?;
    if copied == file.size {
        Ok(true)
    } else {
        Err(wrong_size())
    }
}

/// Append whole extents, or the end of the object.
fn append(vfs: &SpaceVfs, object: &mut NewObject, data: &[u8]) -> Result<()> {
    beside_tasks(|| {
        let mut extents = data.chunks(LOCAL_EXTENT_BYTES);
        extents.try_for_each(|extent| vfs.append_object(object, extent))
    })
}

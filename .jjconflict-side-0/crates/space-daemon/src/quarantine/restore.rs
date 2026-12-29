//! Brings the edits of a quarantine back to a workspace that this host holds.
//!
//! A file goes to its path if the workspace has nothing there, or still has the version from which
//! the edit was made. Otherwise what is there stays, and the file is put beside it. Nothing is
//! deleted. All content is on this host before the first file changes, and one transaction gives
//! the files their names, so the workspace never depends on the quarantine.

use super::{progress::Progress, Edits, Files, SnapshotFile};
use crate::limits::{RESTORE_CHUNKS_AHEAD, RESTORE_FETCHES_MAX};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::{LOCAL_EXTENT_BYTES, MODE_MASK},
    model::{
        Blake3Digest, ChunkRef, InodePayload, IrohEndpointId, RestoreOutcome, RestoreReport,
        RestoredFile, WorkspaceName,
    },
    shared::conflict_name,
    Result, SpaceError,
};
use space_nfs::{
    beside_tasks,
    limits::CONFLICT_NAMES_MAX,
    proto::FType3,
    storage::{EditMark, StoredInode},
    NewFile, NewObject, SharedChange, SpaceVfs, Staged,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::task::JoinSet;
use tracing::debug;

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
    /// Where this host has the tree of the quarantine, if it is its own. Path in the Space.
    pub(crate) tree_here: Option<String>,
    pub(crate) progress: &'a Arc<Progress>,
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
    /// Files that have got their own path.
    written: BTreeSet<String>,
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

/// Paths that a restore gives to files.
#[derive(Default)]
struct Taken(BTreeSet<String>);

impl Taken {
    /// Whether no file can have `path` any more: one has it, or that of a directory on the way, or
    /// one is below it.
    fn is_taken(&self, path: &str) -> bool {
        let below = format!("{path}/");
        let mut ways = path.match_indices('/').map(|(at, _)| &path[..at]);
        self.0.contains(path)
            || ways.any(|way| self.0.contains(way))
            || (self.0.range(below.clone()..).next()).is_some_and(|next| next.starts_with(&below))
    }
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
        let Contents {
            here,
            missing,
            written,
        } = contents;
        let (mut used, mut own) = (Vec::new(), BTreeSet::new());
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
                let to = self.full(to);
                change.replace(self.workspace, &to, self.host, |change| {
                    self.put(change, &to, path, content)
                })?;
                used.push((*path).to_owned());
                own.extend((*place == Place::Own).then(|| (*path).to_owned()));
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
            *written = own;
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

    /// Decide about the files that this has replaced, and note in the `report` which of the others
    /// are beside them because a program has written to them since.
    pub(crate) fn settle(&self, contents: &Contents, report: &mut RestoreReport) -> Result<()> {
        let top = self.full("");
        for returned in self.vfs.settle_replaced(self.workspace)? {
            let copy = returned.moved_to.as_deref();
            let copy = copy.and_then(|copy| copy.strip_prefix(&top));
            let path = returned.path.strip_prefix(&top);
            // An earlier restore can have replaced it as well.
            let path = path.filter(|path| contents.written.contains(*path));
            if let (Some(path), Some(copy)) = (path, copy) {
                report.put_beside(path, copy.to_owned());
            }
        }
        Ok(())
    }

    /// Where each edited file goes. Those that can have their own path get it, and the others get
    /// what is free then.
    fn places(
        &self,
        change: &SharedChange<'_>,
        missing: &BTreeSet<String>,
    ) -> Result<Vec<(&str, Place)>> {
        let mut taken = Taken::default();
        let mut places = Vec::with_capacity(self.edits.changed.len());
        let mut blocked = Vec::new();
        for path in &self.edits.changed {
            let mut place = match self.own_place(change, path)? {
                Ok(place) => place,
                Err(by) => {
                    blocked.push((places.len(), by));
                    Place::Nowhere
                }
            };
            if place == Place::Own {
                if missing.contains(path) {
                    place = Place::Nowhere;
                } else {
                    taken.0.insert(path.clone());
                }
            }
            places.push((path.as_str(), place));
        }
        for (at, by) in blocked {
            let (path, place) = &mut places[at];
            let beside = self.place_beside(change, path, &by, &taken)?;
            match beside {
                Place::Beside(_) if missing.contains(*path) => continue,
                Place::Beside(ref copy) => drop(taken.0.insert(copy.clone())),
                _ => {}
            }
            *place = beside;
        }
        assert_eq!(places.len(), self.edits.changed.len());
        Ok(places)
    }

    /// Whether the file has its path, or can have it. The inner error is what has the place of the
    /// file: something at its path, or at that of a directory.
    fn own_place(
        &self,
        change: &SharedChange<'_>,
        path: &str,
    ) -> Result<std::result::Result<Place, String>> {
        let file = self.file(path)?;
        let full = self.full(path);
        if let Some(blocked) = change.obstacle(&full)? {
            let top = self.full("");
            let blocked = blocked.strip_prefix(&top).ok_or_else(|| not_held(&top))?;
            return Ok(Err(blocked.to_owned()));
        }
        let Some(here) = change.inode(&full)? else {
            return Ok(Ok(Place::Own));
        };
        if is_unchanged(&here, file) {
            return Ok(Ok(Place::There));
        }
        let base = self.base.and_then(|base| base.get(path));
        if base.is_some_and(|base| is_unchanged(&here, base)) {
            return Ok(Ok(Place::Own));
        }
        Ok(Err(path.to_owned()))
    }

    /// The first conflict name of `blocked` that is free for the file, or has it.
    fn place_beside(
        &self,
        change: &SharedChange<'_>,
        path: &str,
        blocked: &str,
        taken: &Taken,
    ) -> Result<Place> {
        let file = self.file(path)?;
        let rest = path.strip_prefix(blocked).unwrap_or_default();
        assert_eq!(path.len(), blocked.len() + rest.len());
        for number in 1..=CONFLICT_NAMES_MAX {
            let copy = format!("{}{rest}", conflict_name(blocked, self.host, number));
            let full = self.full(&copy);
            if taken.is_taken(&copy) || change.obstacle(&full)?.is_some() {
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

    /// Those of `paths` whose content is in the tree of the quarantine on this host, and the
    /// inodes there. Whoever reads them checks the content.
    fn find_here(&self, paths: &BTreeSet<String>) -> Result<BTreeMap<String, u64>> {
        let mut here = BTreeMap::new();
        let Some(tree) = &self.tree_here else {
            return Ok(here);
        };
        self.vfs.change_shared(|change| {
            for path in paths {
                let size = self.file(path)?.size;
                let inode = change.inode(&format!("{tree}/{path}"))?;
                let is_here =
                    |it: &StoredInode| it.ftype == FType3::Reg && it.has_extents && it.size == size;
                here.extend(inode.filter(is_here).map(|it| (path.clone(), it.ino)));
            }
            Ok(None::<()>)
        })?;
        Ok(here)
    }

    /// Those of `paths` whose `missing` chunks the tree of the quarantine on this host has not
    /// either. They are read, because the disk may have lost or damaged them.
    pub(crate) fn not_here(
        &self,
        mut paths: BTreeSet<String>,
        missing: &BTreeSet<Blake3Digest>,
    ) -> Result<BTreeSet<String>> {
        let here = self.find_here(&paths)?;
        for (path, ino) in here {
            let chunks = self.file(&path)?.chunk_refs();
            let mut chunks = chunks
                .iter()
                .filter(|chunk| missing.contains(&chunk.blake3));
            if chunks.all(|chunk| matches!(self.vfs.read_chunk_here(ino, chunk), Ok(Some(_)))) {
                paths.remove(&path);
            }
        }
        Ok(paths)
    }

    /// Bring the content of the files at `paths` to where the workspace has its own.
    async fn fetch(&self, paths: Vec<String>, contents: &mut Contents) -> Result<()> {
        let paths: BTreeSet<String> = paths.into_iter().collect();
        let here = beside_tasks(|| self.find_here(&paths))?;
        let mut files = Vec::with_capacity(paths.len());
        let mut elsewhere = Vec::new();
        for path in paths {
            let file = self.file(&path)?.clone();
            let source = match here.get(&path) {
                Some(ino) => Source::Here(*ino),
                None => Source::Elsewhere(elsewhere.len()),
            };
            if matches!(source, Source::Elsewhere(_)) {
                elsewhere.extend(file.chunks());
            }
            if !file.chunks().is_empty() {
                self.progress.expect(file.size);
            }
            files.push((path, file, source));
        }
        let fetcher = Fetcher {
            vfs: Arc::clone(self.vfs),
            progress: Arc::clone(self.progress),
            ahead: Mutex::new(Ahead::new(&elsewhere)),
        };
        self.fetch_all(&Arc::new(fetcher), files, contents).await
    }

    async fn fetch_all(
        &self,
        fetcher: &Arc<Fetcher>,
        files: Vec<(String, SnapshotFile, Source)>,
        contents: &mut Contents,
    ) -> Result<()> {
        let mut waiting = files.into_iter();
        let mut fetching = JoinSet::new();
        let mut failed = None;
        loop {
            while fetching.len() < RESTORE_FETCHES_MAX && failed.is_none() {
                let Some((path, file, source)) = waiting.next() else {
                    break;
                };
                let fetcher = Arc::clone(fetcher);
                fetching.spawn(async move { (path, fetcher.file(&file, source).await) });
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

fn not_held(top: &str) -> SpaceError {
    SpaceError::Conflict {
        reason: format!("'{top}' is not a directory"),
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

/// Where the content of a file comes from.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// From this file of the quarantine on this host. A chunk that it has not after all comes from
    /// elsewhere.
    Here(u64),
    /// From the cache, a peer or the bucket. This is the number of its first chunk among all
    /// those.
    Elsewhere(usize),
}

/// What has become of a chunk that is not in the tree of the quarantine here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Not,
    /// Its file has not come to it yet.
    Ahead,
    /// Its file waits for it, has it, or has been given up.
    Settled,
}

/// Decides which chunks are asked for ahead of those that are needed.
///
/// All files share [`RESTORE_CHUNKS_AHEAD`]. If each had as many, the cache could drop chunks
/// before they are used, and they would be fetched twice.
struct Ahead {
    /// In the order in which they are needed.
    chunks: Vec<(Blake3Digest, Asked)>,
    /// How many are [`Asked::Ahead`].
    count: usize,
}

impl Ahead {
    fn new(chunks: &[Blake3Digest]) -> Self {
        Self {
            chunks: chunks.iter().map(|digest| (*digest, Asked::Not)).collect(),
            count: 0,
        }
    }

    /// Note that nobody has to ask for the chunks at `range` any more.
    fn settle(&mut self, range: Range<usize>) {
        for (_, asked) in &mut self.chunks[range] {
            let before = std::mem::replace(asked, Asked::Settled);
            self.count -= usize::from(before == Asked::Ahead);
        }
    }

    /// Note that the chunk at `at` is needed now, and return those behind it to ask for.
    fn need(&mut self, at: usize) -> Vec<Blake3Digest> {
        self.settle(at..at + 1);
        let free = RESTORE_CHUNKS_AHEAD - self.count;
        let behind = self.chunks[at + 1..].iter_mut().take(RESTORE_CHUNKS_AHEAD);
        let open = behind.filter(|(_, asked)| *asked == Asked::Not);
        let mut new = Vec::new();
        for (digest, asked) in open.take(free) {
            *asked = Asked::Ahead;
            new.push(*digest);
        }
        self.count += new.len();
        assert!(self.count <= RESTORE_CHUNKS_AHEAD);
        new
    }
}

/// Brings the content of files to objects without a name.
struct Fetcher {
    vfs: Arc<SpaceVfs>,
    progress: Arc<Progress>,
    ahead: Mutex<Ahead>,
}

impl Fetcher {
    fn ahead(&self) -> MutexGuard<'_, Ahead> {
        self.ahead.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bring the content of `file` here. `None` says that a part of it is nowhere.
    async fn file(&self, file: &SnapshotFile, source: Source) -> Result<Option<Fetched>> {
        if file.chunks().is_empty() {
            return small(file).map(|_| Some(Fetched::Here));
        }
        let mut object = beside_tasks(|| self.vfs.begin_object())?;
        let copied = self.copy_chunks(file, source, &mut object).await;
        if !matches!(copied, Ok(true)) {
            if let Source::Elsewhere(first) = source {
                // Or the other files could ask for fewer.
                self.ahead().settle(first..first + file.chunks().len());
            }
            beside_tasks(|| self.vfs.drop_object(&object))?;
        }
        Ok(copied?.then_some(Fetched::Object(object)))
    }

    /// Copy the content of `file` piece by piece, because it need not fit into memory. `false` says
    /// that a part of it is nowhere.
    async fn copy_chunks(
        &self,
        file: &SnapshotFile,
        source: Source,
        object: &mut NewObject,
    ) -> Result<bool> {
        let mut buffer: Vec<u8> = Vec::new();
        let mut copied = 0;
        // One after another: those that are asked for ahead come side by side, and several with one
        // request, which each that is waited for would have for itself.
        for (at, chunk) in file.chunk_refs().iter().enumerate() {
            let Some(chunk) = self.chunk(source, at, chunk).await? else {
                // Nobody waits for the rest.
                self.progress.advance(file.size.saturating_sub(copied));
                return Ok(false);
            };
            copied += chunk.len() as u64;
            buffer.extend_from_slice(&chunk);
            let whole = buffer.len() - buffer.len() % LOCAL_EXTENT_BYTES;
            let rest = buffer.split_off(whole);
            self.append(object, &buffer)?;
            buffer = rest;
            self.progress.advance(chunk.len() as u64);
        }
        self.append(object, &buffer)?;
        if copied == file.size {
            Ok(true)
        } else {
            Err(wrong_size())
        }
    }

    /// Append whole extents, or the end of the object.
    fn append(&self, object: &mut NewObject, data: &[u8]) -> Result<()> {
        beside_tasks(|| {
            let mut extents = data.chunks(LOCAL_EXTENT_BYTES);
            extents.try_for_each(|extent| self.vfs.append_object(object, extent))
        })
    }

    /// Get the chunk with the number `at` of a file. `None` says that it is nowhere.
    async fn chunk(
        &self,
        source: Source,
        at: usize,
        chunk: &ChunkRef,
    ) -> Result<Option<Arc<Vec<u8>>>> {
        match source {
            Source::Here(ino) => {
                let found = beside_tasks(|| self.vfs.read_chunk_here(ino, chunk));
                match found {
                    Ok(Some(found)) => return Ok(Some(Arc::new(found))),
                    Ok(None) => {}
                    Err(error) => debug!(%error, "a chunk of a quarantine cannot be read here"),
                }
            }
            Source::Elsewhere(first) => {
                let new = self.ahead().need(first + at);
                self.vfs.flights().prefetch(&new);
            }
        }
        let read = self.vfs.flights().read_for_flush(&chunk.blake3).await;
        read.map_err(|error| SpaceError::Io(std::io::Error::other(error)))
    }
}

#[cfg(test)]
mod tests;

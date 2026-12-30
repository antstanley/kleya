//! Requests of programs that give, take or move names in `shared/`, made in the stored root.
//!
//! Such a request succeeds on one host only, so it is not merged. This host brings `shared/` up to
//! date, checks the request as a local disk would, changes just those names in the root, and only
//! then changes them here. If another host has written the root meanwhile, all of it is repeated.
//! The content of a file that gets another name is stored before that.

use super::{
    bases::{read_slice, update_alone, update_in, CoordBases, StoredBases as _},
    local::{entry_of, payload_of, LocalArea},
    paths::{apply_paths, current, follow, Manifests},
    slice::{ChunkSet, CoordTurn, Place, Progress, SliceJob},
    union::{chunks_of, Source},
};
use crate::{
    attribute_files::AttributeFiles, contributions::repository::find, snapshot_build::FileContent,
};
use space_core::{
    limits::MODE_MASK,
    model::{Blake3Digest, ChunkRef, InodePayload, SharedSlice},
    ports::RootMarkStore as _,
    shared::{
        edit_names, EditedNames, Given, Listing, NameEdit, NameEditError, SeenPaths, SharedEntry,
        SliceBases,
    },
    slice_roots::RootStanding,
    Result, SpaceError,
};
use space_nfs::{
    crash_point,
    proto::{FType3, NfsStat3},
    storage::{StoreTx, StoreView, StoredInode},
    CheckedCall, Decided, NameCall, NamePaths, NameReply, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

const SLICE: SharedSlice = SharedSlice::Coord;

/// The paths that a root was to change, with their new entries.
type Changed = Arc<BTreeMap<String, Option<SharedEntry>>>;

/// A stored version of a file, by its inode number.
type Versions = BTreeMap<u64, (SharedEntry, Option<Arc<Vec<ChunkRef>>>)>;

/// A request over all of its attempts.
pub struct NameChange {
    call: NameCall,
    /// Modification time of what it creates.
    mtime_ns: u64,
    /// No attempt goes on to write after this.
    deadline: Instant,
    /// What each root that was sent has changed, by the snapshot that it names. One of them may
    /// have been stored although no answer said so.
    sent: Arc<Mutex<Vec<(Blake3Digest, Changed)>>>,
    /// Paths in the Space whose content has to be stored before the next attempt.
    wanted: BTreeSet<String>,
    /// The content that was stored for that.
    versions: Versions,
}

/// How one attempt ended.
pub enum NameStep {
    /// This is the answer.
    Done(Box<NameReply>),
    /// The slices have no roots that count. A pass writes or repairs them.
    NeedsRoots,
    /// The next attempt can begin at once.
    Again,
}

impl NameChange {
    /// Begin with `call`, which was asked for at `now_ns` and is given up at `deadline`.
    #[must_use]
    pub fn new(call: NameCall, now_ns: u64, deadline: Instant) -> Self {
        Self {
            call,
            mtime_ns: now_ns,
            deadline,
            sent: Arc::default(),
            wanted: BTreeSet::new(),
            versions: Versions::new(),
        }
    }

    /// What it has changed in the store if one of the roots that it has sent is there.
    fn stored_before(&self, root: &space_core::model::SliceRoot) -> Option<Changed> {
        let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        let position = root.position();
        let in_history = |snapshot: &Blake3Digest| {
            position.root_snapshot == *snapshot || position.previous.contains(snapshot)
        };
        let stored = sent.iter().find(|(snapshot, _)| in_history(snapshot));
        stored.map(|(_, changed)| Arc::clone(changed))
    }
}

/// What the local tree says about a request, as it is after `shared/` was brought up to date.
enum Checked {
    Answer(Box<NameReply>),
    /// Files that get another name and whose content is not stored.
    Unstored,
    Possible(Box<Prepared>),
}

/// An edit with all that the listing needs for it.
struct Prepared {
    edit: NameEdit,
    seen: SeenPaths,
    manifests: Manifests,
}

/// What is at a path and below it, by the path from there. The object itself has the empty one, and
/// is there whatever it is. Of what is below it, the attribute files of macOS are left out.
fn subtree(vfs: &SpaceVfs, view: &StoreView, path: &str) -> Result<BTreeMap<String, StoredInode>> {
    let attribute_files = AttributeFiles::new(vfs, view);
    let mut found = BTreeMap::new();
    let mut open: Vec<(String, StoredInode)> = Vec::new();
    open.extend(find(view, path)?.map(|inode| (String::new(), inode)));
    while let Some((path, inode)) = open.pop() {
        let name = path
            .rsplit_once('/')
            .map_or(path.as_str(), |(_, name)| name);
        if attribute_files.has(name, &inode)? {
            continue;
        }
        if inode.ftype == FType3::Dir {
            let dir = if path.is_empty() {
                String::new()
            } else {
                format!("{path}/")
            };
            for (name, ino) in view.dirents(inode.ino)? {
                open.push((format!("{dir}{name}"), view.named_inode(ino)?));
            }
        }
        found.insert(path, inode);
    }
    Ok(found)
}

fn in_area(path: &str) -> String {
    format!("{}/{path}", SLICE.area())
}

/// The object that `call` creates, or `None` if it creates none.
fn created(call: &NameCall, mtime_ns: u64) -> Option<SharedEntry> {
    let mode = call.mode()?;
    let (payload, size) = match call {
        NameCall::MakeDir { .. } => return Some(SharedEntry::Dir { mode }),
        NameCall::Symlink { target, .. } => {
            let size = target.len() as u64;
            let target = target.clone();
            (InodePayload::Symlink { target }, size)
        }
        // A size that is asked for is published later, like any content.
        _ => (
            InodePayload::Inline {
                data_b64: String::new(),
            },
            0,
        ),
    };
    Some(SharedEntry::File {
        payload,
        mode,
        size,
        mtime_ns,
    })
}

/// The entry of an object that gets another name, with its manifest if it has one.
fn stored_version(
    inode: &StoredInode,
    versions: &Versions,
) -> Option<(SharedEntry, Option<Arc<Vec<ChunkRef>>>)> {
    let known = current(inode).map(|entry| (entry, inode.remote_manifest.clone()));
    known.or_else(|| versions.get(&inode.ino).cloned())
}

impl Prepared {
    /// Read what a possible request needs. Returns `None` if some content is not stored.
    fn read(
        vfs: &SpaceVfs,
        view: &StoreView,
        paths: &NamePaths,
        change: &Request,
    ) -> Result<Option<Self>> {
        let mut prepared = Self {
            edit: NameEdit {
                taken: paths.taken.clone(),
                given: None,
            },
            seen: SeenPaths::new(),
            manifests: Manifests::new(),
        };
        for path in paths.taken.iter().chain(&paths.given) {
            for (below, inode) in subtree(vfs, view, &in_area(path))? {
                let path = join(path, &below);
                prepared.seen.insert(path, inode.ftype == FType3::Dir);
            }
        }
        let Some(path) = paths.given.clone() else {
            return Ok(Some(prepared));
        };
        let mut below = BTreeMap::new();
        let mut entry = created(&change.call, change.mtime_ns);
        if let Some(source) = &paths.source {
            for (at, inode) in subtree(vfs, view, source)? {
                if !at.is_empty() && SLICE.leaves_out(&join(&path, &at)) {
                    continue;
                }
                let Some((stored, manifest)) = stored_version(&inode, &change.versions) else {
                    return Ok(None);
                };
                prepared.add_manifest(&stored, manifest);
                if at.is_empty() {
                    entry = Some(stored);
                } else {
                    below.insert(at, stored);
                }
            }
        }
        let entry = entry.ok_or_else(|| SpaceError::Conflict {
            reason: format!("the object for '{}' is gone", in_area(&path)),
        })?;
        let mut parents = BTreeMap::new();
        for (at, _) in path.match_indices('/') {
            let dir = find(view, &in_area(&path[..at]))?;
            let dir = dir.filter(|dir| dir.ftype == FType3::Dir);
            let entry = dir.map(|dir| SharedEntry::Dir {
                mode: dir.mode & MODE_MASK,
            });
            parents.extend(entry.map(|entry| (path[..at].to_owned(), entry)));
        }
        prepared.edit.given = Some(Given {
            path,
            entry,
            below,
            parents,
        });
        Ok(Some(prepared))
    }

    fn add_manifest(&mut self, entry: &SharedEntry, manifest: Option<Arc<Vec<ChunkRef>>>) {
        if let (
            SharedEntry::File {
                payload: InodePayload::Chunked { manifest_blake3 },
                ..
            },
            Some(manifest),
        ) = (entry, manifest)
        {
            self.manifests.insert(*manifest_blake3, manifest.to_vec());
        }
    }
}

fn join(path: &str, below: &str) -> String {
    if below.is_empty() {
        path.to_owned()
    } else {
        format!("{path}/{below}")
    }
}

/// What a thread needs of a [`NameChange`].
struct Request {
    call: NameCall,
    mtime_ns: u64,
    versions: Versions,
}

fn check(vfs: &SpaceVfs, request: &Request) -> Result<Checked> {
    let paths = match vfs.check_call(&request.call)? {
        CheckedCall::Answer(reply) => return Ok(Checked::Answer(Box::new(reply))),
        CheckedCall::Possible(paths) => paths,
    };
    let view = vfs.store().view()?;
    let prepared = Prepared::read(vfs, &view, &paths, request)?;
    Ok(prepared.map_or(Checked::Unstored, |it| Checked::Possible(Box::new(it))))
}

/// Something in the store cannot be shown here, because the content of files at or below `paths` is
/// not known. The next attempt stores that first.
fn catch_up<'p>(
    change: &mut NameChange,
    turn: &mut CoordTurn,
    paths: impl IntoIterator<Item = &'p String>,
) -> Result<NameStep> {
    turn.applied = None;
    let before = change.wanted.len();
    let paths = paths.into_iter();
    change.wanted.extend(paths.map(|path| in_area(path)));
    if change.wanted.len() > before {
        return Ok(NameStep::Again);
    }
    // That was not enough, or something has changed since.
    Err(SpaceError::Conflict {
        reason: format!("'{}' has changed meanwhile", SLICE.area()),
    })
}

impl SliceJob {
    /// Try once to have the store carry out a request, and do the same here.
    ///
    /// `uploads` is what earlier requests have uploaded and not used yet. An error that
    /// [`super::is_conflict`] recognises says that another host was faster.
    pub async fn change_names(
        &self,
        change: &mut NameChange,
        uploads: &AsyncMutex<Progress>,
        now_unix: u64,
    ) -> Result<NameStep> {
        self.format.check_known()?;
        let carry = {
            let turn = self.coord.lock().await;
            turn.cache.chunks().cloned().unwrap_or_default()
        };
        let (source, files) = self.unstored(change, &carry).await?;
        let (mut own, mut kept);
        let progress = if files.is_empty() {
            own = Progress::default();
            &mut own
        } else {
            kept = uploads.lock().await;
            &mut *kept
        };
        self.begin(progress, now_unix).await?;
        if !files.is_empty() {
            self.store_versions(change, &source, files, &carry, progress)
                .await?;
        }
        let mut turn = self.coord.lock().await;
        if Instant::now() >= change.deadline {
            return Err(SpaceError::PublicationIncomplete {
                slice: SLICE,
                reason: "a request in shared/ has taken too long".into(),
            });
        }
        self.decide(change, &mut turn, progress).await
    }

    /// Files that get another name, or are in the way of the request, as they are now. Those with
    /// all of their content in `carry` are left out.
    async fn unstored(
        &self,
        change: &NameChange,
        carry: &ChunkSet,
    ) -> Result<(Source, BTreeMap<String, StoredInode>)> {
        let (call, mut wanted) = (change.call.clone(), change.wanted.clone());
        let carry = Arc::clone(carry);
        self.blocking(move |vfs| {
            if let CheckedCall::Possible(paths) = vfs.check_call(&call)? {
                wanted.extend(paths.source.filter(|_| paths.given.is_some()));
            }
            let (view, pin) = vfs.store().pinned_view()?;
            let mut files = BTreeMap::new();
            for path in &wanted {
                for (below, inode) in subtree(vfs, &view, path)? {
                    let is_stored = payload_of(&inode).is_some()
                        && chunks_of(&inode).iter().all(|chunk| carry.contains(chunk));
                    if inode.ftype == FType3::Reg && !is_stored {
                        files.insert(join(path, &below), inode);
                    }
                }
            }
            let pin = Arc::new(pin);
            Ok((Source { view, pin }, files))
        })
        .await
    }

    /// Store the content of `files`, so that a root can name it.
    async fn store_versions(
        &self,
        change: &mut NameChange,
        source: &Source,
        files: BTreeMap<String, StoredInode>,
        carry: &ChunkSet,
        progress: &mut Progress,
    ) -> Result<()> {
        let captured = files.iter();
        let captured = captured
            .map(|(path, it)| (path.clone(), FileContent::Captured(Box::new(it.clone()))))
            .collect();
        let stored = self.store(SLICE, source, captured, carry, progress);
        let stored = Box::pin(stored).await?;
        // Files whose content was known may be in the other slice only.
        let listing = Listing {
            area: stored.entries.clone(),
            manifests: stored.manifests.clone(),
            ..Listing::default()
        };
        self.cover(SLICE, &listing, carry, progress).await?;
        let read = stored.read;
        self.blocking(move |vfs| vfs.record_flushed(&read)).await?;
        for (path, entry) in stored.entries {
            let SharedEntry::File { payload, .. } = &entry else {
                continue;
            };
            let manifest = match payload {
                InodePayload::Chunked { manifest_blake3 } => {
                    stored.manifests.get(manifest_blake3).cloned().map(Arc::new)
                }
                _ => None,
            };
            if let Some(inode) = files.get(&path) {
                let entry = entry_of(inode, payload.clone());
                change.versions.insert(inode.ino, (entry, manifest));
            }
        }
        Ok(())
    }

    /// The part of an attempt for which this host has the turn.
    async fn decide(
        &self,
        change: &mut NameChange,
        turn: &mut CoordTurn,
        progress: &mut Progress,
    ) -> Result<NameStep> {
        let root = self.roots().read(SLICE).await?;
        let etag = root.accepted().map(|root| root.etag().to_owned());
        if etag.is_none() || etag != turn.etag() {
            // It is not the root of the last pass, which has looked at the format.
            self.check_format().await?;
        }
        let standing = root.standing(SLICE, self.marks.root_mark(SLICE)?, false);
        let RootStanding::Merge(root) = standing else {
            return Ok(NameStep::NeedsRoots);
        };
        let before = change.stored_before(root.root());
        let standing = RootStanding::Merge(root);
        let (place, _) = self.take_place::<CoordBases>(standing).await?;
        self.load(SLICE, place.root.as_ref(), &mut turn.cache)
            .await?;
        if let Some(changed) = before {
            // What others have changed since is applied by the next request or pass.
            turn.applied = None;
            return self.finish(change, turn, changed).await;
        }
        let is_taken = self.is_taken_elsewhere(change, turn).await?;
        if let Some(path) = self.refresh(turn).await? {
            return catch_up(change, turn, [&path]);
        }
        if is_taken {
            let refused = change.call.refused(NfsStat3::NoEnt);
            return Ok(NameStep::Done(Box::new(refused)));
        }
        let request = Request {
            call: change.call.clone(),
            mtime_ns: change.mtime_ns,
            versions: change.versions.clone(),
        };
        let checked = self.blocking(move |vfs| check(vfs, &request)).await?;
        let prepared = match checked {
            Checked::Answer(reply) => return Ok(NameStep::Done(reply)),
            Checked::Unstored => return Ok(NameStep::Again),
            Checked::Possible(prepared) => *prepared,
        };
        let stored = turn.cache.stored.clone().unwrap_or_default();
        let area = &stored.listing.area;
        let edited = match edit_names(area, &prepared.edit, &prepared.seen) {
            Ok(edited) => edited,
            Err(NameEditError::TooDeep) => {
                let refused = change.call.refused(NfsStat3::NameTooLong);
                return Ok(NameStep::Done(Box::new(refused)));
            }
            Err(NameEditError::NotApplied) => {
                let given = prepared.edit.given.iter().map(|given| &given.path);
                return catch_up(change, turn, prepared.edit.taken.iter().chain(given));
            }
        };
        let EditedNames { area, changed } = edited;
        let changed = Arc::new(changed);
        if !changed.is_empty() {
            let mut listing = Listing::clone(&stored.listing);
            listing.area = area;
            listing.manifests.extend(prepared.manifests);
            listing.retain_needed_manifests();
            self.send(change, turn, (&place, listing), &changed, progress)
                .await?;
        }
        self.finish(change, turn, changed).await
    }

    /// Whether the store no longer has the name that a request takes, although this host knows it
    /// from there. Another host was faster then. The file can still be here, because it has an
    /// edit that the store lacks. It is a new one for all hosts once that is published.
    async fn is_taken_elsewhere(&self, change: &NameChange, turn: &CoordTurn) -> Result<bool> {
        let stored = turn.cache.stored.clone().unwrap_or_default();
        let call = change.call.clone();
        self.blocking(move |vfs| {
            let CheckedCall::Possible(paths) = vfs.check_call(&call)? else {
                return Ok(false);
            };
            let is_there = |path: &String| stored.listing.area.contains_key(path);
            let Some(path) = paths.taken.filter(|path| !is_there(path)) else {
                return Ok(false);
            };
            let bases: SliceBases<CoordBases> = read_slice(vfs.store())?;
            Ok(bases.bases.area.get(&path, None).is_some())
        })
        .await
    }

    /// Bring `shared/` up to date with the root that was read, unless it is. Returns the first path
    /// at which that is not possible now.
    async fn refresh(&self, turn: &mut CoordTurn) -> Result<Option<String>> {
        let etag = turn.etag();
        if etag.is_some() && turn.applied == etag {
            return Ok(None);
        }
        let stored = turn.cache.stored.clone().unwrap_or_default();
        let endpoint = self.endpoint;
        turn.applied = None;
        turn.changes += 1;
        let applied = self.blocking(move |vfs| {
            let local = LocalArea::read(vfs, &vfs.store().view()?, SLICE)?;
            let (known, unknown) = local.known();
            let bases: SliceBases<CoordBases> = read_slice(vfs.store())?;
            let there = &stored.listing.area;
            let merge = follow(&endpoint, &bases.bases.area, &known, &unknown, there);
            update_alone(
                vfs,
                CoordBases::NAME,
                |bases: &mut SliceBases<CoordBases>| {
                    bases.bases.area.record(&merge.agreed, false);
                    Ok(())
                },
            )?;
            apply_paths::<CoordBases>(vfs, &endpoint, &merge, &stored.listing.manifests, false)
        });
        let stopped_at = applied.await?.stopped_at;
        if stopped_at.is_none() {
            turn.applied = etag;
        }
        Ok(stopped_at)
    }

    /// Replace the root, and remember before that what it was to change.
    async fn send(
        &self,
        change: &NameChange,
        turn: &mut CoordTurn,
        (place, listing): (&Place, Listing),
        changed: &Changed,
        progress: &mut Progress,
    ) -> Result<()> {
        let (sent, changed) = (Arc::clone(&change.sent), Arc::clone(changed));
        // Nothing is noted in the local store. If this host stops before it has made the change
        // here, that comes from the store like the change of another host.
        let sending = move |_: &mut CoordBases, snapshot| {
            let mut sent = sent.lock().unwrap_or_else(PoisonError::into_inner);
            sent.push((snapshot, Arc::clone(&changed)));
        };
        let cache = &mut turn.cache;
        self.commit(
            place,
            listing,
            sending,
            |_: &mut CoordBases| {},
            cache,
            progress,
        )
        .await?;
        crash_point();
        // What an earlier request has uploaded in vain is of use if it is repeated.
        let stored = turn.cache.chunks();
        if stored.is_some_and(|stored| progress.chunks().is_subset(stored)) {
            progress.forget();
        }
        Ok(())
    }

    /// Make a change here that the store has.
    async fn finish(
        &self,
        change: &NameChange,
        turn: &mut CoordTurn,
        changed: Changed,
    ) -> Result<NameStep> {
        let (call, mtime_ns) = (change.call.clone(), change.mtime_ns);
        let was_applied = turn.applied.take().is_some();
        turn.changes += 1;
        let reply = self.blocking(move |vfs| {
            let note = |tx: &mut StoreTx<'_>| {
                update_in(
                    tx,
                    CoordBases::NAME,
                    |bases: &mut SliceBases<CoordBases>| {
                        for (path, value) in changed.iter() {
                            bases.bases.area.applied(path, value.as_ref());
                        }
                    },
                )
            };
            let decided = Decided {
                mtime_ns,
                note: &note,
            };
            Ok(vfs.finish_call(&call, &decided))
        });
        let reply = reply.await?;
        crash_point();
        if was_applied && reply.refusal().is_none() {
            turn.applied = turn.etag();
        }
        Ok(NameStep::Done(Box::new(reply)))
    }
}

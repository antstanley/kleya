//! Shows what another host contributes: objects first, and then the names that lead to them.

use super::{objects::ObjectCheck, tools::RepoTools};
use crate::{
    limits::CONTRIBUTION_TOOL_TIMEOUT, local_copy::keeper::LocalCopy,
    publication::has_shared_config, snapshot_sync::stage_files,
};
use space_core::{
    limits::{
        CONTRIBUTED_OBJECT_MEMORY_BYTES, LOCAL_EXTENT_BYTES, REPO_FILE_BYTES_MAX,
        SHARED_REFS_BYTES_MAX,
    },
    merkle::SnapshotBundle,
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload},
    shared::{
        contributed_branches, is_managed, pack_objects, read_refs, shown_refs, Branches,
        ContributedBranches, ContributedPack, LinkedFiles, Oid, RefName, RefValue, SharedEntry,
        CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS,
    },
    slices::CONTRIBUTED_ARTIFACTS,
    vcs::{ensure_managed_git_config, is_repository_config},
    Result, SpaceError,
};
use space_nfs::{storage::Contributed, NewObject, SharedChange, SpaceVfs, Staged};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    io::AsyncWriteExt as _,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard},
    task::JoinSet,
};
use tracing::{debug, info, warn};

/// Objects that are fetched and checked at the same time.
const FETCHES_MAX: usize = 8;
/// Objects that become visible together, at most, so that programs wait for no longer.
const BATCH_OBJECTS: usize = 128;
/// Their size.
const BATCH_BYTES: u64 = CONTRIBUTED_OBJECT_MEMORY_BYTES;
/// Chunks of a large object that are asked for ahead of the one that is needed.
const CHUNKS_AHEAD: usize = 8;
const OBJECT_MODE: u32 = 0o444;
/// Name of the tree without entries, which the first commit of a `jj` repository has.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const FILE_MODE: u32 = 0o644;
pub(super) const DIR_MODE: u32 = 0o755;
pub(crate) const GIT_DIR: &str = "repo/.git";
/// The config of a new repository, without the settings that every host has.
const NEW_CONFIG: &str = "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\
                          \tbare = true\n";
/// `info/exclude` of a new repository. macOS keeps extended attributes of `<name>` on a mount in a
/// file `._<name>` beside it. They never leave the host by themselves, but `jj` would commit them.
/// `uv` can make `.venv` a link, which a `.gitignore` with `.venv/` does not cover.
const NEW_EXCLUDE: &str =
    "# Extended attributes of macOS\n._*\n# Environment of uv, which can be a link\n.venv\n";
/// What earlier versions have written there.
const EARLIER_EXCLUDE: &str = "# Extended attributes of macOS\n._*\n";

/// Packs that need not be asked about again, because all of their objects were found here.
///
/// Each is remembered by its content and that of its index, not by its name: anybody can store
/// another pack or index under that. Asking takes seconds for a pack of a large repository.
#[derive(Default)]
pub struct HeldPacks {
    held: Mutex<BTreeSet<PackId>>,
    /// Held by whoever is adding the pack of that name. What another one has left unfinished can
    /// be deleted then.
    turns: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
}

type PackId = (Blake3Digest, Option<Blake3Digest>);

impl HeldPacks {
    fn packs(&self) -> MutexGuard<'_, BTreeSet<PackId>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for the turn to add the pack `name`.
    async fn turn(&self, name: &str) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
            // Nobody waits for a turn that only this list knows.
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            Arc::clone(turns.entry(name.to_owned()).or_default())
        };
        turn.lock_owned().await
    }

    /// Ask about all packs again.
    pub(crate) fn forget_all(&self) {
        self.packs().clear();
    }

    /// Ask about the packs of a contribution again.
    pub(super) fn forget(&self, linked: &LinkedFiles<'_>) {
        let mut packs = self.packs();
        for pack in linked.packs.values() {
            packs.remove(&pack_id(pack));
        }
    }
}

fn pack_id(pack: &ContributedPack<'_>) -> PackId {
    let content = |entry: &InodeEntry| match &entry.payload {
        InodePayload::SingleChunk { blake3 } => *blake3,
        InodePayload::Chunked { manifest_blake3 } => *manifest_blake3,
        InodePayload::Inline { data_b64 } => Blake3Digest::hash(data_b64.as_bytes()),
        _ => Blake3Digest::hash(b""),
    };
    (content(pack.pack), pack.index.map(content))
}

/// What to do about objects and packs of more than `CONTRIBUTED_OBJECT_MEMORY_BYTES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Large {
    /// Fetch them after the others.
    Fetch,
    /// Say that they are missing, so that nobody waits for them.
    Leave,
}

/// Applies contributions to the Space, which is mounted or a local copy.
#[derive(Clone)]
pub struct Applier {
    pub(crate) tools: RepoTools,
    pub(super) held_packs: Arc<HeldPacks>,
    vfs: Arc<SpaceVfs>,
    /// Directory outside of the mount for copies that tools work on.
    pub(crate) scratch: PathBuf,
    /// Kept by every thread that uses the Space, until it ends.
    guard: Arc<dyn Any + Send + Sync>,
    /// The local copy in which the commands work, if the Space is not mounted.
    pub(super) copy: Option<Arc<LocalCopy>>,
}

/// What a contribution says about the repository, once its objects are here.
#[derive(Default)]
pub struct Offered {
    /// The current commit of the workspace.
    pub head: Option<Oid>,
    /// Its branches, or `None` if the workspace carries none.
    pub branches: Option<ContributedBranches>,
    /// Why some of the objects are not here.
    pub problem: Option<String>,
    /// Whether large ones were left.
    pub lacks_large: bool,
}

/// How much of a contribution is shown or taken over.
#[derive(Default)]
pub struct Shown {
    /// Why a part of it is not.
    pub problem: Option<String>,
    /// Whether the reason is that commits are missing.
    pub lacks_commits: bool,
    /// Whether large objects have to be fetched for that.
    pub lacks_large: bool,
}

/// What to say of the ref `name`, whose commits are not here after everything was applied.
pub(crate) fn missing_commits(name: &RefName) -> String {
    format!(
        "commits of '{name}' are missing here and in the shared data. Update kleya on a host \
         that has them, and mount the Space there: it publishes them"
    )
}

/// Says that the shared ref `name` waits, because Git has locked it or the list of refs.
pub(crate) fn locked_ref(name: &RefName) -> String {
    format!(
        "the shared '{name}' is not applied, because a Git command has locked it, and new \
         operations of jj wait for it. If no such command is running, delete \
         'repo/.git/{name}.lock' and 'repo/.git/packed-refs.lock'"
    )
}

/// How a file of a snapshot is stored.
struct Stored {
    payload: InodePayload,
    manifest: Option<Vec<ChunkRef>>,
    size: u64,
}

impl Stored {
    fn of(bundle: &SnapshotBundle, entry: &InodeEntry) -> Result<Self> {
        let manifest = match &entry.payload {
            InodePayload::Chunked { manifest_blake3 } => {
                let manifest = bundle.manifests.get(manifest_blake3).cloned();
                Some(manifest.ok_or_else(|| SpaceError::Validation {
                    reason: format!("snapshot missing manifest {manifest_blake3}"),
                })?)
            }
            _ => None,
        };
        Ok(Self {
            payload: entry.payload.clone(),
            manifest,
            size: entry.size,
        })
    }

    fn chunks(&self) -> Vec<Blake3Digest> {
        match (&self.payload, &self.manifest) {
            (InodePayload::SingleChunk { blake3 }, _) => vec![*blake3],
            (_, Some(manifest)) => manifest.iter().map(|chunk| chunk.blake3).collect(),
            _ => Vec::new(),
        }
    }
}

/// Whether an error is about what was contributed, and not about reaching it.
const fn is_refusal(error: &SpaceError) -> bool {
    matches!(
        error,
        SpaceError::Validation { .. }
            | SpaceError::IntegrityMismatch { .. }
            | SpaceError::PayloadTooLarge { .. }
    )
}

impl Applier {
    /// Tools for a mounted Space.
    #[must_use]
    pub fn new(
        tools: RepoTools,
        held_packs: Arc<HeldPacks>,
        vfs: Arc<SpaceVfs>,
        guard: Arc<dyn Any + Send + Sync>,
        scratch: PathBuf,
    ) -> Self {
        Self {
            tools,
            held_packs,
            vfs,
            scratch,
            guard,
            copy: None,
        }
    }

    /// The same for a repository in a local copy. What this puts into the store is brought to the
    /// disk before Git needs it.
    #[must_use]
    pub fn in_copy(mut self, copy: Option<Arc<LocalCopy>>) -> Self {
        self.copy = copy;
        self
    }

    /// Have Git see the objects that the store has.
    async fn bring_objects(&self) -> Result<()> {
        match &self.copy {
            Some(copy) => copy.bring_objects().await,
            None => Ok(()),
        }
    }

    /// Say that the store has more objects than before.
    pub(crate) fn expect_objects(&self) {
        if let Some(copy) = &self.copy {
            copy.expect_objects();
        }
    }

    /// The Space.
    #[must_use]
    pub const fn vfs(&self) -> &Arc<SpaceVfs> {
        &self.vfs
    }

    /// Run `work` on a thread that may wait for the disk.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&SpaceVfs) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (vfs, guard) = (Arc::clone(&self.vfs), Arc::clone(&self.guard));
        let ended = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            work(&vfs)
        });
        let ended = ended.await;
        ended.map_err(|err| SpaceError::Io(std::io::Error::other(err)))?
    }

    /// Correct the Git config of this host.
    pub async fn correct_config(&self) {
        if let Err(error) = self.blocking(correct_config).await {
            debug!(%error, "the managed settings in repo/.git/config were not checked");
        }
    }

    /// Note under `name` which snapshot is shown, when nothing else has changed.
    pub async fn note_applied(&self, name: String, record: Vec<u8>) -> Result<()> {
        let noted = self.blocking(move |vfs| {
            vfs.change_shared(|change| change.put_meta(&name, &record).map(Some))
        });
        noted.await.map(drop)
    }

    async fn chunk(&self, digest: &Blake3Digest) -> Result<Arc<Vec<u8>>> {
        match self.vfs.flights().read_for_flush(digest).await {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(SpaceError::NotFound {
                key: format!("chunk {digest}"),
            }),
            Err(err) => Err(SpaceError::Io(std::io::Error::other(err))),
        }
    }

    /// A whole file, which has at most `max` bytes.
    async fn content(&self, stored: &Stored, max: usize) -> Result<Vec<u8>> {
        let size = usize::try_from(stored.size).unwrap_or(usize::MAX);
        if size > max {
            return Err(SpaceError::PayloadTooLarge {
                kind: "contributed file",
                bytes: size,
                max,
            });
        }
        let mut content = inline_bytes(&stored.payload)?;
        for digest in stored.chunks() {
            content.extend_from_slice(&self.chunk(&digest).await?);
        }
        if content.len() != size {
            return Err(SpaceError::Validation {
                reason: "a contributed file has another size than its entry says".into(),
            });
        }
        Ok(content)
    }

    /// Content of a file that a listing with these `manifests` has, of at most `max` bytes.
    pub(crate) async fn listed_content(
        &self,
        entry: &SharedEntry,
        manifests: &BTreeMap<Blake3Digest, Vec<ChunkRef>>,
        max: usize,
    ) -> Result<Vec<u8>> {
        let SharedEntry::File { payload, size, .. } = entry else {
            return Err(SpaceError::Validation {
                reason: "a file is listed as a directory".into(),
            });
        };
        let manifest = match payload {
            InodePayload::Chunked { manifest_blake3 } => manifests.get(manifest_blake3).cloned(),
            _ => None,
        };
        let stored = Stored {
            payload: payload.clone(),
            manifest,
            size: *size,
        };
        self.content(&stored, max).await
    }

    /// Install the objects of a contribution that are not here, the small ones first.
    ///
    /// One that cannot be used is left out, and is the problem that is returned beside what leads
    /// to the others.
    pub async fn install(
        &self,
        bundle: &SnapshotBundle,
        linked: &LinkedFiles<'_>,
        large_ones: Large,
    ) -> Result<Offered> {
        let has_objects = !linked.objects.is_empty() || !linked.packs.is_empty();
        let mut problem = None;
        let mut lacks_large = false;
        if has_objects {
            self.blocking(create_repository).await?;
            let wanted = linked.objects.keys().copied().collect();
            let mut missing = self.tools.missing_objects(&wanted).await?;
            // Git always says that it has this one, and `git fsck` that it is missing. If it is
            // here, it is not installed again.
            missing.extend(wanted.get(&Oid::new(EMPTY_TREE)?));
            let mut objects = Vec::with_capacity(missing.len());
            for oid in missing {
                let entry = linked.objects.get(&oid);
                let stored = entry.map(|entry| Stored::of(bundle, entry)).transpose()?;
                objects.extend(stored.map(|stored| (oid, stored)));
            }
            objects.sort_by_key(|(oid, stored)| (stored.size, *oid));
            let is_small =
                |(_, stored): &(Oid, Stored)| stored.size <= CONTRIBUTED_OBJECT_MEMORY_BYTES;
            let large = objects.split_off(objects.partition_point(is_small));
            self.install_small(objects, &mut problem).await?;
            // The packs are read with what they rely on.
            self.bring_objects().await?;
            let packs = self.install_packs(bundle, linked, large_ones, &mut problem);
            lacks_large = packs.await? || (large_ones == Large::Leave && !large.is_empty());
            if large_ones == Large::Fetch {
                for (oid, stored) in large {
                    let installed = self.install_large(&oid, &stored).await;
                    note_refusal(installed, &format!("object {oid}"), &mut problem)?;
                }
                self.bring_objects().await?;
            }
        }
        if lacks_large {
            problem.get_or_insert_with(|| "large objects are still being fetched".into());
        }
        Ok(Offered {
            head: linked.head,
            branches: self.branches(bundle, linked).await?,
            problem,
            lacks_large,
        })
    }

    /// The branches of a contribution, or `None` if it carries none.
    pub(crate) async fn branches(
        &self,
        bundle: &SnapshotBundle,
        linked: &LinkedFiles<'_>,
    ) -> Result<Option<ContributedBranches>> {
        let Some(entry) = linked.refs else {
            return Ok(None);
        };
        let stored = Stored::of(bundle, entry)?;
        let content = self.content(&stored, SHARED_REFS_BYTES_MAX).await?;
        let refs = read_refs(Some(&content), [])?;
        Ok(Some(contributed_branches(&refs)))
    }

    async fn install_small(
        &self,
        objects: Vec<(Oid, Stored)>,
        problem: &mut Option<String>,
    ) -> Result<()> {
        let mut waiting = objects.into_iter();
        let mut fetching = JoinSet::new();
        let (mut batch, mut bytes) = (BTreeMap::new(), 0);
        loop {
            while fetching.len() < FETCHES_MAX {
                let Some((oid, stored)) = waiting.next() else {
                    break;
                };
                let applier = self.clone();
                fetching.spawn(async move {
                    let size = stored.size;
                    (oid, size, applier.checked_object(&oid, stored).await)
                });
            }
            let Some(fetched) = fetching.join_next().await else {
                break;
            };
            let (oid, size, object) = fetched.map_err(std::io::Error::other)?;
            if let Some(object) = note_refusal(object, &format!("object {oid}"), problem)? {
                batch.insert(oid, object);
                bytes += size;
            }
            if batch.len() >= BATCH_OBJECTS || bytes >= BATCH_BYTES {
                self.show_objects(std::mem::take(&mut batch)).await?;
                bytes = 0;
            }
        }
        self.show_objects(batch).await
    }

    async fn show_objects(&self, batch: BTreeMap<Oid, Staged>) -> Result<()> {
        let shown = self.blocking(move |vfs| vfs.install_objects(batch));
        shown.await?;
        self.expect_objects();
        Ok(())
    }

    async fn checked_object(&self, oid: &Oid, stored: Stored) -> Result<Staged> {
        let max = usize::try_from(CONTRIBUTED_OBJECT_MEMORY_BYTES).unwrap_or(usize::MAX);
        let content = self.content(&stored, max).await?;
        let mut check = ObjectCheck::default();
        check.update(&content)?;
        check.finish(oid)?;
        let stored = (stored.payload, stored.manifest);
        Ok(Staged::contributed(OBJECT_MODE, content, stored))
    }

    /// Install an object piece by piece. It has no name until all of it is checked.
    async fn install_large(&self, oid: &Oid, stored: &Stored) -> Result<()> {
        let object = self.blocking(SpaceVfs::begin_object).await?;
        let object = Arc::new(Mutex::new(object));
        let mut check = ObjectCheck::default();
        let mut buffer = Vec::with_capacity(2 * LOCAL_EXTENT_BYTES);
        let chunks = stored.chunks();
        let fetched = async {
            for (at, digest) in chunks.iter().enumerate() {
                let ahead = chunks.iter().skip(at + 1).take(CHUNKS_AHEAD);
                self.vfs
                    .flights()
                    .prefetch(&ahead.copied().collect::<Vec<_>>());
                let bytes = self.chunk(digest).await?;
                check.update(&bytes)?;
                buffer.extend_from_slice(&bytes);
                let rest = buffer.split_off(buffer.len() - buffer.len() % LOCAL_EXTENT_BYTES);
                self.append(&object, std::mem::replace(&mut buffer, rest))
                    .await?;
            }
            self.append(&object, buffer).await?;
            check.finish(oid)
        };
        let fetched = fetched.await;
        let oid = *oid;
        self.blocking(move |vfs| {
            let object = object.lock().unwrap_or_else(PoisonError::into_inner);
            match fetched {
                Ok(()) => vfs.finish_object(&object, &oid),
                Err(err) => {
                    vfs.drop_object(&object)?;
                    Err(err)
                }
            }
        })
        .await?;
        self.expect_objects();
        Ok(())
    }

    /// Append `data` to `object`: whole extents, or its end.
    async fn append(&self, object: &Arc<Mutex<NewObject>>, data: Vec<u8>) -> Result<()> {
        let object = Arc::clone(object);
        self.blocking(move |vfs| {
            let mut object = object.lock().unwrap_or_else(PoisonError::into_inner);
            let mut extents = data.chunks(LOCAL_EXTENT_BYTES);
            extents.try_for_each(|extent| vfs.append_object(&mut object, extent))
        })
        .await
    }

    /// Have Git check each pack with an object that is not here, and index it. Returns whether
    /// large ones were left.
    async fn install_packs(
        &self,
        bundle: &SnapshotBundle,
        linked: &LinkedFiles<'_>,
        large_ones: Large,
        problem: &mut Option<String>,
    ) -> Result<bool> {
        let (mut lacks_large, mut has_added) = (false, false);
        let mut packs: Vec<_> = linked.packs.iter().collect();
        packs.sort_by_key(|(id, pack)| (pack.pack.size, *id));
        for (id, contributed) in packs {
            let content = pack_id(contributed);
            if self.held_packs.packs().contains(&content) {
                continue;
            }
            if let Some(index) = contributed.index {
                let index = Stored::of(bundle, index)?;
                let index = self.content(&index, REPO_FILE_BYTES_MAX).await;
                // It is of no use here but to say that the pack is not needed.
                let objects = index.and_then(|index| pack_objects(&index));
                if let Ok(objects) = objects {
                    let objects = objects.into_iter().collect();
                    if self.tools.has_objects(&objects).await? {
                        self.held_packs.packs().insert(content);
                        continue;
                    }
                }
            }
            let stored = Stored::of(bundle, contributed.pack)?;
            if large_ones == Large::Leave && stored.size > CONTRIBUTED_OBJECT_MEMORY_BYTES {
                lacks_large = true;
                continue;
            }
            let installed = self.install_pack(&stored).await;
            if note_refusal(installed, &format!("pack {id}"), problem)?.is_some() {
                self.held_packs.packs().insert(content);
                has_added = true;
            }
        }
        if let Some(copy) = self.copy.as_ref().filter(|_| has_added) {
            // Git has written them to the disk. The store needs them before a ref of it does.
            copy.pass(CONTRIBUTION_TOOL_TIMEOUT).await?;
        }
        Ok(lacks_large)
    }

    async fn install_pack(&self, stored: &Stored) -> Result<()> {
        // Git names a pack by the checksum at its end.
        let chunks = stored.chunks();
        let mut end = inline_bytes(&stored.payload)?;
        for digest in chunks.iter().rev().take(2).rev() {
            end.extend_from_slice(&self.chunk(digest).await?);
        }
        let refused = |reason: &str| SpaceError::Validation {
            reason: format!("a contributed Git pack is refused: {reason}"),
        };
        let checksum = end.last_chunk().copied();
        let checksum = checksum.ok_or_else(|| refused("it is too short"))?;
        let expected = Oid::from_bytes(checksum)?.to_string();
        let mut begin = inline_bytes(&stored.payload)?;
        if let Some(first) = chunks.first() {
            begin = self.chunk(first).await?.to_vec();
        }
        let _turn = self.held_packs.turn(&expected).await;
        self.vfs.expect_pack(&expected);
        // What was begun before the daemon or the mount was stopped is of no use.
        self.drop_unfinished(&begin).await?;
        let added = self.feed_pack(&begin, &chunks).await;
        if !matches!(added, Ok(Ok(_))) {
            self.drop_unfinished(&begin).await?;
        }
        let added = added?.map_err(|reason| refused(&reason))?;
        if added != expected {
            return Err(refused("its name does not follow from its content"));
        }
        self.blocking(move |vfs| mark_pack(vfs, &expected)).await
    }

    /// Give a pack to Git: `begin`, and then all `chunks` but the first. Returns its name, or why
    /// Git refuses it.
    async fn feed_pack(
        &self,
        begin: &[u8],
        chunks: &[Blake3Digest],
    ) -> Result<std::result::Result<String, String>> {
        let not_fetched = Mutex::new(None);
        let failure = &not_fetched;
        let added = self.tools.index_pack(|mut stdin| async move {
            stdin.write_all(begin).await?;
            for (at, digest) in chunks.iter().enumerate().skip(1) {
                let ahead = chunks.iter().skip(at + 1).take(CHUNKS_AHEAD);
                self.vfs
                    .flights()
                    .prefetch(&ahead.copied().collect::<Vec<_>>());
                match self.chunk(digest).await {
                    Ok(bytes) => stdin.write_all(&bytes).await?,
                    Err(err) => {
                        *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(err);
                        break;
                    }
                }
            }
            stdin.shutdown().await?;
            Ok(())
        });
        let added = added.await;
        let not_fetched = not_fetched.into_inner();
        match not_fetched.unwrap_or_else(PoisonError::into_inner) {
            Some(err) => Err(err),
            None => added,
        }
    }

    async fn drop_unfinished(&self, begin: &[u8]) -> Result<()> {
        let begin = begin.to_vec();
        if let Some(copy) = &self.copy {
            return copy.drop_unfinished_packs(begin).await;
        }
        let dropped = self.blocking(move |vfs| vfs.drop_unfinished_packs(&begin));
        dropped.await.map(drop)
    }

    /// Of `refs`, those whose commits are here with everything that they lead to.
    pub async fn complete(&self, refs: Branches) -> Result<(Branches, BTreeSet<RefName>)> {
        if refs.is_empty() {
            return Ok((refs, BTreeSet::new()));
        }
        self.bring_objects().await?;
        let tips = refs.values().copied().collect();
        let complete = self.tools.complete_ones(tips).await?;
        let (refs, rest): (Branches, Branches) = refs
            .into_iter()
            .partition(|(_, oid)| complete.contains(oid));
        Ok((refs, rest.into_keys().collect()))
    }

    /// Show a contribution below `place`, the name of the workspace or of the quarantine that has
    /// it, instead of what is shown there. If that is all of it, store the value of `note` under
    /// its name as well. Large objects are left.
    pub async fn show(
        &self,
        place: &str,
        bundle: Option<&SnapshotBundle>,
        linked: &LinkedFiles<'_>,
        note: Option<(String, Vec<u8>)>,
    ) -> Result<Shown> {
        let mut offered = match bundle {
            Some(bundle) => self.install(bundle, linked, Large::Leave).await?,
            None => Offered::default(),
        };
        let branches = offered.branches.unwrap_or_default().branches;
        let (shown, _) = shown_refs(&place, offered.head, &branches);
        let (shown, incomplete) = self.complete(shown).await?;
        // `None` stands for artifacts that cannot be used. Those that are shown stay then.
        let artifacts = bundle.zip(linked.artifacts).map(|(bundle, root)| {
            let files = bundle.artifact_files(&root)?;
            stage_files(bundle, &files)
        });
        let artifacts = note_refusal(artifacts.transpose(), "artifacts", &mut offered.problem)?;
        let lacks_large = offered.lacks_large;
        if !incomplete.is_empty() && !lacks_large {
            // Git may have deleted objects that were here.
            self.held_packs.forget(linked);
        }
        // A ref that waits for a large object is not one whose commits nobody has.
        let lacks_commits = offered.problem.is_none() && !incomplete.is_empty();
        let problem = offered.problem.or_else(|| {
            let first = incomplete.first()?;
            Some(missing_commits(first))
        });
        let note = note.filter(|_| problem.is_none());
        let place = place.to_owned();
        let changed = self.blocking(move |vfs| {
            vfs.change_shared(|change| {
                if !show_refs(change, &place, &shown, &incomplete)? {
                    return Ok(None);
                }
                let place = format!("{CONTRIBUTED_ARTIFACTS}/{place}");
                match artifacts {
                    Some(Some(artifacts)) => change.put(&place, artifacts)?,
                    Some(None) => {
                        change.remove(&place)?;
                    }
                    None => {}
                }
                if let Some((name, value)) = note {
                    change.put_meta(&name, &value)?;
                }
                Ok(Some(()))
            })
        });
        if changed.await?.is_none() {
            return Err(locked());
        }
        Ok(Shown {
            problem,
            lacks_commits,
            lacks_large,
        })
    }
}

pub(super) fn locked() -> SpaceError {
    SpaceError::Conflict {
        reason: "a Git command has locked the refs".into(),
    }
}

/// Keep the first refusal in `problem`, and return any other error.
fn note_refusal<T>(
    result: Result<T>,
    what: &str,
    problem: &mut Option<String>,
) -> Result<Option<T>> {
    match result {
        Ok(done) => Ok(Some(done)),
        Err(error) if is_refusal(&error) => {
            warn!(what, %error, "a contribution is not used");
            problem.get_or_insert_with(|| format!("{what}: {error}"));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Content of a file that is small enough to be in its entry, and otherwise nothing.
pub(super) fn inline_content(entry: &InodeEntry) -> Result<Vec<u8>> {
    inline_bytes(&entry.payload)
}

fn inline_bytes(payload: &InodePayload) -> Result<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    match payload {
        InodePayload::Inline { data_b64 } => {
            let decoded = B64.decode(data_b64);
            decoded.map_err(|err| SpaceError::Validation {
                reason: format!("a contributed file is damaged: {err}"),
            })
        }
        _ => Ok(Vec::new()),
    }
}

/// Make `repo/.git` an empty repository of Git, unless it is one.
///
/// Every host has one from the first mount on, since any can receive commits, and programs may
/// have asked for its files before.
pub fn create_repository(vfs: &SpaceVfs) -> Result<()> {
    let created = vfs.change_shared(|change| {
        if change.exists(&format!("{GIT_DIR}/HEAD"))? {
            return Ok(None);
        }
        let file = |content: &[u8]| Staged::local(FILE_MODE, content.to_vec());
        let dir = || Staged::dir(DIR_MODE, BTreeMap::new());
        let info = BTreeMap::from([("exclude".to_owned(), file(NEW_EXCLUDE.as_bytes()))]);
        let entries = [
            (
                "config",
                file(&ensure_managed_git_config(NEW_CONFIG.as_bytes())),
            ),
            ("info", Staged::dir(DIR_MODE, info)),
            ("objects", dir()),
            ("refs", dir()),
            // It makes the directory a repository.
            ("HEAD", file(b"ref: refs/heads/main\n")),
        ];
        for (name, entry) in entries {
            let path = format!("{GIT_DIR}/{name}");
            if !change.exists(&path)? {
                change.put(&path, entry)?;
            }
        }
        Ok(Some(()))
    });
    created.map(drop)
}

/// Give `repo/.git/config` the settings that every host has, if it lacks one or has another value.
/// A program may have changed them, or replaced the repository.
///
/// While Git writes the file itself, it is left for the next time. An empty file is left alone,
/// since a program may be about to write it. So is one that has lost the settings that this host
/// shared: with the managed ones it would look as if the others had been deleted. The next pass
/// over the shared data gives them back.
///
/// Once the repository is on the disk of a local copy, only programs change the file.
pub fn correct_config(vfs: &SpaceVfs) -> Result<()> {
    let path = format!("{GIT_DIR}/config");
    let corrected = vfs.change_shared(|change| {
        if change.is_copied()? {
            return Ok(None);
        }
        let before = change.read(&path)?;
        let Some(before) = before.filter(|content| !content.is_empty()) else {
            return Ok(None);
        };
        if !is_repository_config(&before) && has_shared_config(vfs.store())? {
            return Ok(None);
        }
        let after = ensure_managed_git_config(&before);
        if after == before || change.exists(&format!("{path}.lock"))? {
            return Ok(None);
        }
        let mode = change.inode(&path)?.map_or(FILE_MODE, |inode| inode.mode);
        change.put(&path, Staged::local(mode, after)).map(Some)
    });
    if corrected?.is_some() {
        info!("corrected the managed settings in repo/.git/config");
    }
    Ok(())
}

/// Bring `repo/.git/info/exclude` up to date if it still is what an earlier version has written.
pub fn renew_exclude(vfs: &SpaceVfs) -> Result<()> {
    let path = format!("{GIT_DIR}/info/exclude");
    let renewed = vfs.change_shared(|change| {
        if change.read(&path)?.as_deref() != Some(EARLIER_EXCLUDE.as_bytes()) {
            return Ok(None);
        }
        let mode = change.inode(&path)?.map_or(FILE_MODE, |inode| inode.mode);
        let new = Staged::local(mode, NEW_EXCLUDE.as_bytes().to_vec());
        change.put(&path, new).map(Some)
    });
    renewed.map(drop)
}

/// Whether a contribution of this host needs answers of Git or `jj`, which read the repository
/// through the mount.
pub fn needs_tools(vfs: &SpaceVfs) -> Result<bool> {
    let needed = vfs.change_shared(|change| {
        let mut is_needed = change.exists(&format!("{GIT_DIR}/packed-refs"))?
            || change.exists("repo/.jj/repo/store/type")?;
        // The directories are there from the beginning.
        for dir in ["refs", "worktrees"] {
            is_needed = is_needed || !change.files(&format!("{GIT_DIR}/{dir}"))?.is_empty();
        }
        Ok(is_needed.then_some(()))
    });
    Ok(needed?.is_some())
}

/// Mark the files of a pack as those of another host.
fn mark_pack(vfs: &SpaceVfs, id: &str) -> Result<()> {
    let mut inos = Vec::new();
    vfs.change_shared(|change| {
        for end in ["pack", "idx", "rev"] {
            let path = format!("{GIT_DIR}/objects/pack/pack-{id}.{end}");
            // On a copy, a pass marks them when it brings them into the store.
            inos.extend(change.ino(&path)?);
        }
        Ok(None::<()>)
    })?;
    vfs.set_contributed(&inos, Some(Contributed::Unneeded))
}

/// Whether Git is changing one of `files`, the paths of refs below `.git/`, or their list.
pub(crate) fn is_locked<'a>(
    change: &SharedChange<'_>,
    files: impl IntoIterator<Item = &'a str>,
) -> Result<bool> {
    for file in ["packed-refs"].into_iter().chain(files) {
        if change.exists(&format!("{GIT_DIR}/{file}.lock"))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where the refs of `place` can be: now, and before they are moved.
fn places_of(place: &str) -> [String; 2] {
    [CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS].map(|dir| format!("{dir}/{place}"))
}

/// Remove everything that is shown below `place`. Returns `false`, and changes nothing, if Git has
/// locked one of the refs.
pub(crate) fn hide(change: &mut SharedChange<'_>, place: &str) -> Result<bool> {
    let dirs = places_of(place);
    for dir in &dirs {
        let refs = refs_at(change, dir)?;
        if is_locked(change, refs.keys().map(String::as_str))? {
            return Ok(false);
        }
    }
    for dir in &dirs {
        replace_refs(change, dir, &Branches::new())?;
    }
    change.remove(&format!("{CONTRIBUTED_ARTIFACTS}/{place}"))?;
    Ok(true)
}

/// Whether something is shown below `place`.
pub(crate) fn is_shown(change: &SharedChange<'_>, place: &str) -> Result<bool> {
    for dir in places_of(place) {
        if change.exists(&format!("{GIT_DIR}/{dir}"))? || !own_refs_at(change, &dir)?.is_empty() {
            return Ok(true);
        }
    }
    change.exists(&format!("{CONTRIBUTED_ARTIFACTS}/{place}"))
}

/// Replace the refs below `refs/space/<place>/`, except the `incomplete` ones. Returns
/// `false` if Git has locked one of them.
pub(super) fn show_refs(
    change: &mut SharedChange<'_>,
    place: &str,
    shown: &Branches,
    incomplete: &BTreeSet<RefName>,
) -> Result<bool> {
    let place = format!("{CONTRIBUTED_REFS}/{place}");
    let names = shown.keys().map(RefName::as_str);
    if is_locked(change, names)? {
        return Ok(false);
    }
    let mut refs = shown.clone();
    let before = own_refs_at(change, &place)?;
    let kept = before.into_iter();
    refs.extend(kept.filter(|(name, _)| incomplete.contains(name)));
    replace_refs(change, &place, &refs)?;
    Ok(true)
}

/// The refs below `place`, which only this daemon changes. Git may have put them into the list
/// `packed-refs`, but that of a repository on a disk can have older ones than the store.
pub(super) fn own_refs_at(change: &SharedChange<'_>, place: &str) -> Result<Branches> {
    let is_below = |name: &str| {
        let below = name.strip_prefix(place);
        below.is_some_and(|below| below.starts_with('/'))
    };
    let mut refs = Branches::new();
    if !change.is_copied()? {
        let packed = change.read(&format!("{GIT_DIR}/packed-refs"))?;
        let packed = packed.unwrap_or_default();
        let packed = String::from_utf8_lossy(&packed);
        let listed = packed.lines().filter_map(|line| line.split_once(' '));
        let listed = listed.filter(|(_, name)| is_below(name));
        refs.extend(listed.filter_map(|(oid, name)| {
            let name = RefName::new(name).ok()?;
            Some((name, Oid::new(oid).ok()?))
        }));
    }
    for (name, content) in refs_at(change, place)? {
        let oid = std::str::from_utf8(&content).ok();
        let oid = oid.and_then(|oid| Oid::new(oid.trim_end()).ok());
        refs.extend(
            RefName::new(name)
                .ok()
                .filter(|name| is_below(name.as_str()))
                .zip(oid),
        );
    }
    Ok(refs)
}

/// Contents of the files of refs below `place`, by their names.
pub(super) fn refs_at(change: &SharedChange<'_>, place: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut found = BTreeMap::new();
    for path in change.files(&format!("{GIT_DIR}/{place}"))? {
        let name = path.strip_prefix(&format!("{GIT_DIR}/"));
        let name = name.unwrap_or(&path).to_owned();
        found.insert(name, change.read(&path)?.unwrap_or_default());
    }
    Ok(found)
}

/// Have exactly `refs` below `place`, which only this daemon changes.
pub(crate) fn replace_refs(
    change: &mut SharedChange<'_>,
    place: &str,
    refs: &Branches,
) -> Result<()> {
    let before = refs_at(change, place)?;
    let after: BTreeMap<String, Vec<u8>> = refs
        .iter()
        .map(|(name, oid)| (name.to_string(), format!("{oid}\n").into_bytes()))
        .collect();
    unpack_own_refs(change, place)?;
    // A program may have made a ref with the name of a directory on the way.
    let below = format!("{GIT_DIR}/{place}/_");
    if let Some(path) = change.obstacle(&below)? {
        let name = path.strip_prefix(GIT_DIR).unwrap_or(path);
        if is_managed(name.trim_start_matches('/')) {
            change.remove(path)?;
        }
    }
    if before != after {
        change.remove(&format!("{GIT_DIR}/{place}"))?;
        for (name, content) in after {
            change.put(
                &format!("{GIT_DIR}/{name}"),
                Staged::local(FILE_MODE, content),
            )?;
        }
    }
    Ok(())
}

/// Remove the refs of the daemon below `place` from the list `packed-refs`, and those that a
/// program has made with the name of a directory on the way there.
///
/// The list of a repository that is on a disk says only what Git has packed there. Those in it do
/// not count, and Git itself deletes them there.
pub(super) fn unpack_own_refs(change: &mut SharedChange<'_>, place: &str) -> Result<()> {
    if change.is_copied()? {
        return Ok(());
    }
    let is_at = |path: &str, dir: &str| {
        let below = path.strip_prefix(dir);
        below.is_some_and(|below| below.is_empty() || below.starts_with('/'))
    };
    unpack_refs(change, |name| {
        is_at(name, place) || is_managed(name) && is_at(place, name)
    })
}

/// Remove the refs that `is_removed` names from the list `packed-refs`.
pub(crate) fn unpack_refs(
    change: &mut SharedChange<'_>,
    is_removed: impl Fn(&str) -> bool,
) -> Result<()> {
    let path = format!("{GIT_DIR}/packed-refs");
    let Some(packed) = change.read(&path)? else {
        return Ok(());
    };
    if let Some(rest) = without_refs(&packed, is_removed) {
        change.put(&path, Staged::local(FILE_MODE, rest))?;
    }
    Ok(())
}

/// The lines of `packed` without the refs that `is_removed` names, or `None` if there are none.
fn without_refs(packed: &[u8], is_removed: impl Fn(&str) -> bool) -> Option<Vec<u8>> {
    let (mut rest, mut removes) = (Vec::with_capacity(packed.len()), false);
    for line in packed.split_inclusive(|byte| *byte == b'\n') {
        // A line that begins like this belongs to the ref before it.
        if !line.starts_with(b"^") {
            let text = String::from_utf8_lossy(line);
            let name = text.trim_end().split_once(' ').map(|(_, name)| name);
            removes = !line.starts_with(b"#") && name.is_some_and(&is_removed);
        }
        if !removes {
            rest.extend_from_slice(line);
        }
    }
    (rest.len() < packed.len()).then_some(rest)
}

/// Write `refs` as files of their own, or delete them. Nothing has locked them.
pub(crate) fn change_refs(
    change: &mut SharedChange<'_>,
    refs: &BTreeMap<RefName, Option<RefValue>>,
) -> Result<()> {
    unpack_refs(change, |name| {
        RefName::new(name).is_ok_and(|name| refs.contains_key(&name))
    })?;
    let path = |name: &RefName| format!("{GIT_DIR}/{name}");
    // Deletions come first, because `a` can only become a file once `a/b` is gone.
    for (name, _) in refs.iter().filter(|(_, value)| value.is_none()) {
        change.remove(&path(name))?;
    }
    for (name, value) in refs {
        if let Some(value) = value {
            let content = value.to_file().into_bytes();
            change.put(&path(name), Staged::local(FILE_MODE, content))?;
        }
    }
    Ok(())
}

/// Add `refs` to the list `packed-refs`, which nothing has locked, in place of those with the same
/// names there. Thousands of files would take longer to write and to read.
///
/// `peeled` has what each object leads to that a tag can be.
pub(crate) fn pack_refs(
    change: &mut SharedChange<'_>,
    refs: &Branches,
    peeled: &BTreeMap<Oid, Oid>,
) -> Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    let path = format!("{GIT_DIR}/packed-refs");
    let packed = change.read(&path)?.unwrap_or_default();
    let packed = with_refs(&packed, refs, peeled);
    change.put(&path, Staged::local(FILE_MODE, packed))
}

/// The list `packed` with `refs`, in the order that its first line promises. That line also says
/// that a tag is followed by what it leads to: Git takes one that is not for no tag.
fn with_refs(packed: &[u8], refs: &Branches, peeled: &BTreeMap<Oid, Oid>) -> Vec<u8> {
    // A list without such a line does not say what its tags lead to, and is not known to be sorted.
    let mut header: Vec<u8> = if packed.trim_ascii().is_empty() {
        b"# pack-refs with: peeled fully-peeled sorted \n".to_vec()
    } else {
        b"# pack-refs with: sorted \n".to_vec()
    };
    // The lines of each ref by its name: Git searches the list by the order of its bytes.
    let mut lines: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut last = None;
    for line in packed.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"#") {
            header = line.to_vec();
            continue;
        }
        if !line.starts_with(b"^") {
            let name = line.trim_ascii_end().splitn(2, |byte| *byte == b' ').nth(1);
            last = name.map(<[u8]>::to_vec);
        }
        if let Some(name) = &last {
            lines
                .entry(name.clone())
                .or_default()
                .extend_from_slice(line);
        }
    }
    for (name, oid) in refs {
        let mut line = format!("{oid} {name}\n");
        if let Some(target) = peeled.get(oid).filter(|target| *target != oid) {
            line.extend(["^", &target.to_string(), "\n"]);
        }
        lines.insert(name.as_str().into(), line.into_bytes());
    }
    lines.into_values().fold(header, |mut list, line| {
        list.extend(line);
        list
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contributions::earlier::drop_earlier_refs;
    use space_core::model::SpaceName;
    use space_nfs::{ColdReadPolicy, EncryptedLocalStore, OfflineChunkHydrator};

    fn open_store(dir: &std::path::Path) -> SpaceVfs {
        let store = EncryptedLocalStore::open(&dir.join("store"), [7; 32], 1 << 20).unwrap();
        SpaceVfs::new(
            SpaceName::new("work").unwrap(),
            Arc::new(store),
            Arc::new(OfflineChunkHydrator),
            ColdReadPolicy::default(),
        )
        .unwrap()
    }

    fn put(vfs: &SpaceVfs, name: &str, content: &str) {
        let content = Staged::local(FILE_MODE, content.as_bytes().to_vec());
        let path = format!("{GIT_DIR}/{name}");
        let made = vfs.change_shared(|change| change.put(&path, content).map(Some));
        made.unwrap();
    }

    fn shows(vfs: &SpaceVfs, place: &str) -> bool {
        let mut shows = false;
        let look = |change: &mut SharedChange<'_>| {
            shows = is_shown(change, place)?;
            Ok(None::<()>)
        };
        vfs.change_shared(look).unwrap();
        shows
    }

    #[test]
    fn a_place_is_shown_and_hidden_wherever_git_has_its_refs() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open_store(dir.path());
        let (place, oid) = ("a@epoch-1", "1".repeat(40));
        create_repository(&vfs).unwrap();
        assert!(!shows(&vfs, place));
        for refs in [CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS] {
            for is_packed in [true, false] {
                let name = format!("{refs}/{place}/topic");
                if is_packed {
                    let line = format!("{oid} {name}\n");
                    put(&vfs, "packed-refs", &line);
                } else {
                    put(&vfs, &name, &oid);
                }
                assert!(shows(&vfs, place), "{name} {is_packed}");
                assert!(!shows(&vfs, "a@epoch-2") && !shows(&vfs, "a"));
                let hidden = vfs.change_shared(|change| hide(change, place).map(Some));
                assert_eq!(hidden.unwrap(), Some(true));
                assert!(!shows(&vfs, place), "{name} {is_packed}");
            }
        }
    }

    #[test]
    fn earlier_refs_stay_while_git_has_locked_one() {
        let earlier = format!("{EARLIER_CONTRIBUTED_REFS}/a/main");
        let oid = "1".repeat(40);
        for lock in [format!("{earlier}.lock"), "packed-refs.lock".to_owned()] {
            let dir = tempfile::tempdir().unwrap();
            let vfs = open_store(dir.path());
            create_repository(&vfs).unwrap();
            put(&vfs, &earlier, &oid);
            put(&vfs, &lock, "");
            assert!(!drop_earlier_refs(&vfs).unwrap(), "{lock}");
            assert!(shows(&vfs, "a"));
            let path = format!("{GIT_DIR}/{lock}");
            let removed = vfs.change_shared(|change| change.remove(&path).map(Some));
            removed.unwrap();
            assert!(drop_earlier_refs(&vfs).unwrap());
            assert!(!drop_earlier_refs(&vfs).unwrap());
            // It was never copied before, so it is now.
            assert!(shows(&vfs, "a"));
        }
    }

    #[test]
    fn refs_are_added_to_the_list_where_git_looks_for_them() {
        let oid = |first: u8| Oid::from_bytes([first; 20]).unwrap();
        let refs = |names: &[(&str, u8)]| -> Branches {
            let names = names.iter();
            names
                .map(|(name, first)| (RefName::new(*name).unwrap(), oid(*first)))
                .collect()
        };
        let packed = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{} refs/heads/main\n\
             {} refs/tags/v1\n^{}\n",
            oid(1),
            oid(2),
            oid(3)
        );
        let added = refs(&[("refs/jj/keep/b", 5), ("refs/jj/keep/a", 4)]);
        let expected = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{} refs/heads/main\n\
             {} refs/jj/keep/a\n{} refs/jj/keep/b\n{} refs/tags/v1\n^{}\n",
            oid(1),
            oid(4),
            oid(5),
            oid(2),
            oid(3)
        );
        let none = BTreeMap::new();
        let listed = with_refs(packed.as_bytes(), &added, &none);
        assert_eq!(String::from_utf8(listed.clone()).unwrap(), expected);
        assert_eq!(with_refs(&listed, &added, &none), listed);
        // A tag that is replaced leaves nothing of the old one.
        let tag = refs(&[("refs/tags/v1", 6)]);
        let without = with_refs(&listed, &tag, &[(oid(6), oid(6))].into());
        assert!(!String::from_utf8(without).unwrap().contains('^'));
        let with = with_refs(&listed, &tag, &[(oid(6), oid(7))].into());
        let end = format!("{} refs/tags/v1\n^{}\n", oid(6), oid(7));
        let with = String::from_utf8(with).unwrap();
        assert!(
            with.ends_with(&end) && with.matches('^').count() == 1,
            "{with}"
        );
        // Git would not look for the commit of a tag if the first line said that it is there.
        let bare = format!("{} refs/tags/v0\n", oid(8));
        let listed = with_refs(bare.as_bytes(), &tag, &none);
        let expected = format!(
            "# pack-refs with: sorted \n{} refs/tags/v0\n{} refs/tags/v1\n",
            oid(8),
            oid(6)
        );
        assert_eq!(String::from_utf8(listed).unwrap(), expected);
        let listed = with_refs(b"", &refs(&[("refs/jj/keep/a", 4)]), &none);
        let expected = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{} refs/jj/keep/a\n",
            oid(4)
        );
        assert_eq!(String::from_utf8(listed).unwrap(), expected);
    }

    #[test]
    fn a_packed_ref_is_removed_with_what_it_points_to() {
        let packed = b"# pack-refs with: peeled fully-peeled sorted \n\
            1 refs/heads/main\n2 refs/space/a/x\n^3\n4 refs/tags/v1\n^5\n";
        let removed = |name: &str| name.starts_with("refs/space/a/");
        let rest = without_refs(packed, removed).unwrap();
        let expected = b"# pack-refs with: peeled fully-peeled sorted \n\
            1 refs/heads/main\n4 refs/tags/v1\n^5\n";
        assert_eq!(rest, expected);
        assert_eq!(without_refs(&rest, removed), None);
        assert_eq!(without_refs(b"", removed), None);
    }

    #[test]
    fn a_pack_is_remembered_with_its_index_and_not_by_its_name() {
        let entry = |payload| InodeEntry {
            name: "file".into(),
            mode: FILE_MODE,
            size: 1,
            mtime_ns: 0,
            payload,
        };
        let digest = |of: &str| Blake3Digest::hash(of.as_bytes());
        let pack = entry(InodePayload::Chunked {
            manifest_blake3: digest("pack"),
        });
        let index = entry(InodePayload::SingleChunk {
            blake3: digest("index"),
        });
        let other = entry(InodePayload::Inline {
            data_b64: String::new(),
        });
        let linked = |pack, index| LinkedFiles {
            packs: [("1".repeat(40), ContributedPack { pack, index })].into(),
            ..LinkedFiles::default()
        };
        let ids = |linked: &LinkedFiles<'_>| -> BTreeSet<PackId> {
            linked.packs.values().map(pack_id).collect()
        };
        let held = HeldPacks::default();
        let first = linked(&pack, Some(&index));
        held.packs().extend(ids(&first));
        for lie in [
            linked(&pack, Some(&other)),
            linked(&pack, None),
            linked(&other, Some(&index)),
        ] {
            assert!(held.packs().is_disjoint(&ids(&lie)));
            held.forget(&lie);
        }
        assert_eq!(*held.packs(), ids(&first));
        held.forget(&first);
        assert!(held.packs().is_empty());
    }
}

//! One shared slice: its root, what that lists, and how a host replaces it.

use super::{
    bases::{is_creating, read, read_slice, update_alone, Adopted, StoredBases, ADOPTED},
    listed::{KnownPart, Listed},
    paths::stage,
};
use crate::{
    content::ContentStore,
    contributions::{
        apply::Applier,
        reader::RepoReader,
        repository::{files_at, is_shared, SmallFiles},
        tools::RepoTools,
    },
    format::FormatFollower,
    hydrate::PackletIndex,
    lease_marks::LeaseMarksFile,
    mesh::Mesh,
    snapshot_build::{store_chunks, Subject, UploadProgress, Uploader},
    snapshot_sync::fetch_named,
};
use serde::{de::DeserializeOwned, Serialize};
use space_core::{
    access::KnownAccess,
    authority::{AcceptedRoot, NamedSnapshot, RecordAuthority},
    crypto::{
        s3_keys, sign_snapshot_header, AttachSubkeys, HybridSigningKeyPair, SnapshotContent,
        SpaceDomainKeys,
    },
    limits::{LISTING_PARTS_MAX, SLICE_CAS_ATTEMPTS_MAX},
    merkle::{encode_snapshot, SnapshotBundle},
    model::{
        Blake3Digest, ControlFrame, IrohEndpointId, SharedSlice, SpaceConfig, SpaceGrant,
        StoreCopyWindow, WorkspaceName,
    },
    ports::{ObjectStore, PutCondition, RootMarkStore as _},
    record_time::StoreTime,
    shared::{classify_repo_path, Listing, PackPart, RepoPath, RootPosition, SliceBases},
    slice_roots::{PublicationStart, RootDraft, RootStanding, SliceRootManager},
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{crash_point, SpaceVfs};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    hash::{BuildHasher, RandomState},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

/// Longest wait before the second attempt to replace a root. It doubles with each one.
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Digests of chunks.
pub type ChunkSet = Arc<BTreeSet<Blake3Digest>>;

/// What the bucket has of publications that are not confirmed yet.
pub type Progress = UploadProgress<PublicationStart>;

/// What a pass uses of an attachment while the state of the daemon is not locked.
#[derive(Clone)]
pub struct SliceJob {
    /// The Space.
    pub config: SpaceConfig,
    /// Keys and the root key.
    pub subkeys: AttachSubkeys,
    /// The keys that objects are sealed under.
    pub domain_keys: Arc<SpaceDomainKeys>,
    /// The access record.
    pub known: KnownAccess,
    /// Copy windows of the manifest.
    pub store_copies: Vec<StoreCopyWindow>,
    /// The newest roots that this host has seen.
    pub marks: Arc<LeaseMarksFile>,
    /// The bucket.
    pub store: Arc<dyn ObjectStore>,
    /// The format of the Space.
    pub format: Arc<FormatFollower>,
    /// Peers.
    pub mesh: Arc<Mesh>,
    /// Snapshots that this host keeps in memory.
    pub content: Arc<ContentStore>,
    /// Grant of this host.
    pub grant: SpaceGrant,
    /// Its key.
    pub signer: Arc<HybridSigningKeyPair>,
    /// Its endpoint.
    pub endpoint: IrohEndpointId,
    /// Active `.spaceignore` rules.
    pub ignore: SpaceIgnore,
    /// Where chunks are.
    pub packlet_index: Arc<PackletIndex>,
    /// Whether Git and `jj` can read the repository through a mount.
    pub is_mounted: bool,
    /// Whether the repository is in a local copy. Git can read it there, `jj` has no files, and
    /// the daemon moves no ref.
    pub is_copied: bool,
    /// Changes the shared areas, and has Git and `jj`.
    pub applier: Applier,
    /// Held while the root of `coord` is read, merged with and replaced. An operation of a client
    /// in `shared/` does the same, and neither should make the other start again.
    pub coord: Arc<AsyncMutex<CoordTurn>>,
    /// Whether the slices get roots even if there is nothing to publish.
    pub creates_roots: bool,
    /// Workspaces of this host.
    pub held: BTreeSet<WorkspaceName>,
    /// What Git and `jj` have said before.
    pub reader: Arc<RepoReader>,
    /// Kept by every thread that has keys, until it ends.
    pub guard: Arc<dyn Any + Send + Sync>,
    /// How long the uploads of listings took, in nanoseconds.
    pub listing_upload: Arc<AtomicU64>,
}

/// What the bucket holds of a slice.
#[derive(Debug, Clone, Default)]
pub struct StoredSlice {
    /// The root, unless the slice has none that counts.
    pub root: Option<AcceptedRoot>,
    /// What its snapshot lists itself.
    pub listing: Arc<Listing>,
    /// The snapshots that list the rest.
    pub parts: Vec<Blake3Digest>,
    /// Digests of the chunks of all of these.
    pub chunks: ChunkSet,
    /// Packs whose files are in several of these snapshots. An earlier version wrote such parts,
    /// and finds the packs only once one snapshot lists all of their files.
    pub(super) divided: Arc<Listing>,
}

impl StoredSlice {
    /// Whether the slice has the file at `path` below `repo/` with all that it needs.
    pub(super) fn holds(&self, path: &str) -> Result<bool> {
        let Some(entry) = self.listing.repo.get(path) else {
            return Ok(false);
        };
        let chunks = self.listing.chunks_of(entry)?;
        Ok(chunks.iter().all(|chunk| self.chunks.contains(chunk)))
    }

    fn is_of(&self, root: Option<&AcceptedRoot>) -> bool {
        self.root.as_ref().map(AcceptedRoot::etag) == root.map(AcceptedRoot::etag)
    }
}

/// The slice as it was read or written last, whose files are all here.
#[derive(Debug, Clone, Default)]
pub struct SliceCache {
    /// `None` until it has been read.
    pub(super) stored: Option<StoredSlice>,
    /// What each part has.
    pub(super) parts: BTreeMap<Blake3Digest, KnownPart>,
    /// Chunks that this host has uploaded for a root that it could not confirm. They may be gone,
    /// so the next root names them only after they were uploaded again.
    suspects: BTreeSet<Blake3Digest>,
}

impl SliceCache {
    /// Whether the next root has to store something again that the last one names.
    pub(super) fn is_in_doubt(&self) -> bool {
        !self.suspects.is_empty()
    }

    /// Forget what was read, so that the next pass looks for every file that the slice names.
    pub(super) fn forget_files(&mut self) {
        self.stored = None;
        self.parts.clear();
    }

    /// The slice of `root`, if it was read before.
    pub(super) fn of(&self, root: Option<&AcceptedRoot>) -> Option<&StoredSlice> {
        self.stored.as_ref().filter(|stored| stored.is_of(root))
    }

    /// Digest of the snapshot that was read or written last.
    #[must_use]
    pub fn chunks(&self) -> Option<&ChunkSet> {
        self.stored.as_ref().map(|stored| &stored.chunks)
    }
}

/// What whoever reads, merges with or replaces the root of `coord` has for itself.
#[derive(Debug, Default)]
pub struct CoordTurn {
    /// The slice as it was read or written last.
    pub(super) cache: SliceCache,
    /// Goes up before a request of a program changes `shared/` on this host. A pass that has read
    /// `shared/` before then would take the change back.
    pub(super) changes: u64,
    /// `ETag` of the root whose `shared/` was applied last as a whole.
    pub(super) applied: Option<String>,
}

impl CoordTurn {
    /// `ETag` of the root that was read or written last.
    pub(super) fn etag(&self) -> Option<String> {
        let stored = self.cache.stored.as_ref()?;
        stored.root.as_ref().map(|root| root.etag().to_owned())
    }
}

/// How the next root of a slice takes its place.
#[derive(Debug, Clone)]
pub struct Place {
    /// The root to merge with and to replace.
    pub root: Option<AcceptedRoot>,
    /// What ties the write to that.
    pub condition: PutCondition,
    /// Set if the new root replaces a missing or refused one: the highest `seq` that is known.
    pub replaced_seq: Option<u64>,
}

impl Place {
    fn of(standing: RootStanding) -> Result<Self> {
        Ok(match standing {
            RootStanding::Merge(root) => Self {
                condition: PutCondition::IfMatch(root.etag().to_owned()),
                root: Some(*root),
                replaced_seq: None,
            },
            RootStanding::Create => Self {
                root: None,
                condition: PutCondition::IfNoneMatchStar,
                replaced_seq: None,
            },
            RootStanding::Repair {
                condition,
                replaced_seq,
            } => Self {
                root: None,
                condition,
                replaced_seq: Some(replaced_seq),
            },
            RootStanding::Blocked(error) => return Err(error),
        })
    }

    /// Whether a root has to be written even if nothing has changed here.
    #[must_use]
    pub const fn is_repair(&self) -> bool {
        self.replaced_seq.is_some()
    }
}

/// Files that change together, at most, so that programs wait for no longer.
const BATCH_FILES: usize = 256;

/// Put the files below `repo/` that `listing` names into the repository, and note of those that
/// are there that the slice holds them.
pub(super) fn adopt_files(vfs: &SpaceVfs, listing: &Listing) -> Result<()> {
    // Git finds a pack by its index, so that comes last.
    let is_index = |path: &str| {
        let kind = classify_repo_path(path);
        matches!(kind, RepoPath::GitPack { part, .. } if part == PackPart::Index)
    };
    let mut files: Vec<_> = listing.repo.iter().collect();
    files.sort_by_key(|(path, _)| is_index(path));
    for batch in files.chunks(BATCH_FILES) {
        vfs.change_shared(|change| {
            for (path, entry) in batch {
                let file = stage(entry, &listing.manifests)?;
                if let RepoPath::GitPack { id, .. } = classify_repo_path(path) {
                    vfs.expect_pack(&id);
                }
                change.adopt(&format!("repo/{path}"), file)?;
            }
            Ok(Some(()))
        })?;
    }
    Ok(())
}

/// Forget that the files of the listings are here, because some were deleted.
pub fn forget_adopted(vfs: &SpaceVfs) -> Result<()> {
    update_alone(vfs, ADOPTED, |adopted: &mut Adopted| {
        *adopted = Adopted::default();
        Ok(())
    })
}

/// Forget which files `slice` holds, because it has another history now.
fn forget_shared(vfs: &SpaceVfs, slice: SharedSlice) -> Result<()> {
    let view = vfs.store().view()?;
    let mut roots = vec![slice.area()];
    if slice == SharedSlice::UnionCas {
        forget_adopted(vfs)?;
        roots.push("repo");
    }
    let small = SmallFiles { vfs, view: &view };
    let mut inos = Vec::new();
    for root in roots {
        let files = files_at(&small, root)?;
        inos.extend(files.values().filter(|it| is_shared(it)).map(|it| it.ino));
    }
    vfs.set_contributed(&inos, None)
}

/// Whether an error says that another host has written first.
#[must_use]
pub const fn is_conflict(error: &SpaceError) -> bool {
    matches!(
        error,
        SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. }
    )
}

/// Wait before attempt `attempt`, for a time that differs from host to host.
pub(super) async fn back_off(attempt: usize) {
    assert!((1..SLICE_CAS_ATTEMPTS_MAX).contains(&attempt));
    let longest = RETRY_DELAY * (1 << (attempt - 1));
    let random = RandomState::new().hash_one(attempt);
    let longest_ns = u64::try_from(longest.as_nanos()).unwrap_or(u64::MAX).max(1);
    tokio::time::sleep(Duration::from_nanos(random % longest_ns)).await;
}

impl SliceJob {
    /// Rules by which stored records are judged.
    #[must_use]
    pub fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.domain_keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    /// Reads and writes the roots.
    #[must_use]
    pub fn roots(&self) -> SliceRootManager<'_> {
        SliceRootManager::new(self.authority(), self.store.as_ref(), self.marks.as_ref())
    }

    /// The mounted Space.
    #[must_use]
    pub const fn vfs(&self) -> &Arc<SpaceVfs> {
        self.applier.vfs()
    }

    /// Whether this host may publish what all hosts share.
    #[must_use]
    pub fn may_publish(&self) -> bool {
        self.grant.allows_shared_write()
    }

    /// Git, or `None` while it cannot read the repository.
    pub(super) fn tools(&self) -> Option<&RepoTools> {
        (self.is_mounted || self.is_copied).then_some(&self.applier.tools)
    }

    pub(super) fn uploader(
        &self,
        slice: SharedSlice,
        carry: ChunkSet,
    ) -> Uploader<Arc<dyn Any + Send + Sync>> {
        Uploader {
            vfs: Arc::clone(self.vfs()),
            store: Arc::clone(&self.store),
            packlet_index: Arc::clone(&self.packlet_index),
            keys: Arc::clone(&self.domain_keys),
            ignore: self.ignore.clone(),
            carry,
            uploads_all: false,
            subject: Subject::Slice(slice),
            guard: Arc::clone(&self.guard),
        }
    }

    pub(super) async fn fetch(&self, named: &NamedSnapshot) -> Result<SnapshotBundle> {
        let authority = self.authority();
        fetch_named(&self.content, self.store.as_ref(), &authority, named).await
    }

    /// Run `work` on a thread that may wait for the disk.
    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&SpaceVfs) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.applier.blocking(work).await
    }

    /// Fail if other hosts store newer data than this one knows. Each root and list of heads is
    /// read before this, and used only afterwards.
    pub async fn check_format(&self) -> Result<()> {
        let (store, root) = (self.store.as_ref(), &self.subkeys.root_public_key);
        self.format.check(store, root).await
    }

    /// Take the place that `standing` leaves to the next root, and make the bases belong to the
    /// root that it is merged with. The flag says that they were discarded, because the slice has
    /// another history than this host knew.
    pub async fn take_place<T: StoredBases + Send + 'static>(
        &self,
        standing: RootStanding,
    ) -> Result<(Place, bool)>
    where
        SliceBases<T>: Serialize + DeserializeOwned,
    {
        let place = Place::of(standing)?;
        let position = place.root.as_ref().map(|root| root.root().position());
        let is_repair = place.is_repair();
        let is_discarded = self.blocking(move |vfs| {
            let known: SliceBases<T> = read_slice(vfs.store())?;
            if position.is_some() && known.root() == position.as_ref() {
                return Ok(false);
            }
            let is_discarded = match &position {
                Some(position) => known.clone().admit(position.clone())?,
                None => is_repair,
            };
            if is_discarded {
                // This comes first. Once the bases are gone, nothing would tell that it is missing.
                forget_shared(vfs, T::SLICE)?;
                crash_point();
            }
            update_alone(vfs, T::NAME, |bases: &mut SliceBases<T>| match &position {
                Some(position) => bases.admit(position.clone()).map(drop),
                None if is_repair => {
                    bases.repair();
                    Ok(())
                }
                None => Ok(()),
            })?;
            Ok(is_discarded)
        });
        Ok((place, is_discarded.await?))
    }

    /// Read what the bucket holds of a slice, and see to it that every file which the slice only
    /// adds to is here. `cache` has the result afterwards.
    pub(super) async fn load(
        &self,
        slice: SharedSlice,
        root: Option<&AcceptedRoot>,
        cache: &mut SliceCache,
    ) -> Result<()> {
        if cache.of(root).is_some() {
            return Ok(());
        }
        let Some(root) = root else {
            cache.stored = Some(StoredSlice::default());
            return Ok(());
        };
        let named = root.snapshot();
        let bundle = self.fetch(&named).await?;
        let (mut listing, halves, bundle) = self.read_listing(slice, bundle).await?;
        let mut chunks = listing.chunks()?;
        let named_parts = named.parts(&bundle.header);
        let mut parts = Vec::new();
        for part in &named_parts {
            let (part, again) = self.load_part(slice, part, cache).await?;
            match again {
                None => parts.push(part),
                // The next root lists these files again, and so stores what they need.
                Some(part) => {
                    let whole = Arc::make_mut(&mut listing);
                    whole.repo.extend(part.repo.clone());
                    whole.manifests.extend(part.manifests.clone());
                }
            }
        }
        let known = named_parts.iter().map(NamedSnapshot::digest);
        let known = known.filter_map(|part| cache.parts.get(part));
        chunks.extend(known.clone().flat_map(|part| part.chunks.iter()));
        let listed = Listed::new(Arc::clone(&listing), &halves, known);
        let divided = Arc::clone(&listed.divided);
        chunks.append(&mut divided.chunks()?);
        cache.parts.retain(|part, _| parts.contains(part));
        // Files that are stored again must not count as shared until then.
        if !cache.is_in_doubt() {
            let own = Arc::clone(&listing);
            self.adopt(slice, own, (*named.digest(), false)).await?;
            if slice == SharedSlice::UnionCas {
                // Whoever has packed the repository anew since does not get them again.
                let before = cache.stored.as_ref().map(|before| &before.divided.repo);
                if before != Some(&divided.repo) {
                    self.adopt_divided(Arc::clone(&divided)).await?;
                }
                self.renounce_unlisted(listed).await?;
            }
        }
        chunks.retain(|chunk| !cache.suspects.contains(chunk));
        cache.stored = Some(StoredSlice {
            root: Some(root.clone()),
            listing,
            parts,
            chunks: Arc::new(chunks),
            divided,
        });
        Ok(())
    }

    /// Have the files of a part here, and remember in `cache` what it lists. Returns its digest,
    /// and what it lists if this host has to store some of that again.
    async fn load_part(
        &self,
        slice: SharedSlice,
        part: &NamedSnapshot,
        cache: &mut SliceCache,
    ) -> Result<(Blake3Digest, Option<Arc<Listing>>)> {
        let digest = *part.digest();
        let known = cache.parts.get(&digest);
        if known.is_some_and(|part| part.chunks.is_disjoint(&cache.suspects)) {
            return Ok((digest, None));
        }
        let bundle = self.fetch(part).await?;
        let (listing, halves, _) = self.read_listing(slice, bundle).await?;
        let known = KnownPart::of(&listing, halves)?;
        let is_whole = known.chunks.is_disjoint(&cache.suspects);
        cache.parts.insert(digest, known);
        if !is_whole {
            return Ok((digest, Some(listing)));
        }
        self.adopt(slice, listing, (digest, true)).await?;
        Ok((digest, None))
    }

    /// What `bundle` lists, apart from the packs that it has only half of, and those.
    async fn read_listing(
        &self,
        slice: SharedSlice,
        bundle: SnapshotBundle,
    ) -> Result<(Arc<Listing>, Listing, SnapshotBundle)> {
        let guard = Arc::clone(&self.guard);
        let read = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            bundle.validate_merkle()?;
            let mut listing = Listing::read(slice, &bundle)?;
            let halves = listing.take_half_packs();
            Ok((Arc::new(listing), halves, bundle))
        });
        read.await.map_err(std::io::Error::other)?
    }

    /// Have every file below `repo/` that `listing` names, unless this was done before. `digest`
    /// is that of its snapshot, and the flag says whether it is a part.
    async fn adopt(
        &self,
        slice: SharedSlice,
        listing: Arc<Listing>,
        (digest, is_part): (Blake3Digest, bool),
    ) -> Result<()> {
        if slice != SharedSlice::UnionCas {
            return Ok(());
        }
        let adopted = self.blocking(move |vfs| {
            let adopted: Adopted = read(vfs.store(), ADOPTED)?;
            if adopted.parts.contains(&digest) || adopted.snapshot == Some(digest) {
                return Ok(());
            }
            adopt_files(vfs, &listing)?;
            crash_point();
            update_alone(vfs, ADOPTED, |adopted: &mut Adopted| {
                if is_part {
                    adopted.parts.insert(digest);
                } else {
                    adopted.snapshot = Some(digest);
                }
                Ok(())
            })
        });
        adopted.await?;
        self.applier.expect_objects();
        Ok(())
    }

    /// Upload every chunk that `listing` needs and that neither the replaced snapshot has nor
    /// this publication has uploaded.
    pub(super) async fn cover(
        &self,
        slice: SharedSlice,
        listing: &Listing,
        carry: &ChunkSet,
        progress: &mut Progress,
    ) -> Result<()> {
        let mut outside = BTreeMap::new();
        let repo = listing.repo.iter().map(|(path, it)| (path, "repo", it));
        let area = listing.area.iter();
        for (path, dir, entry) in repo.chain(area.map(|(path, it)| (path, slice.area(), it))) {
            for chunk in listing.chunks_of(entry)? {
                if !carry.contains(&chunk) && !progress.chunks().contains(&chunk) {
                    outside
                        .entry(chunk)
                        .or_insert_with(|| format!("{dir}/{path}"));
                }
            }
        }
        store_chunks(&self.uploader(slice, Arc::clone(carry)), &outside, progress).await
    }

    /// Store a snapshot that lists `listing` and `parts`. Every chunk that it names is stored.
    pub(super) async fn store_listing(
        &self,
        slice: SharedSlice,
        listing: Arc<Listing>,
        (parts, is_part): (Vec<Blake3Digest>, bool),
        (seq, place): (u64, &Place),
        progress: &mut Progress,
    ) -> Result<Blake3Digest> {
        let guard = Arc::clone(&self.guard);
        let tree = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            listing.tree(slice)
        });
        let tree = tree.await.map_err(std::io::Error::other)??;
        let time = StoreTime::sample(self.store.as_ref(), &self.known).await?;
        let replaced = place.root.as_ref().map(AcceptedRoot::root);
        let not_before = replaced.map(|root| root.updated_at);
        let created_at = time.date_record("snapshots/", Some(&self.grant), not_before)?;
        let content = SnapshotContent {
            parts,
            is_part,
            ..tree.root.into()
        };
        let parent = replaced.map(|root| root.root_snapshot).filter(|_| !is_part);
        let (id, by, grant) = (self.config.space_id, self.endpoint, self.grant.clone());
        let (kind, at) = (slice.kind(), created_at);
        let signer = self.signer.as_ref();
        let header = sign_snapshot_header(
            signer,
            id,
            kind,
            None,
            0,
            seq,
            parent,
            content,
            at,
            by,
            Some(grant),
        )?;
        let bundle = SnapshotBundle {
            header,
            directories: tree.directories,
            manifests: tree.manifests,
        };
        let (guard, keys) = (Arc::clone(&self.guard), Arc::clone(&self.domain_keys));
        let encoded = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            encode_snapshot(&keys, &bundle)
        });
        let bytes = encoded.await.map_err(std::io::Error::other)??;
        let digest = Blake3Digest::hash(&bytes);
        let key = s3_keys::snapshot(&digest);
        let (any, began) = (PutCondition::Unconditional, Instant::now());
        self.store.put(&key, bytes, any).await?;
        let took = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.listing_upload.fetch_add(took, Ordering::Relaxed);
        crash_point();
        progress.note_object(key);
        Ok(digest)
    }

    /// Read the root of a slice again after another host was faster.
    pub(super) async fn next_place<T: StoredBases + Send + 'static>(
        &self,
        before: &Place,
    ) -> Result<Place>
    where
        SliceBases<T>: Serialize + DeserializeOwned,
    {
        let slice = T::SLICE;
        let root = self.roots().read(slice).await?;
        // The host that was faster may have a newer format.
        self.check_format().await?;
        let mark = self.marks.root_mark(slice)?;
        let is_creating = is_creating(self.vfs())?;
        let standing = root.standing(slice, mark, is_creating);
        let (place, is_discarded) = self.take_place::<T>(standing).await?;
        // What is about to be published was chosen by what the slice had before. Before the first
        // root it had nothing.
        if is_discarded && before.condition != PutCondition::IfNoneMatchStar {
            return Err(SpaceError::PublicationIncomplete {
                slice,
                reason: "it has another history now, and is merged with that next time".into(),
            });
        }
        Ok(place)
    }

    /// Publish `listing` as the next state of the slice `T`, in place of `cache.stored`, which it
    /// was made from. `sending` notes in the bases what the snapshot is about to store, and
    /// `sent` that it did. The error says with [`is_conflict`] that another host was first.
    pub(super) async fn commit<T: StoredBases + Send + 'static>(
        &self,
        place: &Place,
        mut listing: Listing,
        sending: impl Fn(&mut T, Blake3Digest) + Send + 'static,
        sent: impl Fn(&mut T) + Send + 'static,
        cache: &mut SliceCache,
        progress: &mut Progress,
    ) -> Result<()>
    where
        SliceBases<T>: Serialize + DeserializeOwned,
    {
        let (slice, vfs) = (T::SLICE, Arc::clone(self.vfs()));
        let stored = cache.stored.clone().unwrap_or_default();
        self.cover(slice, &listing, &stored.chunks, progress)
            .await?;
        let bases: SliceBases<T> = read_slice(vfs.store())?;
        let seq = bases.next(Blake3Digest::hash(b""), place.replaced_seq)?.seq;
        let mut chunks = listing.chunks()?;
        let (parts, new) = match slice {
            SharedSlice::UnionCas => {
                let split = self.split(&mut listing, &stored, (seq, place), progress);
                split.await?
            }
            SharedSlice::Coord => (Vec::new(), BTreeMap::new()),
        };
        for part in &stored.parts {
            let known = cache.parts.get(part).into_iter();
            chunks.extend(known.flat_map(|it| it.chunks.iter()));
        }
        let listing = Arc::new(listing);
        let listed = (parts.clone(), false);
        let digest =
            self.store_listing(slice, Arc::clone(&listing), listed, (seq, place), progress);
        let digest = digest.await?;
        let position = bases.next(digest, place.replaced_seq)?;
        let sends = position.clone();
        let saved = self.blocking(move |vfs| {
            update_alone(vfs, T::NAME, |bases: &mut SliceBases<T>| {
                bases.sending(&sends);
                sending(&mut bases.bases, sends.root_snapshot);
                Ok(())
            })
        });
        saved.await?;
        // After a power failure, this host must not have less than what others got from it.
        self.vfs().store().synced().await?;
        crash_point();
        let root = self
            .write_root(slice, position.clone(), place, (&mut *cache, progress))
            .await?;
        self.mesh.announce_soon(ControlFrame::AnnounceSnapshot {
            slice: slice.kind(),
            workspace: None,
            epoch: 0,
            seq,
            snapshot_b3: digest,
            inline_small_tree: None,
        });
        cache.suspects.clear();
        cache.parts.extend(new);
        cache.stored = Some(StoredSlice {
            root: Some(root),
            listing,
            parts,
            chunks: Arc::new(chunks),
            divided: Arc::default(),
        });
        let noted = self.blocking(move |vfs| {
            update_alone(vfs, T::NAME, |bases: &mut SliceBases<T>| {
                bases.admit(position.clone())?;
                sent(&mut bases.bases);
                Ok(())
            })
        });
        noted.await
    }

    /// Move the files below `repo/` into parts if there are too many for the listing. Returns all
    /// parts, and what the new ones have.
    async fn split(
        &self,
        listing: &mut Listing,
        stored: &StoredSlice,
        at: (u64, &Place),
        progress: &mut Progress,
    ) -> Result<(Vec<Blake3Digest>, BTreeMap<Blake3Digest, KnownPart>)> {
        let slice = SharedSlice::UnionCas;
        let mut new = BTreeMap::new();
        for part in listing.take_parts()? {
            let known = KnownPart::of(&part, Listing::default())?;
            let listed = (Vec::new(), true);
            let digest = self.store_listing(slice, Arc::new(part), listed, at, progress);
            new.insert(digest.await?, known);
        }
        let mut parts: BTreeSet<Blake3Digest> = stored.parts.iter().copied().collect();
        parts.extend(new.keys());
        if parts.len() > LISTING_PARTS_MAX {
            return Err(SpaceError::PublicationIncomplete {
                slice,
                reason: format!("its listing has more than {LISTING_PARTS_MAX} parts"),
            });
        }
        Ok((parts.into_iter().collect(), new))
    }

    /// Have the root of a slice name a stored snapshot. The error says with [`is_conflict`] that
    /// another host was first.
    async fn write_root(
        &self,
        slice: SharedSlice,
        position: RootPosition,
        place: &Place,
        (cache, progress): (&mut SliceCache, &mut Progress),
    ) -> Result<AcceptedRoot> {
        let start = progress.start().copied();
        let start = start.ok_or_else(|| SpaceError::PublicationIncomplete {
            slice,
            reason: "it has not begun".into(),
        })?;
        let roots = self.roots();
        let draft = RootDraft {
            signer: &self.signer,
            grant: Some(self.grant.clone()),
            author: self.endpoint,
            slice,
            position,
            replaced: place.root.as_ref().map(AcceptedRoot::root),
            condition: place.condition.clone(),
        };
        let written = roots.write(start, draft).await;
        if matches!(written, Err(SpaceError::PublicationIncomplete { .. })) {
            // It took too long, so what was uploaded may be collected.
            progress.forget();
        }
        let written = written?;
        crash_point();
        let confirmed = roots
            .confirm(start, slice, &written, progress.objects())
            .await;
        if confirmed.is_err() {
            cache.suspects.extend(progress.chunks());
            progress.forget();
        }
        confirmed?;
        crash_point();
        Ok(written)
    }

    /// Begin a publication, or go on with one whose uploads can still be used.
    pub async fn begin(&self, progress: &mut Progress, now_unix: u64) -> Result<()> {
        let key_id = self.domain_keys.key_id;
        if progress.resume(key_id, now_unix).is_none() {
            let began = tokio::time::Instant::now();
            let start = PublicationStart::sample(self.store.as_ref(), &self.known).await?;
            progress.begin(start, began, now_unix, key_id);
        }
        Ok(())
    }
}

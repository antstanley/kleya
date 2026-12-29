//! Everything that the bucket still has of the shared slices.

use crate::{
    complete::{read_snapshot_object, ChunkTable, MissingChunks},
    packlets::{all_done, lock, parse_digest_key, Reader},
    recover::{reason_of, RecoverContext},
    repair::{stored_by_a_flush, unsettled},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
};
use space_core::{
    authority::{AcceptedRoot, NamedSnapshot},
    crypto::s3_keys,
    limits::RECOVER_READS_MAX,
    merkle::SnapshotBundle,
    model::{
        worker::PlanSource, Blake3Digest, IrohEndpointId, RootFailureReason, RootMark, SharedSlice,
    },
    ports::{ObjectMeta, ObjectStore},
    record_time::RecordTime,
    shared::Listing,
    slice_roots::StoredRoot,
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};

/// What the store and the marks say about one root.
pub(super) struct Evidence {
    pub(super) slice: SharedSlice,
    /// The stored root, judged by every rule except the marks.
    pub(super) stored: StoredRoot,
    /// Marks of this host and the operator.
    pub(super) marks: [Option<RootMark>; 2],
    /// Mark whose snapshot is tried first: the operator's choice counts, also if there is a
    /// newer one.
    pub(super) first: Option<RootMark>,
    /// The newest of the marks.
    pub(super) newest: Option<RootMark>,
}

impl Evidence {
    pub(super) fn new(
        slice: SharedSlice,
        stored: StoredRoot,
        host: Option<RootMark>,
        given: Option<RootMark>,
    ) -> Self {
        let newest = match (host, given) {
            (Some(host), Some(given)) if host.is_newer_than(&given) => Some(host),
            (host, given) => given.or(host),
        };
        Self {
            slice,
            stored,
            marks: [host, given],
            first: given.or(host),
            newest,
        }
    }

    /// Whether nothing says that the slice has ever had a root.
    pub(super) const fn is_unknown(&self) -> bool {
        self.stored.is_missing() && self.newest.is_none()
    }

    /// Whether the root passes every rule except completeness.
    pub(super) fn passes_marks(&self) -> bool {
        let mark = self.stored.accepted().map(AcceptedRoot::mark);
        mark.is_some_and(|mark| self.newest.is_none_or(|newest| mark.passes(&newest)))
    }

    pub(super) fn reason(&self) -> RootFailureReason {
        match &self.stored {
            StoredRoot::Missing => RootFailureReason::Missing,
            StoredRoot::Refused(refused) => reason_of(&refused.error).into(),
            StoredRoot::Accepted(_) if self.passes_marks() => RootFailureReason::Incomplete,
            StoredRoot::Accepted(_) => RootFailureReason::RolledBack,
        }
    }

    pub(super) fn etag(&self) -> Option<String> {
        match &self.stored {
            StoredRoot::Missing => None,
            StoredRoot::Refused(refused) => Some(refused.etag.clone()),
            StoredRoot::Accepted(root) => Some(root.etag().to_owned()),
        }
    }

    /// Marks of every root that is known to have counted.
    pub(super) fn known_roots(&self) -> impl Iterator<Item = RootMark> + '_ {
        let stored = self.stored.accepted().map(AcceptedRoot::mark);
        self.marks.into_iter().flatten().chain(stored)
    }

    /// Marks whose snapshots are tried before the one of the stored root.
    fn marks_to_try(&self) -> Vec<RootMark> {
        // If the root passes all of them, an old mark must not lead back past newer work.
        if self.passes_marks() {
            return Vec::new();
        }
        let stored = self.stored.accepted().map(AcceptedRoot::mark);
        let is_newer = |mark: &RootMark| stored.is_none_or(|stored| mark.is_newer_than(&stored));
        let mut rest: Vec<RootMark> = self.marks.into_iter().flatten().collect();
        rest.retain(|mark| Some(*mark) != self.first && is_newer(mark));
        self.first.into_iter().chain(rest).collect()
    }
}

/// A snapshot that can be read and verified.
#[derive(Debug, Clone)]
pub(super) struct Snapshot {
    pub(super) digest: Blake3Digest,
    slice: SharedSlice,
    pub(super) seq: u64,
    pub(super) created_at: u64,
    pub(super) author: IrohEndpointId,
    /// Numbers of the chunks of the files that it lists itself.
    chunks: Vec<u32>,
    parts: Vec<Blake3Digest>,
    /// Whether it counts if a mark names it, and not only if the stored root does.
    counts_by_mark: bool,
    /// Whether it counts if nothing names it.
    counts_alone: bool,
    pub(super) is_complete: bool,
}

impl Snapshot {
    /// Order of the stored snapshots of a slice.
    pub(super) const fn order(&self) -> (u64, u64, Blake3Digest) {
        (self.seq, self.created_at, self.digest)
    }
}

/// Snapshot that a new root could name.
#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub(super) snapshot: Snapshot,
    pub(super) source: PlanSource,
    /// `seq` of the root that names it, or its own if none does.
    pub(super) rank: u64,
}

impl Candidate {
    /// Whether `other` came after this one. Several hosts can have stored a snapshot for the same
    /// `seq`, and one that a root names was the one of them that counted.
    pub(super) fn is_before(&self, other: &Snapshot) -> bool {
        if self.source == PlanSource::Other {
            other.order() > self.snapshot.order()
        } else {
            other.seq > self.rank
        }
    }
}

/// The readable snapshots of both slices.
pub(super) struct Snapshots {
    found: BTreeMap<Blake3Digest, Snapshot>,
    /// Chunks that they need and no packlet holds.
    pub(super) missing: BTreeSet<Blake3Digest>,
}

impl Snapshots {
    pub(super) fn is_empty(&self) -> bool {
        self.found.is_empty()
    }

    pub(super) fn get(&self, digest: &Blake3Digest) -> Option<&Snapshot> {
        self.found.get(digest)
    }

    /// Snapshots of the slice in the order in which they are considered.
    pub(super) fn candidates(&self, evidence: &Evidence) -> Vec<Candidate> {
        let of_slice = |snapshot: &&Snapshot| snapshot.slice == evidence.slice;
        let named = |mark: RootMark, source: PlanSource| {
            let snapshot = self.get(&mark.root_snapshot).filter(of_slice)?;
            let counts = source == PlanSource::Store || snapshot.counts_by_mark;
            counts.then(|| Candidate {
                snapshot: snapshot.clone(),
                source,
                rank: mark.seq.max(snapshot.seq),
            })
        };
        let marked = evidence.marks_to_try().into_iter();
        let marked = marked.filter_map(|mark| named(mark, PlanSource::Mark));
        let stored = evidence.stored.accepted().map(AcceptedRoot::mark);
        let stored = stored.and_then(|mark| named(mark, PlanSource::Store));
        let mut others: Vec<Candidate> = self
            .found
            .values()
            .filter(of_slice)
            .filter(|snapshot| snapshot.counts_alone)
            .map(|snapshot| Candidate {
                snapshot: snapshot.clone(),
                source: PlanSource::Other,
                rank: snapshot.seq,
            })
            .collect();
        others.sort_by_key(|other| std::cmp::Reverse(other.snapshot.order()));
        marked.chain(stored).chain(others).collect()
    }
}

/// What has been read so far.
#[derive(Default)]
struct Found {
    snapshots: Vec<Snapshot>,
    chunks: ChunkTable,
}

/// Reads snapshots of the shared slices for a repair.
#[derive(Clone, Copy)]
pub(super) struct SnapshotReader<'a> {
    /// The store of `context`, locked while a plan is carried out.
    pub(super) store: &'a dyn ObjectStore,
    pub(super) context: &'a RecoverContext<'a>,
}

impl SnapshotReader<'_> {
    /// Read everything that the bucket has of the slices of `evidence`.
    pub(super) async fn read_all(&self, evidence: [&Evidence; 2]) -> Result<Snapshots> {
        let listed = self.store.list("snapshots/").await?;
        let times: BTreeMap<String, ObjectMeta> = listed
            .into_iter()
            .map(|meta| (meta.key.clone(), meta))
            .collect();
        self.check_listed(&times, evidence).await?;
        let unread = Mutex::new(times.values().cloned().collect::<Vec<_>>());
        let found = Mutex::new(Found::default());
        let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> {
            Box::pin(async {
                loop {
                    let next = lock(&unread).pop();
                    let Some(meta) = next else {
                        return Ok(());
                    };
                    self.read_listed(&meta, evidence, &found).await?;
                }
            })
        });
        all_done(readers.collect()).await?;
        let found = found.into_inner().unwrap_or_else(PoisonError::into_inner);
        self.complete(found, &times).await
    }

    /// The store has to list what it finds: a snapshot that a record names must not be passed
    /// over because its answers do not agree.
    async fn check_listed(
        &self,
        listed: &BTreeMap<String, ObjectMeta>,
        evidence: [&Evidence; 2],
    ) -> Result<()> {
        for mark in evidence.iter().flat_map(|evidence| evidence.known_roots()) {
            let digest = mark.root_snapshot;
            let key = s3_keys::snapshot(&digest);
            let is_listed = digest == empty_workspace_digest() || listed.contains_key(&key);
            if !is_listed && read_snapshot_object(self.store, &digest).await?.is_some() {
                return Err(unsettled(&format!(
                    "the store does not list '{key}', which it has; run the command again"
                )));
            }
        }
        Ok(())
    }

    /// Add the snapshot at `meta` to `found` if it is one of a shared slice and can be verified.
    async fn read_listed(
        &self,
        meta: &ObjectMeta,
        evidence: [&Evidence; 2],
        found: &Mutex<Found>,
    ) -> Result<()> {
        let Some(digest) = parse_digest_key(&meta.key, "snapshots/", ".snap") else {
            return Ok(());
        };
        let bytes = read_snapshot_object(self.store, &digest).await?;
        let bytes = bytes.ok_or_else(|| {
            let key = &meta.key;
            unsettled(&format!(
                "'{key}' was deleted just now; run the command again"
            ))
        })?;
        let authority = &self.context.authority;
        let time = RecordTime::listed(meta, authority.store_copies);
        for evidence in evidence {
            let slice = evidence.slice;
            let stored = evidence.stored.accepted().map(AcceptedRoot::snapshot);
            let by_root = stored.filter(|named| *named.digest() == digest);
            let by_root =
                by_root.and_then(|named| open_named_snapshot(authority, &named, None, &bytes).ok());
            let alone = NamedSnapshot::of_slice(slice, digest);
            let alone = open_named_snapshot(authority, &alone, Some(&time), &bytes).ok();
            let counts_by_mark = alone.is_some();
            // A listing that no host can read is of no use.
            let bundle = alone.or(by_root);
            let Some(bundle) = bundle.filter(|bundle| Listing::read(slice, bundle).is_ok()) else {
                continue;
            };
            let header = &bundle.header;
            let windows = authority.store_copies;
            let copied = windows.iter().any(|w| w.covers(meta.stored_at_unix));
            let in_time = stored_by_a_flush(header.created_at, meta.stored_at_unix, copied);
            let mut found = lock(found);
            let chunks = found.chunks.numbers(&bundle.chunk_digests())?;
            found.snapshots.push(Snapshot {
                digest,
                slice,
                seq: header.seq,
                created_at: header.created_at,
                author: header.author_endpoint,
                chunks,
                parts: header.parts.clone(),
                counts_by_mark,
                counts_alone: counts_by_mark && in_time,
                is_complete: false,
            });
        }
        Ok(())
    }

    /// Decide which snapshots have all their parts and chunks.
    async fn complete(
        &self,
        found: Found,
        listed: &BTreeMap<String, ObjectMeta>,
    ) -> Result<Snapshots> {
        let Found {
            snapshots,
            mut chunks,
        } = found;
        let mut parts = BTreeMap::new();
        for snapshot in &snapshots {
            for part in &snapshot.parts {
                if !parts.contains_key(part) {
                    let bundle = self.read_part(snapshot.slice, part, listed).await?;
                    let numbers = bundle.map(|bundle| chunks.numbers(&bundle.chunk_digests()));
                    parts.insert(*part, numbers.transpose()?);
                }
            }
        }
        let missing = chunks
            .find_missing(self.store, self.context.authority.keys)
            .await?;
        let is_whole = |chunks: &Vec<u32>| !missing.is_needed_by(chunks);
        let whole_parts: BTreeSet<Blake3Digest> = parts
            .into_iter()
            .filter_map(|(part, chunks)| chunks.as_ref().is_some_and(is_whole).then_some(part))
            .collect();
        let found = snapshots.into_iter().map(|mut snapshot| {
            snapshot.is_complete = is_whole(&snapshot.chunks)
                && snapshot.parts.iter().all(|part| whole_parts.contains(part));
            (snapshot.digest, snapshot)
        });
        Ok(Snapshots {
            found: found.collect(),
            missing: missing.chunks,
        })
    }

    /// Read a part of a listing, or `None` if it is gone or does not count. The snapshot that
    /// names it vouches for the time at which it was stored.
    async fn read_part(
        &self,
        slice: SharedSlice,
        digest: &Blake3Digest,
        listed: &BTreeMap<String, ObjectMeta>,
    ) -> Result<Option<SnapshotBundle>> {
        let Some(meta) = listed.get(&s3_keys::snapshot(digest)) else {
            return Ok(None);
        };
        let Some(bytes) = read_snapshot_object(self.store, digest).await? else {
            return Ok(None);
        };
        let authority = &self.context.authority;
        let named = NamedSnapshot::of_slice(slice, *digest).as_part();
        let time = RecordTime::listed(meta, authority.store_copies);
        let bundle = open_named_snapshot(authority, &named, Some(&time), &bytes).ok();
        Ok(bundle.filter(|bundle| Listing::read(slice, bundle).is_ok()))
    }

    /// The listing of a snapshot that was read before, then those of its parts, and the number
    /// of parts that are gone.
    pub(super) async fn listings(&self, snapshot: &Snapshot) -> Result<(Vec<Listing>, u64)> {
        let listed = self.store.list("snapshots/").await?;
        let listed = listed.into_iter().map(|meta| (meta.key.clone(), meta));
        let listed: BTreeMap<String, ObjectMeta> = listed.collect();
        let key = s3_keys::snapshot(&snapshot.digest);
        let bytes = read_snapshot_object(self.store, &snapshot.digest).await?;
        let bytes = bytes.ok_or_else(|| unsettled(&format!("'{key}' was deleted just now")))?;
        if Blake3Digest::hash(&bytes) != snapshot.digest {
            return Err(unsettled(&format!("'{key}' changed while it was read")));
        }
        let bundle = space_core::merkle::decode_snapshot(self.context.authority.keys, &bytes)?;
        let mut listings = vec![Listing::read(snapshot.slice, &bundle)?];
        let mut lost_parts = 0;
        for part in &snapshot.parts {
            match self.read_part(snapshot.slice, part, &listed).await? {
                Some(part) => listings.push(Listing::read(snapshot.slice, &part)?),
                None => lost_parts += 1,
            }
        }
        Ok((listings, lost_parts))
    }

    /// Chunks of the snapshot that `root` names which are missing, or `None` if the snapshot or
    /// one of its parts cannot be read.
    pub(super) async fn missing_of(&self, root: &AcceptedRoot) -> Result<Option<MissingChunks>> {
        let authority = &self.context.authority;
        let named = root.snapshot();
        let mut table = ChunkTable::default();
        let Some(bytes) = read_snapshot_object(self.store, named.digest()).await? else {
            return Ok(None);
        };
        let Ok(bundle) = open_named_snapshot(authority, &named, None, &bytes) else {
            return Ok(None);
        };
        table.numbers(&bundle.chunk_digests())?;
        for part in named.parts(&bundle.header) {
            let Some(bytes) = read_snapshot_object(self.store, part.digest()).await? else {
                return Ok(None);
            };
            let Ok(bundle) = open_named_snapshot(authority, &part, None, &bytes) else {
                return Ok(None);
            };
            table.numbers(&bundle.chunk_digests())?;
        }
        Ok(Some(table.find_missing(self.store, authority.keys).await?))
    }
}

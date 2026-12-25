//! `kleya space gc`: delete what nothing references and the store has held for a day, and claims
//! that ended long ago.
//!
//! The rules and the reasons why they suffice are in "Snapshot commit and garbage collection" of
//! `03-sparse-storage-and-s3.md`. Everything that is uncertain stops the run.

use crate::{
    git_lock::LockedStore,
    lease_marks::JointMarks,
    packlets::{all_done, lock, parse_digest_key, read_packlet_header, Reader},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
    worker::{escape_control, list_records, lock_signer},
};
use space_core::{
    authority::{NamedSnapshot, RecordAuthority},
    crypto::s3_keys,
    limits::{GC_RETENTION_SECONDS, RECOVER_READS_MAX},
    merkle::{decode_snapshot, SnapshotBundle},
    model::{
        worker::{WorkerLockAuthority, WorkerResponse},
        Blake3Digest, SharedSlice,
    },
    ports::{LeaseMarkStore, ObjectMeta, ObjectStore, StoredRecord},
    record_time::StoreTime,
    slice_roots::{SliceRootManager, StoredRoot},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};
use tracing::warn;

mod claims;

/// Snapshots named by accepted records, each with everything the records say about it.
type NamedSnapshots = BTreeMap<Blake3Digest, Vec<NamedSnapshot>>;

/// What the accepted records name.
struct Named {
    snapshots: NamedSnapshots,
    /// Those that quarantines name.
    quarantined: BTreeSet<Blake3Digest>,
}

/// What has to stay.
#[derive(Default)]
struct Live {
    snapshots: BTreeSet<Blake3Digest>,
    chunks: BTreeSet<Blake3Digest>,
    /// Parts of the snapshots, each with what the records that need it say about it.
    parts: NamedSnapshots,
}

impl Live {
    fn add(&mut self, digest: Blake3Digest, bundle: &SnapshotBundle, named_by: &[NamedSnapshot]) {
        self.snapshots.insert(digest);
        self.chunks.append(&mut bundle.chunk_digests());
        for part in bundle.header.all_parts() {
            self.parts.entry(*part).or_default();
        }
        for part in named_by
            .iter()
            .flat_map(|named| named.parts(&bundle.header))
        {
            self.parts.entry(*part.digest()).or_default().push(part);
        }
    }
}

/// What one scan found.
#[derive(Default)]
struct Garbage {
    snapshots: Vec<Blake3Digest>,
    packlets: Vec<Blake3Digest>,
    /// Object keys of old records in `refs/claims/` that do not count.
    claims: Vec<String>,
    retained_recent: u64,
}

impl Garbage {
    fn into_report(self, dry_run: bool, deleted: u64) -> WorkerResponse {
        assert!(!dry_run || deleted == 0);
        WorkerResponse::GcReport {
            dry_run,
            unreferenced_snapshots: self.snapshots,
            unreferenced_packlets: self.packlets,
            retained_recent: self.retained_recent,
            expired_claims: self.claims.len() as u64,
            deleted,
        }
    }
}

/// Run one collection, or only report what it would delete.
pub async fn run_gc(
    store: &dyn ObjectStore,
    authority: RecordAuthority<'_>,
    marks: &JointMarks,
    dry_run: bool,
    lock: Option<&WorkerLockAuthority>,
) -> Result<WorkerResponse> {
    if dry_run {
        let garbage = scan(store, authority, marks).await?;
        return Ok(garbage.into_report(true, 0));
    }
    let lock = lock.ok_or_else(|| SpaceError::Validation {
        reason: "gc without --dry-run requires WorkerLockAuthority".into(),
    })?;
    if !lock.grant.allows_shared_write() {
        return Err(SpaceError::Unauthorized {
            reason: "gc requires an unscoped writer SpaceGrant".into(),
        });
    }
    let signer = lock_signer(lock)?;
    // Held from before the scan until after the last deletion, so that no other collection, Git
    // ref update or repair runs beside this one.
    let locked = LockedStore::acquire(store, authority, &signer, lock).await?;
    let outcome = async {
        let garbage = scan(&locked, authority, marks).await?;
        // From here on each renewal of the lock looks for a newer access record.
        StoreTime::sample(&locked, authority.access).await?;
        let deleted = sweep(&locked, &authority, &garbage).await?;
        Ok(garbage.into_report(false, deleted))
    }
    .await;
    locked.release().await;
    outcome
}

/// Error that ends a run: it is unclear what is referenced, or the store cannot be used. Only
/// the first is something that `kleya space recover` can explain.
fn stopped(
    authority: &RecordAuthority<'_>,
    deleted: u64,
    key: &str,
    err: &SpaceError,
) -> SpaceError {
    let hint = match err {
        // The store or the lock failed, or the message gives the whole command.
        SpaceError::Storage { .. }
        | SpaceError::Conflict { .. }
        | SpaceError::AccessChanged
        | SpaceError::Io(_)
        | SpaceError::LeaseRolledBack { .. }
        | SpaceError::RootRolledBack { .. } => String::new(),
        _ => format!(
            ". Check the Space with `kleya space recover {}`",
            authority.space_name
        ),
    };
    let reason = format!("at '{key}': {err}{hint}");
    SpaceError::GcStopped {
        deleted,
        reason: escape_control(&reason),
    }
}

async fn scan(
    store: &dyn ObjectStore,
    authority: RecordAuthority<'_>,
    marks: &JointMarks,
) -> Result<Garbage> {
    let scan = Scan {
        store,
        authority,
        marks,
        started_at: StoreTime::sample(store, authority.access).await?.unix(),
    };
    scan.run().await
}

struct Scan<'a> {
    store: &'a dyn ObjectStore,
    authority: RecordAuthority<'a>,
    marks: &'a JointMarks,
    /// The store's time before the first record was read.
    started_at: u64,
}

impl Scan<'_> {
    async fn run(&self) -> Result<Garbage> {
        // The order matters: whatever is committed after the records were read is recent.
        let named = self.collect_named_snapshots().await?;
        let mut garbage = Garbage::default();
        let chunks = self.keep_live_snapshots(&named, &mut garbage).await?;

        let listed = self.list_digests("packlets/", ".spack").await?;
        let listed_count = listed.len();
        let old = listed.into_iter().filter(|(_, meta)| !self.is_recent(meta));
        let old: Vec<(Blake3Digest, ObjectMeta)> = old.collect();
        let recent = listed_count - old.len();
        garbage.retained_recent += u64::try_from(recent).unwrap_or(u64::MAX);
        garbage.packlets = self.without_live_chunks(old, &chunks).await?;
        garbage.claims = self.expired_claims().await?;
        Ok(garbage)
    }

    /// Return those of `packlets` that hold none of the chunks in `live`, in order.
    async fn without_live_chunks(
        &self,
        packlets: Vec<(Blake3Digest, ObjectMeta)>,
        live: &BTreeSet<Blake3Digest>,
    ) -> Result<Vec<Blake3Digest>> {
        let count = packlets.len();
        let unread = Mutex::new(packlets);
        let dead = Mutex::new(Vec::new());
        let read_all = || async {
            loop {
                let next = lock(&unread).pop();
                let Some((digest, meta)) = next else {
                    return Ok(());
                };
                let (store, keys) = (self.store, self.authority.keys);
                let read = read_packlet_header(store, keys, &meta.key, &digest, Some(meta.size));
                let packlet = read.await.map_err(|e| self.stop(&meta.key, &e))?;
                let mut held = packlet.header.entries.iter();
                if !held.any(|entry| live.contains(&entry.chunk)) {
                    lock(&dead).push(digest);
                }
            }
        };
        let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_all()) });
        all_done(readers.collect()).await?;
        assert!(lock(&unread).is_empty());
        let mut dead = dead.into_inner().unwrap_or_else(PoisonError::into_inner);
        assert!(dead.len() <= count);
        dead.sort_unstable();
        Ok(dead)
    }

    fn stop(&self, key: &str, err: &SpaceError) -> SpaceError {
        stopped(&self.authority, 0, key, err)
    }

    /// Whether the object is too young to be deleted, whatever references it.
    const fn is_recent(&self, meta: &ObjectMeta) -> bool {
        self.started_at.saturating_sub(meta.stored_at_unix) < GC_RETENTION_SECONDS
    }

    /// Objects below `prefix` whose name is a digest. Nothing else there is ever deleted.
    async fn list_digests(
        &self,
        prefix: &str,
        suffix: &str,
    ) -> Result<BTreeMap<Blake3Digest, ObjectMeta>> {
        let listed = self.store.list(prefix).await;
        let listed = listed.map_err(|e| self.stop(prefix, &e))?;
        let digests = listed
            .into_iter()
            .filter_map(|meta| Some((parse_digest_key(&meta.key, prefix, suffix)?, meta)));
        Ok(digests.collect())
    }

    async fn collect_named_snapshots(&self) -> Result<Named> {
        let (authority, marks) = (&self.authority, self.marks);
        let mut named = Vec::new();
        let mut unseen = marks.lease_keys();
        for key in self.list_sealed("leases/").await? {
            let accept = |stored: &StoredRecord| {
                let found = authority.lease(&key, stored)?;
                let workspace = found.record().workspace.clone();
                let mark = marks.mark(&workspace)?;
                let lease = authority.check_mark(&workspace, Some(found), mark)?;
                Ok(lease.map(|lease| lease.snapshot()))
            };
            named.extend(self.read_named(&key, accept).await?);
            unseen.remove(&key);
        }
        if let Some(key) = unseen.first() {
            let err = SpaceError::NotFound { key: key.clone() };
            return Err(self.stop(key, &err));
        }
        named.extend(self.collect_roots().await?);
        let mut quarantined = BTreeSet::new();
        for key in self.list_sealed("quarantine/").await? {
            let accept = |stored: &StoredRecord| {
                let record = authority.quarantine(&key, stored)?;
                Ok(Some(NamedSnapshot::from(&record)))
            };
            let found = self.read_named(&key, accept).await?;
            quarantined.extend(found.as_ref().map(|found| *found.digest()));
            named.extend(found);
        }
        let mut by_digest = NamedSnapshots::new();
        for snapshot in named {
            let digest = *snapshot.digest();
            by_digest.entry(digest).or_default().push(snapshot);
        }
        // The empty workspace has a digest but no object.
        by_digest.remove(&empty_workspace_digest());
        Ok(Named {
            snapshots: by_digest,
            quarantined,
        })
    }

    /// Read the roots of the shared slices, and stop if one is missing, refused or older than
    /// this host's mark.
    async fn collect_roots(&self) -> Result<Vec<NamedSnapshot>> {
        let roots = SliceRootManager::new(self.authority, self.store, self.marks);
        let found = roots.read_both().await;
        let found = found.map_err(|e| self.stop("roots/", &e))?;
        let lacks_objects = found.lacks_objects();
        let mut named = Vec::new();
        for (slice, stored) in [
            (SharedSlice::Coord, found.coord),
            (SharedSlice::UnionCas, found.union_cas),
        ] {
            let key = slice.root_key();
            let is_lost = self.marks.roots().get(slice).is_some()
                || slice == SharedSlice::UnionCas && lacks_objects;
            match stored {
                StoredRoot::Accepted(root) => named.push(root.snapshot()),
                StoredRoot::Refused(refused) => return Err(self.stop(key, &refused.error)),
                StoredRoot::Missing if is_lost => {
                    let err = SpaceError::NotFound {
                        key: key.to_owned(),
                    };
                    return Err(self.stop(key, &err));
                }
                StoredRoot::Missing => {}
            }
        }
        Ok(named)
    }

    async fn list_sealed(&self, prefix: &str) -> Result<Vec<String>> {
        let listed = list_records(self.store, prefix).await;
        listed.map_err(|e| self.stop(prefix, &e))
    }

    /// Read the record at `key`, which was just listed, and return the snapshot it names.
    async fn read_named(
        &self,
        key: &str,
        accept: impl Fn(&StoredRecord) -> Result<Option<NamedSnapshot>>,
    ) -> Result<Option<NamedSnapshot>> {
        let stored = self.store.get_record(key).await;
        let stored = stored.and_then(|stored| {
            stored.ok_or_else(|| SpaceError::NotFound {
                key: key.to_owned(),
            })
        });
        let accepted = stored.and_then(|stored| accept(&stored));
        accepted.map_err(|e| self.stop(key, &e))
    }

    /// Collect the chunks of every live snapshot, and add the other listed ones to `garbage`.
    ///
    /// Live are the snapshots that a record names, the recent ones, and the parents of the
    /// recent ones, which hosts that were fenced or are still hydrating may be working from. Of
    /// the parents of those in quarantine, only the lists of files stay.
    async fn keep_live_snapshots(
        &self,
        Named {
            snapshots: named,
            quarantined,
        }: &Named,
        garbage: &mut Garbage,
    ) -> Result<BTreeSet<Blake3Digest>> {
        let listed = self.list_digests("snapshots/", ".snap").await?;
        let is_recent = |digest| listed.get(digest).is_some_and(|meta| self.is_recent(meta));
        let recent = listed.keys().filter(|digest| is_recent(digest));
        let recent: BTreeSet<Blake3Digest> = recent.copied().collect();
        garbage.retained_recent += u64::try_from(recent.len()).unwrap_or(u64::MAX);

        let mut live = Live::default();
        let (mut parents, mut bases) = (BTreeSet::new(), BTreeSet::new());
        let first: BTreeSet<Blake3Digest> = named.keys().chain(&recent).copied().collect();
        for digest in &first {
            let named_by = named.get(digest).map_or(&[][..], Vec::as_slice);
            let bundle = self.read_snapshot(digest, named_by).await?;
            if recent.contains(digest) {
                parents.extend(bundle.header.parent_snapshot);
            }
            if quarantined.contains(digest) {
                bases.extend(bundle.header.parent_snapshot);
            }
            live.add(*digest, &bundle, named_by);
        }
        parents.retain(|digest| listed.contains_key(digest) && !first.contains(digest));
        for digest in &parents {
            let bundle = self.read_snapshot(digest, &[]).await?;
            live.add(*digest, &bundle, &[]);
        }
        self.keep_parts(&listed, &mut live).await?;
        bases.retain(|digest| listed.contains_key(digest));
        self.keep_listings(&bases, &mut live).await?;
        let is_live = |digest: &&Blake3Digest| live.snapshots.contains(*digest);
        garbage.snapshots = listed.keys().filter(|d| !is_live(d)).copied().collect();
        Ok(live.chunks)
    }

    /// Keep the objects of `bases`, but no chunk for them. A restore compares a quarantine with the
    /// list of files from which it was made, and needs the content of none of those.
    async fn keep_listings(&self, bases: &BTreeSet<Blake3Digest>, live: &mut Live) -> Result<()> {
        assert!(
            live.parts.is_empty(),
            "the parts of the others are kept first"
        );
        for digest in bases {
            if live.snapshots.contains(digest) {
                continue;
            }
            live.snapshots.insert(*digest);
            match self.open_snapshot(digest, &[]).await {
                Ok(bundle) => live.snapshots.extend(bundle.header.all_parts()),
                // No restore can use it, and it must not keep all other garbage in the bucket.
                Err(error @ SpaceError::IntegrityMismatch { .. }) => {
                    warn!(%digest, %error, "the base of a quarantine is damaged");
                }
                Err(error) => return Err(self.stop(&s3_keys::snapshot(digest), &error)),
            }
        }
        Ok(())
    }

    /// Read the snapshots that live ones list as their parts. One that a record needs has to be
    /// there.
    async fn keep_parts(
        &self,
        listed: &BTreeMap<Blake3Digest, ObjectMeta>,
        live: &mut Live,
    ) -> Result<()> {
        for (digest, named_by) in std::mem::take(&mut live.parts) {
            let is_known = live.snapshots.contains(&digest) && named_by.is_empty();
            if is_known || named_by.is_empty() && !listed.contains_key(&digest) {
                continue;
            }
            let bundle = self.read_snapshot(&digest, &named_by).await?;
            live.add(digest, &bundle, &[]);
        }
        // A part has no parts, and one that claims to have some keeps nothing alive.
        live.parts.clear();
        Ok(())
    }

    /// Read a live snapshot. Its header is checked against each record that names it; without
    /// one it can only cause more to be kept.
    async fn read_snapshot(
        &self,
        digest: &Blake3Digest,
        named_by: &[NamedSnapshot],
    ) -> Result<SnapshotBundle> {
        let read = self.open_snapshot(digest, named_by).await;
        read.map_err(|e| self.stop(&s3_keys::snapshot(digest), &e))
    }

    async fn open_snapshot(
        &self,
        digest: &Blake3Digest,
        named_by: &[NamedSnapshot],
    ) -> Result<SnapshotBundle> {
        let key = s3_keys::snapshot(digest);
        let object = self.store.get(&key).await?;
        let object = object.ok_or_else(|| SpaceError::NotFound { key: key.clone() })?;
        let actual = Blake3Digest::hash(&object.bytes);
        if actual != *digest {
            return Err(SpaceError::IntegrityMismatch {
                expected: digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        for named in named_by {
            open_named_snapshot(&self.authority, named, None, &object.bytes)?;
        }
        decode_snapshot(self.authority.keys, &object.bytes)
    }
}

/// Delete what the scan found, snapshots first, and return the number of objects.
async fn sweep(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    garbage: &Garbage,
) -> Result<u64> {
    let snapshots = garbage.snapshots.iter().map(s3_keys::snapshot);
    let packlets = garbage.packlets.iter().map(s3_keys::packlet);
    let mut deleted = 0;
    let claims = garbage.claims.iter().cloned();
    for key in snapshots.chain(packlets).chain(claims) {
        let result = store.delete(&key).await;
        result.map_err(|e| stopped(authority, deleted, &key, &e))?;
        deleted += 1;
    }
    Ok(deleted)
}

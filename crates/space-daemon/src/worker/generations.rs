//! Which key generations the objects of a Space name, and which of those were really in use.
//!
//! Whoever can write to the bucket can store an object that names any generation. Only that an
//! object opens proves that its generation was in use, because the key comes from the master key.

use crate::{
    packlets::{all_done, is_damage, lock, Reader},
    records::MANIFEST_AAD,
};
use serde::de::IgnoredAny;
use space_core::{
    authority::{
        open_record, CLAIM_AAD, COMMIT_CERT_AAD, COMMIT_SIG_AAD, GIT_LOCK_AAD, LEASE_AAD,
        OP_HEAD_AAD, PEER_PRESENCE_AAD, QUARANTINE_AAD, SLICE_ROOT_AAD,
    },
    crypto::{decrypt_credentials, s3_keys, SpaceDomainKeys},
    limits::{
        ACCESS_RECORD_BYTES_MAX, ACCESS_UNLISTED_MAX, PACKLET_HEADER_DECOMPRESSED_BYTES_MAX,
        PACKLET_PREFIX_BYTES, RECOVER_READS_MAX, SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    },
    merkle::{decode_snapshot, snapshot_key_id, SNAP_PREFIX_BYTES},
    model::{GenerationProof, KeyId, SealedCredentials, SealedEnvelope, UnlistedGeneration},
    packlet::{decode_header, parse_prefix},
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, PoisonError},
};

/// Largest sealed record that is read, in bytes. No record is near it.
const RECORD_BYTES_MAX: u64 = ACCESS_RECORD_BYTES_MAX as u64;
/// Largest snapshot that is read, in bytes: one that cannot be compressed, and what sealing adds.
const SNAPSHOT_BYTES_MAX: u64 = SNAPSHOT_DECOMPRESSED_BYTES_MAX as u64 + 1024 * 1024;

const _: () = assert!(PACKLET_PREFIX_BYTES > SNAP_PREFIX_BYTES);

/// How an object names its generation, and how it is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A `SealedEnvelope` with this associated data.
    Record(&'static [u8]),
    /// `SealedCredentials`.
    Credentials,
    Snapshot,
    Packlet,
}

/// Every object that names a generation: its key, or the start and the end of it.
const KINDS: [(&str, Option<&str>, Kind); 14] = [
    (s3_keys::manifest(), None, Kind::Record(MANIFEST_AAD)),
    (s3_keys::grants_current(), None, Kind::Credentials),
    (s3_keys::git_lock(), None, Kind::Record(GIT_LOCK_AAD)),
    (s3_keys::git_refs_snap(), None, Kind::Snapshot),
    ("leases/", Some(".sealed"), Kind::Record(LEASE_AAD)),
    ("roots/", Some(".sealed"), Kind::Record(SLICE_ROOT_AAD)),
    ("peers/", Some(".sealed"), Kind::Record(PEER_PRESENCE_AAD)),
    ("quarantine/", Some(".sealed"), Kind::Record(QUARANTINE_AAD)),
    ("refs/op_heads/", Some(".sealed"), Kind::Record(OP_HEAD_AAD)),
    (
        s3_keys::CLAIMS_PREFIX,
        Some(".sealed"),
        Kind::Record(CLAIM_AAD),
    ),
    (
        "commits/certs/",
        Some(".sealed"),
        Kind::Record(COMMIT_CERT_AAD),
    ),
    (
        "commits/sigs/",
        Some(".sealed"),
        Kind::Record(COMMIT_SIG_AAD),
    ),
    ("packlets/", Some(".spack"), Kind::Packlet),
    ("snapshots/", Some(".snap"), Kind::Snapshot),
];

/// One listed object of a kind that names a generation.
#[derive(Debug, Clone)]
struct Named {
    kind: Kind,
    meta: ObjectMeta,
}

/// What the objects that name one generation have in common.
#[derive(Debug)]
struct Generation {
    first: ObjectMeta,
    last_stored_at: u64,
    objects: Vec<Named>,
}

/// The generation that each object names.
pub(super) struct Generations {
    /// The store's time of the first object of each generation.
    begun: HashMap<KeyId, u64>,
    /// Generation of each sealed record.
    of_record: HashMap<String, KeyId>,
    /// Those that no known access record lists, the oldest first.
    unlisted: Vec<(KeyId, Generation)>,
    /// Keys of objects that do not say which generation they are of.
    pub(super) unreadable: Vec<String>,
}

impl Generations {
    /// Read the generation of every object. `is_listed` says which ones an access record has.
    pub(super) async fn read(
        store: &dyn ObjectStore,
        is_listed: impl Fn(&KeyId) -> bool,
    ) -> Result<Self> {
        let mut found = Self {
            begun: HashMap::new(),
            of_record: HashMap::new(),
            unlisted: Vec::new(),
            unreadable: Vec::new(),
        };
        let mut unlisted: HashMap<KeyId, Generation> = HashMap::new();
        for (named, key_id) in read_key_ids(store, list_named(store).await?).await? {
            let Some(key_id) = key_id else {
                found.unreadable.push(named.meta.key);
                continue;
            };
            let at = named.meta.stored_at_unix;
            let begun = found.begun.entry(key_id).or_insert(at);
            *begun = at.min(*begun);
            if matches!(named.kind, Kind::Record(_)) {
                found.of_record.insert(named.meta.key.clone(), key_id);
            }
            if is_listed(&key_id) {
                continue;
            }
            let generation = unlisted.entry(key_id).or_insert_with(|| Generation {
                first: named.meta.clone(),
                last_stored_at: at,
                objects: Vec::new(),
            });
            generation.last_stored_at = generation.last_stored_at.max(at);
            if at < generation.first.stored_at_unix {
                generation.first = named.meta.clone();
            }
            generation.objects.push(named);
        }
        found.unlisted = unlisted.into_iter().collect();
        found
            .unlisted
            .sort_by_key(|(id, found)| (found.first.stored_at_unix, *id.as_bytes()));
        found.unreadable.sort();
        Ok(found)
    }

    /// Number of generations that no known access record lists.
    pub(super) fn unlisted_total(&self) -> usize {
        self.unlisted.len()
    }

    /// Generation of the record at `key`.
    pub(super) fn of_record(&self, key: &str) -> Option<KeyId> {
        self.of_record.get(key).copied()
    }

    /// Keys of the sealed records that say which generation they are of.
    pub(super) fn record_keys(&self) -> impl Iterator<Item = &String> {
        self.of_record.keys()
    }

    /// Keys of every object of the generations in `tested` of which nothing opens, in order.
    pub(super) fn unopened(&self, tested: &[UnlistedGeneration]) -> Vec<String> {
        assert!(tested.len() <= self.unlisted.len());
        let mut keys = Vec::new();
        for (found, (key_id, generation)) in tested.iter().zip(&self.unlisted) {
            assert_eq!(found.key_id, *key_id);
            if found.proof == GenerationProof::Fails {
                keys.extend(
                    generation
                        .objects
                        .iter()
                        .map(|named| named.meta.key.clone()),
                );
            }
        }
        keys.sort_unstable();
        keys
    }

    /// When the first object of `key_id` that is still there was stored.
    pub(super) fn begun(&self, key_id: &KeyId) -> Option<u64> {
        self.begun.get(key_id).copied()
    }

    /// Say of the oldest unlisted generations whether something opens under them. `keys` hold
    /// those that can be tested.
    ///
    /// Every object of a generation is tried until one opens, so that no number of planted ones
    /// hides a real one.
    pub(super) async fn test(
        &self,
        store: &dyn ObjectStore,
        keys: &SpaceDomainKeys,
    ) -> Result<Vec<UnlistedGeneration>> {
        let tested = self.unlisted.iter().take(ACCESS_UNLISTED_MAX);
        let (mut small, mut snapshots) = (VecDeque::new(), VecDeque::new());
        for (key_id, generation) in tested.clone().filter(|(id, _)| keys.holds(id)) {
            for named in &generation.objects {
                let is_small = named.kind != Kind::Snapshot;
                let queue = if is_small { &mut small } else { &mut snapshots };
                queue.push_back((*key_id, named));
            }
        }
        let opened = Mutex::new(HashMap::new());
        open_each(store, keys, small, &opened, RECOVER_READS_MAX).await?;
        // A snapshot can be large and is read as a whole, so one at a time.
        open_each(store, keys, snapshots, &opened, 1).await?;
        let opened = opened.into_inner().unwrap_or_else(PoisonError::into_inner);
        let describe = |(key_id, generation): &(KeyId, Generation)| {
            let example = opened.get(key_id);
            let proof = match example {
                Some(_) => GenerationProof::Opens,
                None if keys.holds(key_id) => GenerationProof::Fails,
                None => GenerationProof::Untested,
            };
            UnlistedGeneration {
                key_id: *key_id,
                proof,
                objects: generation.objects.len() as u64,
                first_stored_at: generation.first.stored_at_unix,
                last_stored_at: generation.last_stored_at,
                example: example.unwrap_or(&generation.first.key).clone(),
            }
        };
        Ok(tested.map(describe).collect())
    }
}

/// List every object of every kind that names a generation.
async fn list_named(store: &dyn ObjectStore) -> Result<Vec<Named>> {
    let mut named = Vec::new();
    for (start, end, kind) in KINDS {
        for meta in store.list(start).await? {
            let is_one = end.map_or(meta.key == start, |end| meta.key.ends_with(end));
            if is_one {
                named.push(Named { kind, meta });
            }
        }
    }
    Ok(named)
}

/// Read which generation each object names. An object that is gone meanwhile is left out.
async fn read_key_ids(
    store: &dyn ObjectStore,
    named: Vec<Named>,
) -> Result<Vec<(Named, Option<KeyId>)>> {
    let unread = Mutex::new(named);
    let read = Mutex::new(Vec::new());
    let read_next = || async {
        loop {
            let next = lock(&unread).pop();
            let Some(named) = next else {
                return Ok(());
            };
            match undamaged(read_key_id(store, &named).await)? {
                Some(Some(key_id)) => lock(&read).push((named, Some(key_id))),
                Some(None) => {}
                None => lock(&read).push((named, None)),
            }
        }
    };
    let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_next()) });
    all_done(readers.collect()).await?;
    assert!(lock(&unread).is_empty());
    Ok(read.into_inner().unwrap_or_else(PoisonError::into_inner))
}

/// `None` in place of an error that is about the bytes of an object or about its key.
fn undamaged<T>(outcome: Result<T>) -> Result<Option<T>> {
    match outcome {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_damage(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// `None` if the object is gone.
async fn read_key_id(store: &dyn ObjectStore, named: &Named) -> Result<Option<KeyId>> {
    let prefix = match named.kind {
        Kind::Record(_) | Kind::Credentials => {
            let Some(bytes) = read_whole(store, named, RECORD_BYTES_MAX).await? else {
                return Ok(None);
            };
            return parse_key_id(named.kind, &bytes).map(Some);
        }
        Kind::Snapshot => SNAP_PREFIX_BYTES,
        Kind::Packlet => PACKLET_PREFIX_BYTES,
    };
    let bytes = read_start(store, named, 0, prefix as u64).await?;
    bytes
        .map(|bytes| match named.kind {
            Kind::Packlet => parse_prefix(&bytes).map(|(_, sealed_under)| sealed_under.key_id),
            _ => snapshot_key_id(&bytes),
        })
        .transpose()
}

/// Generation of the sealed record or of the Git refs that were read from `key`.
pub(super) fn key_id_of(key: &str, bytes: &[u8]) -> Result<KeyId> {
    if key == s3_keys::git_refs_snap() {
        snapshot_key_id(bytes)
    } else {
        parse_key_id(Kind::Record(&[]), bytes)
    }
}

fn parse_key_id(kind: Kind, bytes: &[u8]) -> Result<KeyId> {
    let parsed = if kind == Kind::Credentials {
        serde_json::from_slice(bytes).map(|sealed: SealedCredentials| sealed.key_id)
    } else {
        serde_json::from_slice(bytes).map(|sealed: SealedEnvelope| sealed.key_id)
    };
    parsed.map_err(|e| not_a_record(&e))
}

fn not_a_record(err: &serde_json::Error) -> SpaceError {
    SpaceError::Serialization {
        reason: format!("not a sealed record: {err}"),
    }
}

/// Read an object if it was listed with at most `max` bytes.
async fn read_whole(store: &dyn ObjectStore, named: &Named, max: u64) -> Result<Option<Vec<u8>>> {
    let ObjectMeta { key, size, .. } = &named.meta;
    if *size > max {
        return Err(SpaceError::PayloadTooLarge {
            kind: "sealed object",
            bytes: usize::try_from(*size).unwrap_or(usize::MAX),
            max: usize::try_from(max).unwrap_or(usize::MAX),
        });
    }
    Ok(store.get(key).await?.map(|object| object.bytes))
}

/// Read `len` bytes from `start` if the object was listed with as many.
async fn read_start(
    store: &dyn ObjectStore,
    named: &Named,
    start: u64,
    len: u64,
) -> Result<Option<Vec<u8>>> {
    assert!(len > 0);
    let end = start.saturating_add(len);
    if named.meta.size < end {
        return Err(SpaceError::Validation {
            reason: format!("object is shorter than {end} bytes"),
        });
    }
    store.get_range(&named.meta.key, start, end - 1).await
}

/// Try the objects in `queue` with `readers` at a time, and note one of each generation that
/// opens. Further objects of such a generation are not read.
async fn open_each(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    queue: VecDeque<(KeyId, &Named)>,
    opened: &Mutex<HashMap<KeyId, String>>,
    readers: usize,
) -> Result<()> {
    assert!(readers > 0);
    let queue = Mutex::new(queue);
    let open_next = || async {
        loop {
            let next = lock(&queue).pop_front();
            let Some((key_id, named)) = next else {
                return Ok(());
            };
            if lock(opened).contains_key(&key_id) {
                continue;
            }
            let under = undamaged(open(store, keys, named).await)?.flatten();
            // The object may have been replaced since its generation was read.
            if under == Some(key_id) {
                lock(opened).insert(key_id, named.meta.key.clone());
            }
        }
    };
    let readers = (0..readers).map(|_| -> Reader<'_> { Box::pin(open_next()) });
    all_done(readers.collect()).await?;
    assert!(lock(&queue).is_empty());
    Ok(())
}

/// Open one object. Returns the generation that it opened under, or `None` if it is gone.
async fn open(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    named: &Named,
) -> Result<Option<KeyId>> {
    let key = &named.meta.key;
    if named.kind == Kind::Packlet {
        return open_packlet(store, keys, named).await;
    }
    let max = if named.kind == Kind::Snapshot {
        SNAPSHOT_BYTES_MAX
    } else {
        RECORD_BYTES_MAX
    };
    let Some(bytes) = read_whole(store, named, max).await? else {
        return Ok(None);
    };
    match named.kind {
        Kind::Record(aad) => {
            let _: IgnoredAny = open_record(keys, key, aad, &bytes)?;
            parse_key_id(named.kind, &bytes).map(Some)
        }
        Kind::Credentials => {
            let sealed = serde_json::from_slice::<SealedCredentials>(&bytes);
            let sealed = sealed.map_err(|e| not_a_record(&e))?;
            decrypt_credentials(keys, &sealed)?;
            Ok(Some(sealed.key_id))
        }
        Kind::Snapshot | Kind::Packlet => {
            decode_snapshot(keys, &bytes)?;
            snapshot_key_id(&bytes).map(Some)
        }
    }
}

/// Open the header of a packlet with two `Range GET`s.
async fn open_packlet(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    named: &Named,
) -> Result<Option<KeyId>> {
    let prefix_len = PACKLET_PREFIX_BYTES as u64;
    let Some(prefix) = read_start(store, named, 0, prefix_len).await? else {
        return Ok(None);
    };
    let (header_len, sealed_under) = parse_prefix(&prefix)?;
    if header_len as usize > PACKLET_HEADER_DECOMPRESSED_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "packlet header",
            bytes: header_len as usize,
            max: PACKLET_HEADER_DECOMPRESSED_BYTES_MAX,
        });
    }
    let header = read_start(store, named, prefix_len, u64::from(header_len)).await?;
    let Some(header) = header else {
        return Ok(None);
    };
    decode_header(keys, &sealed_under, &header)?;
    Ok(Some(sealed_under.key_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::{
        Blake3Digest, ClaimName, IrohEndpointId, OpId, SliceKind, WorkspaceName,
    };

    fn kind_of(key: &str) -> Option<Kind> {
        let is_one = |(start, end, _): &&(&str, Option<&str>, Kind)| match end {
            None => key == *start,
            Some(end) => key.starts_with(start) && key.ends_with(end),
        };
        let mut kinds = KINDS.iter().filter(is_one);
        let kind = kinds.next().map(|(_, _, kind)| *kind);
        assert!(kinds.next().is_none(), "{key} has two kinds");
        kind
    }

    #[test]
    fn every_object_that_names_a_generation_has_a_kind() {
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let (digest, host) = (
            Blake3Digest::hash(b"a"),
            IrohEndpointId::from_bytes([1; 32]),
        );
        let workspace = WorkspaceName::new("agent-1").unwrap();
        let op = OpId::new("ab".repeat(32)).unwrap();
        let claim = ClaimName::new("task").unwrap();
        let root = |slice| s3_keys::slice_root(slice).unwrap().to_owned();
        for (key, kind) in [
            (s3_keys::manifest().to_owned(), Kind::Record(MANIFEST_AAD)),
            (s3_keys::grants_current().to_owned(), Kind::Credentials),
            (s3_keys::git_lock().to_owned(), Kind::Record(GIT_LOCK_AAD)),
            (s3_keys::git_refs_snap().to_owned(), Kind::Snapshot),
            (root(SliceKind::UnionCas), Kind::Record(SLICE_ROOT_AAD)),
            (root(SliceKind::Coord), Kind::Record(SLICE_ROOT_AAD)),
            (
                s3_keys::peer_presence(&keys, &host),
                Kind::Record(PEER_PRESENCE_AAD),
            ),
            (
                s3_keys::workspace_lease(&keys, &workspace),
                Kind::Record(LEASE_AAD),
            ),
            (s3_keys::op_head(&keys, &op), Kind::Record(OP_HEAD_AAD)),
            (s3_keys::claim(&keys, &claim), Kind::Record(CLAIM_AAD)),
            (
                s3_keys::commit_cert(&keys, &digest),
                Kind::Record(COMMIT_CERT_AAD),
            ),
            (
                s3_keys::commit_sig(&keys, &digest),
                Kind::Record(COMMIT_SIG_AAD),
            ),
            (
                s3_keys::quarantine(&keys, &workspace, 1, &host),
                Kind::Record(QUARANTINE_AAD),
            ),
            (s3_keys::snapshot(&digest), Kind::Snapshot),
            (s3_keys::packlet(&digest), Kind::Packlet),
        ] {
            assert_eq!(kind_of(&key), Some(kind), "{key}");
        }
        // The access records are not sealed under a generation that they do not list.
        for key in [
            s3_keys::access().to_owned(),
            s3_keys::access_held(&KeyId::FIRST),
        ] {
            assert_eq!(kind_of(&key), None);
        }
    }
}

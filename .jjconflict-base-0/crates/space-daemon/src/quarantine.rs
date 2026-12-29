//! Reads what the bucket has of quarantines: their records, their files, and the files from which
//! the host had started.

pub(crate) mod progress;
pub(crate) mod restore;

use crate::{
    content::ContentStore,
    packlets::{all_done, is_damage, lock, Reader},
    snapshot_sync::{empty_workspace_digest, SnapshotSource, Trust, Wanted},
    worker::list_records,
};
use space_core::{
    authority::{Accepted, NamedSnapshot, RecordAuthority},
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{RECOVER_READS_MAX, REFUSED_QUARANTINES_MAX},
    merkle::SnapshotBundle,
    model::{
        short_reason, Blake3Digest, ChunkRef, InodePayload, QuarantineId, QuarantineName,
        QuarantineRecord, RefusedQuarantine, WorkspaceName,
    },
    ports::ObjectStore,
    Result, SpaceError,
};
use space_nfs::beside_tasks;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};
use tracing::warn;

/// State of Git and `jj` at the top of a workspace. It says which commit a tree was made from, and
/// belongs to the tree that it lies in.
const TOOL_STATE: [&str; 2] = [".git", ".jj"];

/// Which quarantine a record is for.
pub(crate) fn id_of(record: &QuarantineRecord) -> QuarantineId {
    QuarantineId {
        name: QuarantineName {
            workspace: record.workspace.clone(),
            epoch: record.fenced_epoch,
        },
        host: record.holder,
    }
}

/// Key of the record of a quarantine.
pub(crate) fn key_of(keys: &SpaceDomainKeys, id: &QuarantineId) -> String {
    s3_keys::quarantine(keys, &id.name.workspace, id.name.epoch, &id.host)
}

/// The records of all hosts.
#[derive(Default)]
pub(crate) struct Records {
    pub(crate) accepted: BTreeMap<QuarantineId, Accepted<QuarantineRecord>>,
    /// Those that this host does not accept, in the order of their keys, as many as an answer has
    /// room for.
    pub(crate) refused: Vec<RefusedQuarantine>,
    pub(crate) refused_count: u64,
}

impl Records {
    fn add(&mut self, key: &str, read: Result<Accepted<QuarantineRecord>>) -> Result<()> {
        match read {
            Ok(record) => {
                let id = id_of(record.record());
                let before = self.accepted.insert(id, record);
                assert!(before.is_none(), "the key of a record follows from its id");
            }
            Err(error) if is_damage(&error) => {
                warn!(key, %error, "the record of a quarantine is refused");
                self.refused_count += 1;
                self.refused.push(RefusedQuarantine {
                    key: key.to_owned(),
                    reason: short_reason(&error.to_string()),
                });
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

/// Read every record of a quarantine. One that is refused is not left out silently, and if one
/// cannot be reached, this fails.
pub(crate) async fn read_records(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
) -> Result<Records> {
    let keys = Mutex::new(list_records(store, "quarantine/").await?);
    let records = Mutex::new(Records::default());
    let read_all = || async {
        loop {
            let next = lock(&keys).pop();
            let Some(key) = next else { return Ok(()) };
            // One that is gone was deleted since it was listed.
            if let Some(stored) = store.get_record(&key).await? {
                let accepted = authority.quarantine(&key, &stored);
                lock(&records).add(&key, accepted)?;
            }
        }
    };
    let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_all()) });
    all_done(readers.collect()).await?;
    let mut records = records.into_inner().unwrap_or_else(PoisonError::into_inner);
    records.refused.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    records.refused.truncate(REFUSED_QUARANTINES_MAX);
    Ok(records)
}

/// A file or symbolic link of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotFile {
    pub(crate) payload: InodePayload,
    pub(crate) manifest: Option<Vec<ChunkRef>>,
    pub(crate) mode: u32,
    pub(crate) size: u64,
    pub(crate) mtime_ns: u64,
}

impl SnapshotFile {
    /// Whether both have the same content and mode. Equal content has equal payloads.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.payload == other.payload && self.mode == other.mode
    }

    /// Chunks of the content, in order.
    pub(crate) fn chunks(&self) -> Vec<Blake3Digest> {
        self.chunk_refs().iter().map(|chunk| chunk.blake3).collect()
    }

    /// The same with their places in the file.
    pub(crate) fn chunk_refs(&self) -> Vec<ChunkRef> {
        match (&self.payload, &self.manifest) {
            (InodePayload::SingleChunk { blake3 }, _) => vec![ChunkRef {
                offset: 0,
                // One that does not fit is damaged, and is found to be so when it is read.
                len: u32::try_from(self.size).unwrap_or(u32::MAX),
                blake3: *blake3,
            }],
            (_, Some(manifest)) => manifest.clone(),
            _ => Vec::new(),
        }
    }
}

/// The files of a workspace by their paths in it.
pub(crate) type Files = BTreeMap<String, SnapshotFile>;

/// The files of the workspace in a snapshot, without the state of Git and `jj`.
fn files_of(bundle: &SnapshotBundle) -> Result<Files> {
    let mut files = Files::new();
    for (path, entry) in bundle.files_below(&bundle.header.root_tree)? {
        let top = path.split('/').next().unwrap_or_default();
        if TOOL_STATE.contains(&top) || matches!(entry.payload, InodePayload::Dir { .. }) {
            continue;
        }
        let manifest = match &entry.payload {
            InodePayload::Chunked { manifest_blake3 } => {
                let manifest = bundle.manifests.get(manifest_blake3).cloned();
                Some(manifest.ok_or_else(|| SpaceError::Validation {
                    reason: format!("snapshot missing manifest {manifest_blake3}"),
                })?)
            }
            _ => None,
        };
        let file = SnapshotFile {
            payload: entry.payload.clone(),
            manifest,
            mode: entry.mode,
            size: entry.size,
            mtime_ns: entry.mtime_ns,
        };
        files.insert(path, file);
    }
    Ok(files)
}

/// What the snapshots of a quarantine say.
pub(crate) struct QuarantinedTree {
    /// The snapshot that the record names.
    pub(crate) bundle: SnapshotBundle,
    pub(crate) files: Files,
    /// The files from which the host had started: those of the last snapshot that it had
    /// confirmed. `None` if that is gone or damaged.
    pub(crate) base: Option<Files>,
}

/// What a host did to the files of a workspace after its last confirmed snapshot.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Edits {
    /// Files that are new or have another content or mode. All of them if the base is not known.
    pub(crate) changed: BTreeSet<String>,
    /// Files of the base that are gone.
    pub(crate) deleted: BTreeSet<String>,
}

impl QuarantinedTree {
    pub(crate) fn edits(&self) -> Edits {
        edits_since(self.base.as_ref(), &self.files)
    }

    /// Every chunk of these files, or of all.
    pub(crate) fn chunks(&self, of: Option<&BTreeSet<String>>) -> BTreeSet<Blake3Digest> {
        let is_wanted = |path: &String| of.is_none_or(|of| of.contains(path));
        let files = self.files.iter().filter(|(path, _)| is_wanted(path));
        files.flat_map(|(_, file)| file.chunks()).collect()
    }
}

fn edits_since(base: Option<&Files>, files: &Files) -> Edits {
    let Some(base) = base else {
        return Edits {
            changed: files.keys().cloned().collect(),
            deleted: BTreeSet::new(),
        };
    };
    let is_edited = |(path, file): &(&String, &SnapshotFile)| {
        let before = base.get(*path);
        !before.is_some_and(|before| before.is_same(file))
    };
    let changed = files.iter().filter(is_edited);
    let deleted = base.keys().filter(|path| !files.contains_key(*path));
    Edits {
        changed: changed.map(|(path, _)| path.clone()).collect(),
        deleted: deleted.cloned().collect(),
    }
}

/// Reads the snapshots of quarantines.
pub(crate) struct TreeReader<'a> {
    pub(crate) store: &'a dyn ObjectStore,
    pub(crate) authority: RecordAuthority<'a>,
}

impl TreeReader<'_> {
    pub(crate) async fn read(
        &self,
        record: &Accepted<QuarantineRecord>,
    ) -> Result<QuarantinedTree> {
        // What this host keeps for its peers are the snapshots that leases name.
        let content = ContentStore::new();
        let source = SnapshotSource::new(&content, self.store);
        let named = NamedSnapshot::from(record);
        if *named.digest() == empty_workspace_digest() {
            return Err(SpaceError::Validation {
                reason: "the record of a quarantine names no snapshot".into(),
            });
        }
        let trust = Trust::Named(&self.authority, &named);
        let top = source.read_top(&trust).await?;
        let stored = source.read_parts(&trust, top, Wanted::All).await?;
        let (bundle, files) = beside_tasks(|| {
            let bundle = stored.whole()?;
            let files = files_of(&bundle)?;
            Ok::<_, SpaceError>((bundle, files))
        })?;
        let parent = bundle.header.parent_snapshot;
        let base = match parent {
            // The host had confirmed the empty workspace only.
            None => Some(Files::new()),
            Some(parent) => self.read_base(&record.record().workspace, parent).await?,
        };
        Ok(QuarantinedTree {
            bundle,
            files,
            base,
        })
    }

    /// The files of the snapshot that a verified header names as its parent. `None` if it is gone
    /// or damaged, and an error if it cannot be reached.
    async fn read_base(
        &self,
        workspace: &WorkspaceName,
        parent: Blake3Digest,
    ) -> Result<Option<Files>> {
        let content = ContentStore::new();
        let source = SnapshotSource::new(&content, self.store);
        // Nothing names it any more, but its digest is in a header that was verified.
        let trust = Trust::Known(self.authority.keys, parent);
        let read = async {
            let top = source.read_top(&trust).await?;
            if top.header.workspace.as_ref() != Some(workspace) {
                return Err(SpaceError::Validation {
                    reason: format!("snapshot {parent} is not one of workspace '{workspace}'"),
                });
            }
            let stored = source.read_parts(&trust, top, Wanted::All).await?;
            beside_tasks(|| files_of(&stored.whole()?))
        };
        match read.await {
            Ok(files) => Ok(Some(files)),
            Err(error) if is_gone(&error) => {
                warn!(%workspace, %parent, %error, "the base of a quarantine cannot be read");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// Whether `error` says that an object is not there or is of no use, and not that it could not be
/// reached.
pub(crate) const fn is_gone(error: &SpaceError) -> bool {
    matches!(error, SpaceError::NotFound { .. }) || is_damage(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: &str, mode: u32) -> SnapshotFile {
        SnapshotFile {
            payload: InodePayload::SingleChunk {
                blake3: Blake3Digest::hash(content.as_bytes()),
            },
            manifest: None,
            mode,
            size: content.len() as u64,
            mtime_ns: 1,
        }
    }

    fn files(entries: &[(&str, &str, u32)]) -> Files {
        let entries = entries.iter();
        entries
            .map(|(path, content, mode)| ((*path).to_owned(), file(content, *mode)))
            .collect()
    }

    fn paths(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn an_edit_is_another_content_or_mode_and_not_another_time() {
        let base = files(&[("a", "1", 0o644), ("b", "1", 0o644), ("c", "1", 0o644)]);
        let mut now = files(&[("a", "2", 0o644), ("b", "1", 0o755), ("d", "1", 0o644)]);
        now.insert("same".into(), file("1", 0o644));
        let mut base_with_same = base.clone();
        let older = SnapshotFile {
            mtime_ns: 0,
            ..file("1", 0o644)
        };
        base_with_same.insert("same".into(), older);
        let edits = edits_since(Some(&base_with_same), &now);
        assert_eq!(edits.changed, paths(&["a", "b", "d"]));
        assert_eq!(edits.deleted, paths(&["c"]));
        assert_eq!(edits_since(Some(&base), &base), Edits::default());
    }

    #[test]
    fn without_a_base_every_file_counts_as_edited_and_none_as_deleted() {
        let now = files(&[("a", "2", 0o644), ("b", "1", 0o755)]);
        let edits = edits_since(None, &now);
        assert_eq!(edits.changed, paths(&["a", "b"]));
        assert!(edits.deleted.is_empty());
    }
}

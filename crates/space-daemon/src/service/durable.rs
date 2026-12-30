//! What the daemon keeps in the local store to go on after a restart, and what it tells of the
//! edits that exist on this host only.
//!
//! The record is written in the same transaction as the change to a tree or mark that it belongs
//! to. A crash therefore leaves what the daemon itself would go on with.

use super::{publish::SharedReports, state::AttachedSpace, ActiveLease};
use crate::{contributions::Copies, limits::FLUSH_ERROR_CHARS_MAX, publication::scope};
use serde::{Deserialize, Serialize};
use space_core::{
    format::Outdated,
    leases::HeldLease,
    model::{
        Blake3Digest, DurabilityStatus, LeaseMode, SharedPublicationScope, SharedPublicationState,
        SharedPublicationStatus, WorkspaceDurability, WorkspaceFlushState, WorkspaceName,
    },
    ports::Moment,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{
    storage::{EditLedger, EditMark, Room, StoreTx},
    EncryptedLocalStore, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// Name of the record among the metadata of the store.
const ATTACHMENT: &str = "attachment";
const DIGEST_BYTES: usize = 32;

/// A workspace that another host has taken, with the edits of this host in quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fence {
    /// Epoch that this host held.
    pub(super) fenced_epoch: u64,
    /// Epoch that took the workspace.
    pub(super) winning_epoch: u64,
    /// Whether the tree of the new holder is shown. Until then the workspace is empty, or shows
    /// the tree that this host stored last.
    pub(super) adopted: bool,
    pub(super) last_flush_at: Option<u64>,
    /// Why the tree of the new holder could not be loaded.
    #[serde(skip)]
    pub(super) last_error: Option<String>,
}

/// An [`ActiveLease`] without its signing key. Its carry set is stored beside it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredLease {
    held: HeldLease,
    mode: LeaseMode,
    seq: u64,
    confirmed: Blake3Digest,
    confirmed_roots: Option<space_core::crypto::SnapshotRoots>,
    last_flush_at: Option<u64>,
    last_contributed_at: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAttachment {
    mountpoint: Option<PathBuf>,
    lease_mode: Option<LeaseMode>,
    /// Patterns by which edits were told from host-local scratch.
    ignore: Vec<String>,
    held: BTreeMap<WorkspaceName, StoredLease>,
    fenced: BTreeMap<WorkspaceName, Fence>,
}

/// An encoded record, which [`restore`] reads.
#[must_use]
pub(super) struct AttachmentRecord(Vec<u8>);

impl AttachmentRecord {
    pub(super) fn put(&self, tx: &mut StoreTx<'_>) -> Result<()> {
        tx.put_meta(ATTACHMENT, &self.0)
    }
}

/// What an earlier run has left in the local store.
#[derive(Default)]
pub(super) struct RestoredAttachment {
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) lease_mode: Option<LeaseMode>,
    pub(super) ignore: SpaceIgnore,
    pub(super) leases: BTreeMap<WorkspaceName, ActiveLease>,
    pub(super) fenced: BTreeMap<WorkspaceName, Fence>,
}

fn carry_name(workspace: &WorkspaceName) -> String {
    format!("carry/{workspace}")
}

pub(super) fn put_carry(
    tx: &mut StoreTx<'_>,
    workspace: &WorkspaceName,
    carry: &BTreeSet<Blake3Digest>,
) -> Result<()> {
    let digests: Vec<[u8; DIGEST_BYTES]> = carry.iter().map(|d| *d.as_bytes()).collect();
    tx.put_meta(&carry_name(workspace), digests.as_flattened())
}

fn read_carry(
    store: &EncryptedLocalStore,
    workspace: &WorkspaceName,
) -> Result<BTreeSet<Blake3Digest>> {
    let raw = store.get_meta(&carry_name(workspace))?.unwrap_or_default();
    let (digests, rest) = raw.as_chunks::<DIGEST_BYTES>();
    if rest.is_empty() {
        return Ok(digests
            .iter()
            .map(|d| Blake3Digest::from_bytes(*d))
            .collect());
    }
    Err(SpaceError::Serialization {
        reason: format!("the carry set of workspace '{workspace}' is damaged"),
    })
}

/// Read what [`AttachedSpace::save`] stored last. A store that crashed before the first time has
/// no workspaces.
///
/// Nothing tells when the leases were checked last, so they count as not checked since.
pub(super) fn restore(store: &EncryptedLocalStore) -> Result<RestoredAttachment> {
    let Some(raw) = store.get_meta(ATTACHMENT)? else {
        return Ok(RestoredAttachment::default());
    };
    let stored: StoredAttachment =
        serde_json::from_slice(&raw).map_err(|err| SpaceError::Serialization {
            reason: format!("the record of the last attachment is damaged: {err}"),
        })?;
    let mut leases = BTreeMap::new();
    for (workspace, lease) in stored.held {
        let active = ActiveLease {
            carry: Arc::new(read_carry(store, &workspace)?),
            held: lease.held,
            mode: lease.mode,
            seq: lease.seq,
            confirmed: lease.confirmed,
            checked: Moment::LONG_AGO,
            confirmed_roots: lease.confirmed_roots,
            contribution_error: None,
            last_contributed_at: lease.last_contributed_at,
            last_flush_at: lease.last_flush_at,
            last_error: None,
            is_superseded: false,
            commit_signer: None,
        };
        leases.insert(workspace, active);
    }
    assert!(stored
        .fenced
        .keys()
        .all(|fenced| !leases.contains_key(fenced)));
    Ok(RestoredAttachment {
        mountpoint: stored.mountpoint,
        lease_mode: stored.lease_mode,
        ignore: SpaceIgnore::from_patterns(stored.ignore),
        leases,
        fenced: stored.fenced,
    })
}

impl AttachedSpace {
    /// Store `change` together with the current lease list, mountpoint and patterns.
    pub(super) fn save(&self, change: impl FnOnce(&mut StoreTx<'_>) -> Result<()>) -> Result<()> {
        self.save_with_mountpoint(self.mountpoint.clone(), change)
    }

    /// Like [`AttachedSpace::save`], for a mountpoint at which the Space is about to be mounted.
    pub(super) fn save_with_mountpoint(
        &self,
        mountpoint: Option<PathBuf>,
        change: impl FnOnce(&mut StoreTx<'_>) -> Result<()>,
    ) -> Result<()> {
        let record = self.record_with_mountpoint(mountpoint)?;
        let mut tx = self.local.store().begin(Room::Reserve)?;
        change(&mut tx)?;
        record.put(&mut tx)?;
        tx.commit()?;
        self.sync_watch();
        Ok(())
    }

    /// The current lease list, mountpoint and patterns, to be stored with another change.
    pub(super) fn record(&self) -> Result<AttachmentRecord> {
        self.record_with_mountpoint(self.mountpoint.clone())
    }

    fn record_with_mountpoint(&self, mountpoint: Option<PathBuf>) -> Result<AttachmentRecord> {
        let held = self.leases.iter().map(|(workspace, active)| {
            let stored = StoredLease {
                held: active.held.clone(),
                mode: active.mode,
                seq: active.seq,
                confirmed: active.confirmed,
                confirmed_roots: active.confirmed_roots,
                last_flush_at: active.last_flush_at,
                last_contributed_at: active.last_contributed_at,
            };
            (workspace.clone(), stored)
        });
        let stored = StoredAttachment {
            mountpoint,
            lease_mode: self.lease_mode,
            ignore: self.ignore.patterns().to_vec(),
            held: held.collect(),
            fenced: self.fenced.clone(),
        };
        let raw = serde_json::to_vec(&stored).map_err(|err| SpaceError::Serialization {
            reason: format!("failed to encode the record of the attachment: {err}"),
        })?;
        Ok(AttachmentRecord(raw))
    }

    /// Use the patterns that the bucket has now. If they are others, the next snapshot of each
    /// held workspace may contain other files than the last one, which counts as an edit.
    pub(super) fn use_ignore(&mut self, ignore: SpaceIgnore) -> Result<()> {
        if self.ignore == ignore {
            return Ok(());
        }
        let before = std::mem::replace(&mut self.ignore, ignore);
        let saved = self.save(|tx| {
            tx.update_edits(|edits| {
                for workspace in self.leases.keys() {
                    edits.mark(&EditMark::Workspace(workspace.clone()));
                }
                true
            })
        });
        if saved.is_err() {
            // Otherwise the next call would find nothing to mark.
            self.ignore = before;
            return saved;
        }
        self.vfs.set_ignore(self.ignore.clone());
        Ok(())
    }

    /// What of the Space exists on this host only.
    pub(super) fn durability(
        &self,
        flushing: &BTreeSet<WorkspaceName>,
        reports: &SharedReports,
    ) -> Result<Durability> {
        let (vfs, fenced) = (&self.vfs, &self.fenced);
        let settled: BTreeSet<WorkspaceName> = self.left_out_and_stored()?.into_iter().collect();
        let held = (&self.leases, &settled);
        let mut durability = Durability::read(vfs, held, fenced, reports, |workspace, active| {
            if flushing.contains(workspace) {
                WorkspaceFlushState::Flushing
            } else if active.last_error.is_some() {
                WorkspaceFlushState::Failing
            } else {
                WorkspaceFlushState::Pending
            }
        })?;
        let shared = &mut durability.status.shared;
        let is_flushing = self.contributor().is_some_and(|it| flushing.contains(it));
        if shared.is_pending() && is_flushing && reports.outdated.is_none() {
            shared.state = SharedPublicationState::Publishing;
        }
        // What others contribute comes on its own way, and only to a mount. The earlier time
        // counts, so that one way that fails for good is not hidden by the other.
        let has_two_ways = shared.scope == SharedPublicationScope::Contribution;
        if has_two_ways && self.mounted_at().is_some() {
            let contributed = reports.applied.last_applied_at;
            shared.last_applied_at = shared.last_applied_at.min(contributed);
        }
        Ok(durability)
    }
}

/// What a store holds, read while it is open.
#[derive(Debug, Clone)]
pub(super) struct Durability {
    pub(super) status: DurabilityStatus,
    /// Whether the store has to be kept when the daemon ends.
    pub(super) must_retain: bool,
}

impl Durability {
    /// `waiting` tells the state of a workspace with unflushed edits. The bucket has everything of
    /// those in `settled`, and the grant does not permit storing them again.
    pub(super) fn read(
        vfs: &SpaceVfs,
        (leases, settled): (
            &BTreeMap<WorkspaceName, ActiveLease>,
            &BTreeSet<WorkspaceName>,
        ),
        fenced: &BTreeMap<WorkspaceName, Fence>,
        reports: &SharedReports,
        waiting: impl Fn(&WorkspaceName, &ActiveLease) -> WorkspaceFlushState,
    ) -> Result<Self> {
        let edits = vfs.store().edits()?;
        // Nothing can be edited or flushed then, whatever the last flush said.
        let store_error = vfs.store().check().err().map(|err| error_text(&err));
        let mut workspaces = Vec::with_capacity(leases.len() + fenced.len());
        for (workspace, active) in leases {
            let mut status = WorkspaceDurability {
                workspace: workspace.clone(),
                state: WorkspaceFlushState::Clean,
                unflushed_files: 0,
                unflushed_bytes: 0,
                last_flush_at: active.last_flush_at,
                last_error: active.last_error.clone(),
            };
            if active.is_superseded {
                status.state = WorkspaceFlushState::Fenced;
            }
            if edits.is_unflushed(workspace) {
                // Also if another host has the workspace: these edits are not in quarantine yet.
                status.state = waiting(workspace, active);
                let content = vfs.unflushed_content(workspace)?;
                (status.unflushed_files, status.unflushed_bytes) = (content.files, content.bytes);
            }
            if store_error.is_some() {
                status.last_error.clone_from(&store_error);
                if status.state != WorkspaceFlushState::Suspended && !active.is_superseded {
                    status.state = WorkspaceFlushState::Failing;
                }
            }
            workspaces.push(status);
        }
        workspaces.extend(fenced.iter().map(|(workspace, fence)| WorkspaceDurability {
            workspace: workspace.clone(),
            state: WorkspaceFlushState::Fenced,
            unflushed_files: 0,
            unflushed_bytes: 0,
            last_flush_at: fence.last_flush_at,
            last_error: fence.last_error.clone(),
        }));
        let mut status = DurabilityStatus {
            workspaces,
            unpublished_areas: edits.unpublished().into_iter().collect(),
            shared: if scope(vfs.store())? == Some(true) {
                published_status(vfs, &edits, reports)?
            } else {
                contributed_status(vfs, &edits, (leases, settled), reports)?
            },
        };
        if let Some(outdated) = &reports.outdated {
            // The pass that holds the changes back may be still to come. A host with a limited grant
            // holds nothing back, but a workspace may have commits to contribute.
            let changes_wait = edits.has_held_back() || status.shared.is_pending();
            show_outdated(&mut status.shared, outdated, changes_wait);
        }
        let must_retain = !leases.is_empty()
            || edits.unflushed().next().is_some()
            || !status.unpublished_areas.is_empty()
            || !vfs.store().journal_keys()?.is_empty();
        assert!(must_retain || status.unflushed().next().is_none());
        Ok(Self {
            status,
            must_retain,
        })
    }
}

/// Say in `shared` that this host is outdated. This wins, because nothing else helps.
fn show_outdated(shared: &mut SharedPublicationStatus, outdated: &Outdated, changes_wait: bool) {
    let outdated = Outdated {
        changes_wait,
        ..outdated.clone()
    };
    shared.state = SharedPublicationState::Outdated;
    shared.last_error = Some(bounded_text(&outdated.to_string()));
    assert_eq!(shared.is_pending(), changes_wait);
}

/// What has become of changes in the shared areas that this host publishes itself.
fn published_status(
    vfs: &SpaceVfs,
    edits: &EditLedger,
    reports: &SharedReports,
) -> Result<SharedPublicationStatus> {
    let SharedReports {
        applied, published, ..
    } = reports;
    let is_waiting = edits.has_unpublished_changes() || edits.operations_wait();
    let failure = published.last_error.as_deref();
    let state = match (is_waiting, published.is_running, failure) {
        (false, ..) => reports.stored_state(),
        (true, true, _) => SharedPublicationState::Publishing,
        (true, false, None) => SharedPublicationState::Pending,
        (true, false, Some(_)) => SharedPublicationState::Failing,
    };
    let last_error = published.reason().or_else(|| applied.error());
    let last_error = last_error.or(applied.jj_problem.as_deref());
    let copies = Copies::read(vfs)?;
    Ok(SharedPublicationStatus {
        state,
        scope: SharedPublicationScope::Shared,
        last_published_at: published.last_published_at,
        last_applied_at: published.last_applied_at,
        last_error: last_error.map(bounded_text),
        diverged_refs: copies.refs.into_iter().collect(),
        conflict_paths: copies.paths.into_iter().collect(),
        unpublished: edits.left_out().iter().cloned().collect(),
    })
}

/// What has become of changes in the shared areas that a workspace contributes.
fn contributed_status(
    vfs: &SpaceVfs,
    edits: &EditLedger,
    (leases, settled): (
        &BTreeMap<WorkspaceName, ActiveLease>,
        &BTreeSet<WorkspaceName>,
    ),
    reports: &SharedReports,
) -> Result<SharedPublicationStatus> {
    let is_its = |(name, active): &(&WorkspaceName, &ActiveLease)| {
        !active.is_superseded && !settled.contains(*name)
    };
    let held = || leases.iter().filter(is_its);
    let SharedReports {
        applied, published, ..
    } = reports;
    // Without a workspace, nothing of this host is published.
    let is_waiting = held().next().is_some() && edits.has_uncontributed()
        || held().any(|(workspace, _)| edits.is_behind(workspace));
    let failure = held().find_map(|(_, active)| active.contribution_error.as_deref());
    let last_error = failure.or_else(|| applied.error());
    let last_error = last_error.or_else(|| published.reason());
    let last_error = last_error.or(applied.jj_problem.as_deref());
    let copies = Copies::read(vfs)?;
    let unpublished = edits.left_out().union(&published.left_out);
    Ok(SharedPublicationStatus {
        state: match (is_waiting, failure) {
            (false, _) => reports.stored_state(),
            (true, None) => SharedPublicationState::Pending,
            (true, Some(_)) => SharedPublicationState::Failing,
        },
        scope: SharedPublicationScope::Contribution,
        last_published_at: held()
            .filter_map(|(_, active)| active.last_contributed_at)
            .max(),
        last_applied_at: published.last_applied_at,
        last_error: last_error.map(bounded_text),
        diverged_refs: copies.refs.into_iter().collect(),
        conflict_paths: copies.paths.into_iter().collect(),
        unpublished: unpublished.cloned().collect(),
    })
}

/// The text of `err` for a status, of bounded length.
pub(super) fn error_text(err: &SpaceError) -> String {
    bounded_text(&err.to_string())
}

fn bounded_text(text: &str) -> String {
    let mut text: String = text.chars().take(FLUSH_ERROR_CHARS_MAX).collect();
    if text.is_empty() {
        text.push_str("unknown error");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_workspace_has_a_carry_set_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let sets = ["one", "two"].map(|name| {
            let chunks = [name, "both"].map(|chunk| Blake3Digest::hash(chunk.as_bytes()));
            (WorkspaceName::new(name).unwrap(), BTreeSet::from(chunks))
        });
        let mut tx = store.begin(Room::Free).unwrap();
        for (workspace, carry) in &sets {
            put_carry(&mut tx, workspace, carry).unwrap();
        }
        tx.commit().unwrap();
        for (workspace, carry) in &sets {
            assert_eq!(read_carry(&store, workspace).unwrap(), *carry);
        }
        let other = WorkspaceName::new("other").unwrap();
        assert_eq!(read_carry(&store, &other).unwrap(), BTreeSet::new());

        let mut tx = store.begin(Room::Free).unwrap();
        tx.put_meta(&carry_name(&other), &[0; DIGEST_BYTES + 1])
            .unwrap();
        tx.commit().unwrap();
        assert!(read_carry(&store, &other).is_err());
    }

    #[test]
    fn an_error_text_is_bounded_and_never_empty() {
        for (chars, kept) in [
            (FLUSH_ERROR_CHARS_MAX - 1, FLUSH_ERROR_CHARS_MAX - 1),
            (FLUSH_ERROR_CHARS_MAX, FLUSH_ERROR_CHARS_MAX),
            (FLUSH_ERROR_CHARS_MAX + 1, FLUSH_ERROR_CHARS_MAX),
        ] {
            let err = SpaceError::Io(std::io::Error::other("ä".repeat(chars)));
            let prefix = err.to_string().chars().count() - chars;
            let expected = (kept + prefix).min(FLUSH_ERROR_CHARS_MAX);
            assert_eq!(error_text(&err).chars().count(), expected);
        }
        assert_ne!(error_text(&SpaceError::AccessChanged), "");
    }
}

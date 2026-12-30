//! Heads among the operations of `jj`, which have a record each.

use super::{
    bases::{read, update, update_alone, OPERATION_HEADS},
    coord::{add_head, CoordOutcome},
    slice::SliceJob,
};
use crate::{
    contributions::{
        apply::{is_locked, locked_ref, pack_refs},
        repository::find,
        restore::{local_refs, operation_heads},
        tools::check_jj,
        trial::Trial,
    },
    limits::{ANNOUNCED_REMOVALS_MAX, JJ_HEADS_MAX},
};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    model::{Blake3Digest, ControlFrame, OpId},
    op_heads::OpHeadManager,
    shared::{merge_heads, Bases, Branches, Head, HeadMerge, RefName},
    vcs::JJ_GIT_TARGET_POINTER,
    Result, SpaceError,
};
use space_nfs::{crash_point, storage::StoreView, SpaceVfs, Staged};
use std::collections::{BTreeMap, BTreeSet};
use tracing::warn;

type HeadBases = Bases<String, Head>;
type Ids = BTreeSet<String>;

const JJ_REPO: &str = "repo/.jj/repo";
const FILE_MODE: u32 = 0o644;

/// What is known about the stored heads.
#[derive(Debug, Default)]
pub struct HeadsMemory {
    /// `ETag` and operation of each record that was read, or why it does not count.
    records: BTreeMap<String, (String, std::result::Result<String, String>)>,
    /// Sets of heads that `jj` cannot merge, with the reason.
    refused: BTreeMap<Ids, String>,
}

/// Heads that wait until the workspaces are flushed as they were when a pass read them.
#[derive(Debug, Clone, Default)]
pub struct WaitingHeads {
    /// That time.
    pub until_ns: u64,
    /// The heads of this host.
    pub local: Ids,
    /// Those that the bucket had before the pass looked at the refs. The refs of later ones may
    /// not be here.
    pub stored: Ids,
    /// Whether refs are still to come that the pass could not apply.
    pub lacks_refs: bool,
    /// Whether commits are missing that `jj` has marked on other hosts.
    pub lacks_marked_commits: bool,
    /// Marks of `jj` that were deleted here and that new operations can need.
    pub deleted_marks: Branches,
}

impl WaitingHeads {
    /// The heads of this host, as a pass has read them at `until_ns`. What it finds out about the
    /// refs and the bucket is noted later.
    pub fn new(until_ns: u64, local: Ids) -> Self {
        Self {
            until_ns,
            local,
            ..Self::default()
        }
    }

    /// Note what the pass could do with the refs.
    pub fn note_refs(&mut self, refs: &CoordOutcome) {
        self.lacks_refs = refs.lacks_refs();
        self.lacks_marked_commits = refs.lacks_marked_commits();
        self.deleted_marks.clone_from(&refs.deleted_marks);
    }
}

/// What became of the heads in the repository of this host.
enum Applied {
    Done,
    /// `jj` has changed something meanwhile.
    Changed,
    /// Git has locked this mark, or the list of refs.
    Locked(RefName),
}

/// How the heads were merged.
#[derive(Debug, Clone, Default)]
pub struct HeadsOutcome {
    /// Why heads of other hosts are not used here.
    pub problem: Option<String>,
    /// Whether another pass can do more.
    pub is_waiting: bool,
    /// Operations of other hosts that are not here.
    pub missing: Ids,
    /// Whether `jj` cannot use them here, probably because commits are missing.
    pub lacks_commits: bool,
}

impl HeadsMemory {
    /// Those of `heads` whose stored record does not count.
    fn refused_among(&self, heads: &Ids, keys: &SpaceDomainKeys) -> Ids {
        let mut refused = Ids::new();
        for id in heads {
            let Ok(op_id) = OpId::new(id) else {
                continue;
            };
            let key = s3_keys::op_head(keys, &op_id);
            if matches!(self.records.get(&key), Some((_, Err(_)))) {
                refused.insert(id.clone());
            }
        }
        refused
    }
}

impl SliceJob {
    /// Read the heads that other hosts and this one have published.
    pub(super) async fn stored_heads(&self, memory: &mut HeadsMemory) -> Result<Ids> {
        let manager = OpHeadManager::new(self.authority(), self.store.as_ref());
        let listed = manager.list().await?;
        memory
            .records
            .retain(|key, _| listed.iter().any(|object| object.key == *key));
        for object in listed {
            let known = memory.records.get(&object.key);
            if known.is_some_and(|(etag, _)| *etag == object.etag) {
                continue;
            }
            let read = match manager.read(&object.key).await {
                Ok(None) => continue,
                Ok(Some(found)) => Ok(found.record().op_id.as_str().to_owned()),
                Err(error @ (SpaceError::Storage { .. } | SpaceError::Io(_))) => {
                    return Err(error);
                }
                Err(error) => {
                    warn!(key = %object.key, %error, "a head among the jj operations is refused");
                    Err(error.to_string())
                }
            };
            memory.records.insert(object.key, (object.etag, read));
        }
        let heads = memory.records.values();
        Ok(heads.filter_map(|(_, id)| id.clone().ok()).collect())
    }

    /// Merge the heads of this host with the stored ones. Those of others wait while refs are
    /// still to come: `jj` would take a bookmark whose ref is missing or old for one that was
    /// deleted or moved back.
    pub(super) async fn merge_heads(
        &self,
        view: &StoreView,
        waiting: &WaitingHeads,
        memory: &mut HeadsMemory,
    ) -> Result<HeadsOutcome> {
        let (local, stored) = (&waiting.local, &waiting.stored);
        let mut bases: HeadBases = read(self.vfs().store(), OPERATION_HEADS)?;
        for id in memory.refused_among(local, &self.domain_keys) {
            // Whoever replaces a head deletes its record. One that does not count says nothing.
            bases.applied(&id, None);
        }
        let merge = merge_heads(&bases, local, stored);
        if self.may_publish() && merge.publishes() {
            self.publish_heads(&merge).await?;
        }
        let (agreed, is_published) = (merge.agreed.clone(), self.may_publish());
        let noted = self.blocking(move |vfs| {
            update_alone(vfs, OPERATION_HEADS, |bases: &mut HeadBases| {
                bases.record(&agreed, is_published);
                Ok(())
            })
        });
        noted.await?;
        if merge.add.is_empty() && merge.remove.is_empty() || !self.is_mounted {
            return Ok(HeadsOutcome::default());
        }
        let missing = self.missing_operations(&merge.add).await?;
        if !missing.is_empty() {
            return Ok(HeadsOutcome {
                is_waiting: true,
                missing,
                ..HeadsOutcome::default()
            });
        }
        if waiting.lacks_refs {
            return Ok(HeadsOutcome {
                is_waiting: true,
                ..HeadsOutcome::default()
            });
        }
        self.use_heads(view, waiting, merge, memory).await
    }

    /// Put what `merge` found into the repository of this host, if `jj` can use it.
    async fn use_heads(
        &self,
        view: &StoreView,
        waiting: &WaitingHeads,
        merge: HeadMerge<String>,
        memory: &mut HeadsMemory,
    ) -> Result<HeadsOutcome> {
        // New operations can name a commit whose mark `jj util gc` has deleted here before they
        // came. Without it, Git would delete the commit.
        let (mut marks, mut lacks_commits) = (Branches::new(), false);
        if !merge.add.is_empty() {
            let complete = self.applier.complete(waiting.deleted_marks.clone());
            let (here, gone) = complete.await?;
            lacks_commits = waiting.lacks_marked_commits || !gone.is_empty();
            marks = here;
        }
        let tried = self.try_heads(view, &waiting.local, &merge, (memory, lacks_commits));
        if let Some(problem) = tried.await? {
            // Nothing is removed either: the store keeps both sides, and so does this host.
            return Ok(HeadsOutcome {
                problem: Some(problem),
                lacks_commits,
                ..HeadsOutcome::default()
            });
        }
        let before = waiting.local.clone();
        let applied = self.blocking(move |vfs| apply_heads(vfs, &before, &merge, marks));
        let applied = applied.await?;
        crash_point();
        Ok(HeadsOutcome {
            is_waiting: !matches!(applied, Applied::Done),
            problem: match &applied {
                Applied::Locked(name) => Some(locked_ref(name)),
                Applied::Done | Applied::Changed => None,
            },
            ..HeadsOutcome::default()
        })
    }

    /// Those of `ids` whose operation is not here.
    async fn missing_operations(&self, ids: &Ids) -> Result<Ids> {
        let ids = ids.clone();
        self.blocking(move |vfs| {
            let view = vfs.store().view()?;
            let mut missing = Ids::new();
            for id in ids {
                if find(&view, &format!("repo/{}", operation_path(&id)))?.is_none() {
                    missing.insert(id);
                }
            }
            Ok(missing)
        })
        .await
    }

    /// Publish new heads, and then delete those that they replace.
    async fn publish_heads(&self, merge: &HeadMerge<String>) -> Result<()> {
        if merge.publish.len() > JJ_HEADS_MAX {
            return Err(SpaceError::Validation {
                reason: format!("jj has more than {JJ_HEADS_MAX} concurrent operations"),
            });
        }
        let ids = |ids: &Ids| ids.iter().map(OpId::new).collect::<Result<Vec<_>>>();
        let (publish, retract) = (ids(&merge.publish)?, ids(&merge.retract)?);
        let agreed = merge.agreed.clone();
        let saved = self.blocking(move |vfs| {
            update_alone(vfs, OPERATION_HEADS, |bases: &mut HeadBases| {
                // No snapshot belongs to it, and its outcome shows in the records themselves.
                bases.sending(Blake3Digest::hash(OPERATION_HEADS.as_bytes()), &agreed);
                Ok(())
            })
        });
        saved.await?;
        self.vfs().store().synced().await?;
        let manager = OpHeadManager::new(self.authority(), self.store.as_ref());
        let workspace = self.held.first();
        for id in &publish {
            let (signer, grant) = (&self.signer, Some(&self.grant));
            manager.publish(signer, grant, id, workspace).await?;
            crash_point();
        }
        for id in &retract {
            manager.retract(id).await?;
            crash_point();
        }
        let removed = retract.into_iter().take(ANNOUNCED_REMOVALS_MAX).collect();
        self.mesh.announce_soon(ControlFrame::AnnounceOpHeads {
            added: publish,
            removed,
        });
        Ok(())
    }

    /// Why `jj` could not open the repository with the merged heads, if it could not. One head
    /// needs no merge, and is only tried if this host `lacks_commits` that it may name. They can
    /// still come, so that answer is not kept.
    async fn try_heads(
        &self,
        view: &StoreView,
        local: &Ids,
        merge: &HeadMerge<String>,
        (memory, lacks_commits): (&mut HeadsMemory, bool),
    ) -> Result<Option<String>> {
        let heads: Ids = local.difference(&merge.remove).cloned().collect();
        let heads: Ids = heads.union(&merge.add).cloned().collect();
        if heads.len() > JJ_HEADS_MAX {
            return Ok(Some(format!(
                "jj has more than {JJ_HEADS_MAX} concurrent operations"
            )));
        }
        let is_merge = heads.len() > 1;
        if heads.is_empty() || !is_merge && !lacks_commits {
            return Ok(None);
        }
        if let Some(reason) = memory.refused.get(&heads) {
            return Ok(Some(reason.clone()));
        }
        // Users can have another `jj` than this process, or install it later. So these wait until
        // it can be asked, or until another host has merged them.
        if let Err(reason) = check_jj().await? {
            if !is_merge {
                return Ok(None);
            }
            return Ok(Some(format!(
                "concurrent operations of jj wait until they can be merged: {reason}"
            )));
        }
        let trial = Trial::new(&self.applier, view.clone(), heads.clone());
        let Err(reason) = trial.run().await? else {
            return Ok(None);
        };
        if lacks_commits {
            return Ok(Some(format!(
                "jj cannot use the operations of other hosts here, so they wait: {reason}"
            )));
        }
        let reason = format!(
            "jj cannot merge the operations of other hosts with those of this one, so they are \
             set aside: {reason}"
        );
        memory.refused.insert(heads, reason.clone());
        Ok(Some(reason))
    }
}

/// Path of an operation below `repo/`.
pub(super) fn operation_path(id: &str) -> String {
    format!(".jj/repo/op_store/operations/{id}")
}

/// Add heads with the `marks` that this host lacks, and then remove others, unless `jj` has changed
/// the heads since `before`.
fn apply_heads(
    vfs: &SpaceVfs,
    before: &Ids,
    merge: &HeadMerge<String>,
    mut marks: Branches,
) -> Result<Applied> {
    let mut locked = None;
    let changed = vfs.change_shared(|change| {
        if operation_heads(change)? != *before {
            return Ok(None);
        }
        for id in &merge.add {
            if !change.exists(&format!("repo/{}", operation_path(id)))? {
                return Ok(None);
            }
        }
        if !marks.is_empty() {
            let here = local_refs(change)?.refs;
            marks.retain(|name, _| !here.contains_key(name));
        }
        for name in marks.keys() {
            if is_locked(change, [name.as_str()])? {
                locked = Some(name.clone());
                return Ok(None);
            }
        }
        if !marks.is_empty() {
            pack_refs(change, &marks, &BTreeMap::new())?;
        }
        let target = format!("{JJ_REPO}/store/git_target");
        if !change.exists(&target)? {
            let pointer = JJ_GIT_TARGET_POINTER.as_bytes().to_vec();
            change.put(&target, Staged::local(FILE_MODE, pointer))?;
        }
        let head = |id: &String| format!("{JJ_REPO}/op_heads/heads/{id}");
        for id in &merge.add {
            add_head(change, &head(id))?;
        }
        for id in &merge.remove {
            change.remove(&head(id))?;
        }
        update(change, OPERATION_HEADS, |bases: &mut HeadBases| {
            merge
                .add
                .iter()
                .for_each(|id| bases.applied(id, Some(&Head::Here)));
            merge.remove.iter().for_each(|id| bases.applied(id, None));
            Ok(())
        })
        .map(Some)
    });
    Ok(match (changed?, locked) {
        (Some(()), _) => Applied::Done,
        (None, Some(name)) => Applied::Locked(name),
        (None, None) => Applied::Changed,
    })
}

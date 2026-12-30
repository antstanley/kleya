//! Lists, restores and deletes single quarantines.
//!
//! The record in the bucket decides what a quarantine is, whichever host has made it. The tree in
//! `ws/.quarantine/` does not say which files were edited. A restore takes from it the chunks that
//! the snapshot of the record names, which saves reading them from the bucket.
//!
//! None of these requests locks the state of the daemon for longer than it takes to copy what they
//! need, or to look at a newer access record.

use super::{
    refused::{Asked, Mount},
    state::AttachedSpace,
    turns::{FlushTurn, HasKeys},
    SpaceDaemon,
};
use crate::{
    contributions::apply::{hide, is_shown, Applier},
    limits::{QUARANTINE_REFS_ATTEMPTS_MAX, QUARANTINE_REFS_PAUSE, RESTORE_ATTEMPTS_MAX},
    quarantine::{
        is_gone, key_of,
        progress::Running,
        read_records,
        restore::{Contents, Restore},
        QuarantinedTree, Records, TreeReader,
    },
};
use commits::{check_commits_are_kept, show_contribution, shown_commits};
use space_core::{
    access::KnownAccess,
    authority::{Accepted, RecordAuthority},
    crypto::{canonical_cbor, AttachSubkeys},
    model::{
        short_reason, Blake3Digest, IrohEndpointId, QuarantineContent, QuarantineId,
        QuarantineInfo, QuarantineName, QuarantinePage, QuarantineRecord, RestoreReport,
        ShownCommits, SpaceConfig, SpaceIpcResponse, StoreCopyWindow, StoredQuarantine,
        UnpublishedArea, UnrestoredQuarantines, WorkspaceName,
    },
    ports::ObjectStore,
    Result, SpaceError,
};
use space_nfs::{beside_tasks, crash_point, DiskTree, SharedChange, SpaceVfs, QUARANTINE_PATH};
use std::{collections::BTreeSet, ops::Bound, sync::Arc};
use tracing::{info, warn};

mod commits;

/// Name of the note in the local store that says which quarantines of this host are restored.
const RESTORED: &str = "restored-quarantines";

/// What a client asks to be restored.
pub(super) struct RestoreRequest {
    id: QuarantineId,
    /// The snapshot that the client was shown.
    snapshot: Blake3Digest,
    /// The workspace that gets the files.
    workspace: WorkspaceName,
    dry_run: bool,
}

impl RestoreRequest {
    pub(super) const fn new(
        id: QuarantineId,
        snapshot: Blake3Digest,
        workspace: WorkspaceName,
        dry_run: bool,
    ) -> Self {
        Self {
            id,
            snapshot,
            workspace,
            dry_run,
        }
    }
}

/// What these requests use of an attachment while the state of the daemon is not locked.
struct Job {
    config: SpaceConfig,
    subkeys: AttachSubkeys,
    known: KnownAccess,
    store_copies: Vec<StoreCopyWindow>,
    store: Arc<dyn ObjectStore>,
    vfs: Arc<SpaceVfs>,
    host_endpoint: IrohEndpointId,
    /// `None` while the Space is not mounted.
    applier: Option<Applier>,
}

impl Job {
    fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.subkeys.domain_keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    fn is_own(&self, id: &QuarantineId) -> bool {
        id.host == self.host_endpoint
    }

    /// The record of `id`, or `None` if the bucket has none.
    async fn record(&self, id: &QuarantineId) -> Result<Option<Accepted<QuarantineRecord>>> {
        let key = key_of(&self.subkeys.domain_keys, id);
        let stored = self.store.get_record(&key).await?;
        let authority = self.authority();
        let record = stored.map(|stored| authority.quarantine(&key, &stored));
        record.transpose()
    }

    /// The record of `id`, which has to name the snapshot that the user was told of.
    async fn expected_record(
        &self,
        id: &QuarantineId,
        snapshot: &Blake3Digest,
    ) -> Result<Accepted<QuarantineRecord>> {
        let record = self.record(id).await?;
        let record = record.ok_or_else(|| SpaceError::NotFound {
            key: format!("record of quarantine {id}"),
        })?;
        check_snapshot(id, &record, snapshot)?;
        Ok(record)
    }

    async fn tree(&self, record: &Accepted<QuarantineRecord>) -> Result<QuarantinedTree> {
        let reader = TreeReader {
            store: self.store.as_ref(),
            authority: self.authority(),
        };
        reader.read(record).await
    }

    /// Trees in the quarantine directory of this host.
    fn local_trees(&self) -> Result<BTreeSet<QuarantineId>> {
        let names = local_names(&self.vfs)?.into_iter();
        let own = |name: QuarantineName| QuarantineId {
            name,
            host: self.host_endpoint,
        };
        Ok(names.map(own).collect())
    }
}

/// Names of the trees in the quarantine directory of this host. This only reads, so a full volume
/// or a long change does not hold it up.
fn local_names(vfs: &SpaceVfs) -> Result<BTreeSet<QuarantineName>> {
    let Some(directory) = vfs.lookup_rel_path(QUARANTINE_PATH)? else {
        return Ok(BTreeSet::new());
    };
    Ok(names_of(vfs.store().get_dirents(directory)?.keys()))
}

fn names_of<'n>(names: impl IntoIterator<Item = &'n String>) -> BTreeSet<QuarantineName> {
    let names = names.into_iter();
    names.filter_map(|name| name.parse().ok()).collect()
}

/// The quarantines that [`note_restored`] has noted.
///
/// A note that cannot be read counts as none. Quarantines are then named once more, which is no
/// reason to refuse a status.
fn read_restored(stored: Option<Vec<u8>>) -> BTreeSet<QuarantineName> {
    let names = stored.map(|bytes| ciborium::from_reader(bytes.as_slice()));
    let names = names.transpose().unwrap_or_else(|error| {
        warn!(%error, "the note of restored quarantines is damaged");
        None
    });
    names.unwrap_or_default()
}

/// Note that everything in the quarantine `name` of this host has been restored, so that nobody is
/// told to do that. The note of one that is deleted goes with the next.
fn note_restored(vfs: &SpaceVfs, name: &QuarantineName) -> Result<()> {
    vfs.change_shared(|change| {
        let mut restored = read_restored(change.meta(RESTORED)?);
        restored.insert(name.clone());
        let local = names_of(&change.names(QUARANTINE_PATH)?);
        restored.retain(|name| local.contains(name));
        change.put_meta(RESTORED, &canonical_cbor(&restored)?)?;
        Ok(Some(()))
    })?;
    Ok(())
}

/// Fail unless `record` names the snapshot that the user has seen.
fn check_snapshot(
    id: &QuarantineId,
    record: &Accepted<QuarantineRecord>,
    expected: &Blake3Digest,
) -> Result<()> {
    if record.record().orphaned_snapshot == *expected {
        return Ok(());
    }
    Err(SpaceError::Conflict {
        reason: format!("the record of quarantine {id} was replaced since it was listed"),
    })
}

impl AttachedSpace {
    fn quarantine_job(&self, daemon: &SpaceDaemon, keys: &HasKeys) -> Job {
        let applier = || {
            let scratch = daemon.scratch_dir("quarantines");
            self.applier(&daemon.contributions, keys, scratch)
        };
        Job {
            config: self.config.clone(),
            subkeys: self.subkeys.clone(),
            known: self.known.clone(),
            store_copies: self.store_copies.clone(),
            store: Arc::clone(&self.store),
            vfs: Arc::clone(&self.vfs),
            host_endpoint: self.host_endpoint,
            applier: self.repository_at().map(|_| applier()),
        }
    }

    /// Quarantines of this host whose edits no restore has brought back completely.
    pub(super) fn unrestored_quarantines(&self) -> Result<UnrestoredQuarantines> {
        let store = self.vfs.store();
        let quarantine = UnpublishedArea::Quarantine;
        if !store.edits()?.unpublished().contains(&quarantine) {
            return Ok(UnrestoredQuarantines::default());
        }
        let restored = read_restored(store.get_meta(RESTORED)?);
        let mut names = local_names(&self.vfs)?;
        names.retain(|name| !restored.contains(name));
        Ok(UnrestoredQuarantines::of(names))
    }

    /// Fail unless the grant permits files in `workspace`, and this host still holds it.
    fn check_held(&self, workspace: &WorkspaceName) -> Result<()> {
        self.check_permitted(workspace)?;
        if self.active_lease(workspace)?.is_superseded {
            return Err(SpaceError::Conflict {
                reason: format!("another host has taken workspace '{workspace}'"),
            });
        }
        Ok(())
    }

    /// Fail unless this host may delete the quarantine `id`.
    ///
    /// Its own belongs to the workspace. That of another host is all that is left of its edits if
    /// the host is gone, so only those may decide who may also collect garbage.
    fn check_may_delete(&self, id: &QuarantineId) -> Result<()> {
        if id.host != self.host_endpoint {
            if self.grant.allows_shared_write() {
                return Ok(());
            }
            return Err(SpaceError::Unauthorized {
                reason: "the quarantine of another host can only be deleted with a grant for the \
                         whole Space"
                    .into(),
            });
        }
        self.check_permitted(&id.name.workspace)?;
        let active = self.leases.get(&id.name.workspace);
        if active.is_some_and(|active| active.held.lease().epoch == id.name.epoch) {
            // The record is stored, and the edits are still in the workspace.
            return Err(SpaceError::Conflict {
                reason: format!("the edits of quarantine {id} are still being stored"),
            });
        }
        Ok(())
    }
}

impl SpaceDaemon {
    /// List quarantines of every host, those after `after`, as many as fit into one answer.
    pub(super) async fn handle_list_quarantines(
        &self,
        name: Option<&QuarantineName>,
        after: Option<&QuarantineId>,
    ) -> Result<SpaceIpcResponse> {
        let (keys, stop) = self.flushes.keys().await;
        let listed = async {
            let job = self.lock_attached().await?.quarantine_job(self, &keys);
            let records = read_records(job.store.as_ref(), &job.authority()).await?;
            let page = self.quarantine_page(&job, &records, name, after).await?;
            Ok::<_, SpaceError>((page, records))
        };
        let (page, records) = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(super::stopped("the listing")),
            listed = listed => listed?,
        };
        let is_last = !page.more;
        Ok(SpaceIpcResponse::Quarantines {
            quarantines: page.quarantines,
            more: page.more,
            refused: records.refused.into_iter().filter(|_| is_last).collect(),
            refused_count: if is_last { records.refused_count } else { 0 },
        })
    }

    async fn quarantine_page(
        &self,
        job: &Job,
        records: &Records,
        name: Option<&QuarantineName>,
        after: Option<&QuarantineId>,
    ) -> Result<QuarantinePage> {
        let local = beside_tasks(|| job.local_trees())?;
        let ids: BTreeSet<&QuarantineId> = records.accepted.keys().chain(&local).collect();
        let after = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut page = QuarantinePage::default();
        for id in ids.range::<&QuarantineId, _>((after.as_ref(), Bound::Unbounded)) {
            if name.is_some_and(|name| id.name != *name) {
                continue;
            }
            let record = records.accepted.get(id);
            let info = self.quarantine_info(job, id, record, local.contains(id));
            if !page.push(info.await?) {
                break;
            }
        }
        Ok(page)
    }

    async fn quarantine_info(
        &self,
        job: &Job,
        id: &QuarantineId,
        record: Option<&Accepted<QuarantineRecord>>,
        is_local: bool,
    ) -> Result<QuarantineInfo> {
        let stored = record.map(|record| StoredQuarantine {
            snapshot: record.record().orphaned_snapshot,
            winning_epoch: record.record().winning_epoch,
            created_at: record.record().created_at,
        });
        let mut info = QuarantineInfo {
            id: id.clone(),
            is_own: job.is_own(id),
            is_local,
            stored,
            files: None,
            bytes: None,
            edited: None,
            has_contribution: false,
            content: QuarantineContent::Unknown,
            problem: None,
        };
        let Some(record) = record else {
            assert!(is_local);
            let (files, bytes) = beside_tasks(|| local_size(&job.vfs, &id.name))?;
            info.files = Some(files);
            info.bytes = Some(bytes);
            info.problem = Some("the bucket has no record of it".into());
            return Ok(info);
        };
        let examined = match job.tree(record).await {
            Ok(tree) => self.examine(&mut info, &tree).await,
            Err(error) => Err(error),
        };
        if let Err(error) = examined {
            if is_gone(&error) {
                info.content = QuarantineContent::Incomplete;
            }
            info.problem = Some(short_reason(&error.to_string()));
        }
        Ok(info)
    }

    /// Say what a quarantine consists of, and whether the bucket has it.
    async fn examine(&self, info: &mut QuarantineInfo, tree: &QuarantinedTree) -> Result<()> {
        info.files = Some(tree.files.len() as u64);
        info.bytes = Some(tree.files.values().map(|file| file.size).sum());
        let edits = tree.edits();
        if tree.base.is_some() {
            info.edited = Some((edits.changed.len() + edits.deleted.len()) as u64);
        } else {
            info.problem = Some("the snapshot from which its edits were made is gone".into());
        }
        info.has_contribution = tree.bundle.header.linked_tree.is_some();
        let missing = self.hydrator.missing_in_store(&tree.chunks(None)).await?;
        info.content = if missing.is_empty() {
            QuarantineContent::Complete
        } else if tree.base.is_some() && missing.is_disjoint(&tree.chunks(Some(&edits.changed))) {
            QuarantineContent::Edits
        } else {
            QuarantineContent::Incomplete
        };
        Ok(())
    }

    /// Bring the edits of a quarantine back to a workspace that this host holds, and store that.
    ///
    /// The workspace is flushed before, so that it is known which of its files still have the
    /// content of a snapshot, and after. The quarantine stays.
    pub(super) async fn handle_restore_quarantine(
        &self,
        request: &RestoreRequest,
    ) -> Result<SpaceIpcResponse> {
        self.check_not_copied("restoring a quarantine").await?;
        let workspace = &request.workspace;
        let running = self.restores.begin(&request.id, workspace);
        let mount = {
            let mut attached = self.lock_attached().await?;
            self.prepare_write(&mut attached).await?;
            attached.check_held(workspace)?;
            attached.mount()
        };
        let asked = Asked::Restore(workspace);
        self.write_back_for(mount.as_ref(), asked).await?;
        self.flush_workspace(workspace).await?;

        let (keys, stop) = self.flushes.keys().await;
        let restored = tokio::select! {
            biased;
            () = stop.cancelled() => Err(super::stopped("the restore")),
            restored = self.restore_files(request, mount, &keys, &running) => restored,
        };
        drop(keys);
        let (job, tree, mut report, turn) = restored?;
        if request.dry_run {
            report.commits = shown_commits(&request.id, &tree);
        } else {
            running.progress().begin_storing();
            if let Some(mut turn) = turn.filter(|_| !report.changes_nothing()) {
                let flushed = self.flush_by_turn(&mut turn.progress, workspace);
                match Box::pin(flushed).await {
                    Ok(snapshot) => report.snapshot = Some(snapshot),
                    Err(error @ SpaceError::LeaseFenced { .. }) => return Err(error),
                    Err(error) => report.not_stored = Some(short_reason(&error.to_string())),
                }
            }
            report.commits = self.show_commits(&request.id, &job, &tree).await;
            if job.is_own(&request.id) && report.is_complete() {
                let noted = beside_tasks(|| note_restored(&job.vfs, &request.id.name));
                if let Err(error) = noted {
                    warn!(%error, "a restored quarantine goes on being named as if it were not");
                }
            }
            info!(quarantine = %request.id, %workspace, "restored a quarantine");
        }
        Ok(SpaceIpcResponse::QuarantineRestored {
            report: Box::new(report),
        })
    }

    /// Give the files their names, unless this is a dry run. Whoever stores them then has the turn
    /// of the workspace already.
    async fn restore_files(
        &self,
        request: &RestoreRequest,
        mount: Option<Mount>,
        keys: &HasKeys,
        running: &Running<'_>,
    ) -> Result<(Job, QuarantinedTree, RestoreReport, Option<FlushTurn>)> {
        let job = {
            let attached = self.lock_attached().await?;
            attached.check_held(&request.workspace)?;
            attached.quarantine_job(self, keys)
        };
        let record = job.expected_record(&request.id, &request.snapshot).await;
        if !job.is_own(&request.id) {
            let root = &job.subkeys.root_public_key;
            self.format.check(job.store.as_ref(), root).await?;
        }
        let tree = job.tree(&record?).await?;
        let edits = tree.edits();
        let restore = Restore {
            vfs: &job.vfs,
            workspace: &request.workspace,
            host: &request.id.host,
            files: &tree.files,
            base: tree.base.as_ref(),
            edits: &edits,
            tree_here: job.is_own(&request.id).then(|| tree_path(&request.id.name)),
            progress: running.progress(),
        };
        if request.dry_run {
            let missing = self.missing_files(&job, &tree, &restore).await?;
            let report = beside_tasks(|| restore.preview(&missing))?;
            return Ok((job, tree, report, None));
        }
        let mut contents = Contents::default();
        let done = self.write_files(&restore, &mut contents, mount.as_ref());
        let done = done.await;
        // What is left has no name, so nobody sees it. It goes at the latest with the next start.
        if let Err(error) = beside_tasks(|| restore.discard(contents)) {
            warn!(%error, "files that were not restored take space until the next start");
        }
        let (report, turn) = done?;
        Ok((job, tree, report, Some(turn)))
    }

    /// Edited files whose content is neither on this host nor in the bucket.
    async fn missing_files(
        &self,
        job: &Job,
        tree: &QuarantinedTree,
        restore: &Restore<'_>,
    ) -> Result<BTreeSet<String>> {
        let paths = &restore.edits.changed;
        let wanted = tree.chunks(Some(paths));
        let mut missing = self.hydrator.missing_in_store(&wanted).await?;
        beside_tasks(|| {
            missing.retain(|digest| !job.vfs.store().has_cached_chunk(digest));
        });
        let is_missing = |path: &&String| {
            let file = tree.files.get(*path);
            file.is_some_and(|file| file.chunks().iter().any(|chunk| missing.contains(chunk)))
        };
        let lost = paths.iter().filter(is_missing).cloned().collect();
        beside_tasks(|| restore.not_here(lost, &missing))
    }

    /// Bring the content here, and then give all files their names. That can take long, so other
    /// flushes of the workspace go on meanwhile, and only the names need its turn.
    async fn write_files(
        &self,
        restore: &Restore<'_>,
        contents: &mut Contents,
        mount: Option<&Mount>,
    ) -> Result<(RestoreReport, FlushTurn)> {
        for _ in 0..RESTORE_ATTEMPTS_MAX {
            restore.fetch_missing(contents).await?;
            crash_point();
            let turn = self.flushes.turn(restore.workspace).await;
            let asked = Asked::Restore(restore.workspace);
            self.write_back_for(mount, asked).await?;
            self.lock_attached().await?.check_held(restore.workspace)?;
            let Some(mut report) = beside_tasks(|| restore.apply(contents))? else {
                continue;
            };
            crash_point();
            // A program can have written to a file just before that was replaced. If the kernel
            // does not send it now, a later flush finds it.
            if let Err(error) = self.write_back(mount).await {
                warn!(%error, "the last writes to replaced files may still have to come");
            }
            beside_tasks(|| restore.settle(contents, &mut report))?;
            crash_point();
            restore.vfs.store().synced().await?;
            crash_point();
            return Ok((report, turn));
        }
        Err(SpaceError::Conflict {
            reason: "programs go on changing the files that are to be restored; try again".into(),
        })
    }

    /// Show the commits, branches and artifacts of a quarantine beside those of workspaces of
    /// other hosts. Its files are restored whether or not that works.
    async fn show_commits(
        &self,
        id: &QuarantineId,
        job: &Job,
        tree: &QuarantinedTree,
    ) -> Option<ShownCommits> {
        let mut commits = shown_commits(id, tree)?;
        let (keys, stop) = self.flushes.keys().await;
        let shown = tokio::select! {
            biased;
            () = stop.cancelled() => Err(super::stopped("showing its commits")),
            shown = Box::pin(show_contribution(id, job, tree)) => shown,
        };
        drop(keys);
        commits.problem = shown.unwrap_or_else(|error| Some(error.to_string()));
        if let Some(problem) = &commits.problem {
            warn!(quarantine = %id, problem, "the commits of a quarantine are not all shown");
        }
        commits.problem = commits.problem.as_deref().map(short_reason);
        Some(commits)
    }

    /// Fail unless a deletion of `id` takes nothing but files away, as far as this host can tell.
    async fn check_commits(&self, id: &QuarantineId, snapshot: &Blake3Digest) -> Result<()> {
        let (keys, stop) = self.flushes.keys().await;
        let checked = async {
            let job = {
                let mut attached = self.lock_attached().await?;
                self.prepare_write(&mut attached).await?;
                attached.check_may_delete(id)?;
                attached.quarantine_job(self, &keys)
            };
            // Without a record, an earlier attempt has got this far.
            let Some(record) = job.record(id).await? else {
                return Ok(());
            };
            check_snapshot(id, &record, snapshot)?;
            let tree = job.tree(&record).await;
            check_commits_are_kept(id, &job, tree).await
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(super::stopped("the deletion")),
            checked = Box::pin(checked) => checked,
        }
    }

    /// Delete one quarantine: its record first, and then its tree on this host.
    ///
    /// The record goes only if it names `snapshot`, which the user was told of. A crash in between
    /// leaves the tree, and the same request then deletes that.
    pub(super) async fn handle_delete_quarantine(
        &self,
        id: &QuarantineId,
        snapshot: Option<Blake3Digest>,
        discard_commits: bool,
    ) -> Result<SpaceIpcResponse> {
        if let Some(snapshot) = snapshot.filter(|_| !discard_commits) {
            self.check_commits(id, &snapshot).await?;
        }
        // Nothing is put into quarantine for this workspace meanwhile.
        let _turn = self.flushes.turn(&id.name.workspace).await;
        self.clear_quarantined(id).await?;
        let (keys, stop) = self.flushes.keys().await;
        let deleted = async {
            let job = {
                let mut attached = self.lock_attached().await?;
                self.prepare_write(&mut attached).await?;
                attached.check_may_delete(id)?;
                attached.quarantine_job(self, &keys)
            };
            let had_record = delete_record(&job, id, snapshot).await?;
            crash_point();
            let had_tree = delete_tree(&job, id).await?;
            if !had_record && !had_tree {
                return Err(SpaceError::NotFound {
                    key: format!("quarantine {id}"),
                });
            }
            job.vfs.store().synced().await
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => return Err(super::stopped("the deletion")),
            deleted = deleted => deleted?,
        }
        crash_point();
        info!(quarantine = %id, "deleted a quarantine");
        Ok(SpaceIpcResponse::Ok)
    }
}

impl SpaceDaemon {
    /// Delete the files that a local copy has of the quarantine `id`. Only its tree in the store
    /// says which of them are stored. Those that are not are kept.
    async fn clear_quarantined(&self, id: &QuarantineId) -> Result<()> {
        let is_shown = {
            let attached = self.lock_attached().await?;
            attached.check_may_delete(id)?;
            let tree = DiskTree::Workspace(id.name.workspace.clone());
            let shown = attached.vfs.quarantined_at(&tree)?;
            let is_own = id.host == attached.host_endpoint;
            is_own && shown.is_some_and(|at| at == format!("{QUARANTINE_PATH}/{}", id.name))
        };
        if is_shown {
            self.clear_of_copy(&id.name.workspace).await?;
        }
        Ok(())
    }
}

/// Delete the record of a quarantine if it names `snapshot`. Returns whether there was one.
async fn delete_record(
    job: &Job,
    id: &QuarantineId,
    snapshot: Option<Blake3Digest>,
) -> Result<bool> {
    let Some(record) = job.record(id).await? else {
        return Ok(false);
    };
    let snapshot = snapshot.ok_or_else(|| SpaceError::Conflict {
        reason: format!("the bucket has a record of quarantine {id}, which was not listed"),
    })?;
    check_snapshot(id, &record, &snapshot)?;
    let key = key_of(&job.subkeys.domain_keys, id);
    job.store.delete(&key).await?;
    Ok(true)
}

/// Delete what this host has of a quarantine: its tree, if the edits were made here, and what a
/// restore has shown of its commits. Returns whether there was something.
async fn delete_tree(job: &Job, id: &QuarantineId) -> Result<bool> {
    let name = id.name.to_string();
    let is_own = job.is_own(id);
    for _ in 0..QUARANTINE_REFS_ATTEMPTS_MAX {
        let mut had_any = false;
        let removed = beside_tasks(|| {
            job.vfs.remove_shared(|change| {
                had_any = is_shown(change, &name)?;
                if had_any && !hide(change, &name)? {
                    return Ok(None);
                }
                had_any |= is_own && change.remove_quarantine(&name)?;
                Ok(Some(()))
            })
        })?;
        if removed.is_some() {
            return Ok(had_any);
        }
        tokio::time::sleep(QUARANTINE_REFS_PAUSE).await;
    }
    Err(SpaceError::Conflict {
        reason: format!(
            "a Git command has locked the refs in repo/, so quarantine {id} is still on this host; \
             repeat the command"
        ),
    })
}

/// Where the tree of a quarantine of this host is in the Space.
fn tree_path(name: &QuarantineName) -> String {
    format!("{QUARANTINE_PATH}/{name}")
}

/// Number of files in the tree of a quarantine, and their size.
fn local_size(vfs: &SpaceVfs, name: &QuarantineName) -> Result<(u64, u64)> {
    let (mut files, mut bytes) = (0, 0);
    let count = |change: &mut SharedChange<'_>| {
        for path in change.files(&tree_path(name))? {
            files += 1;
            bytes += change.inode(&path)?.map_or(0, |inode| inode.size);
        }
        Ok(None::<()>)
    };
    vfs.change_shared(count)?;
    Ok((files, bytes))
}

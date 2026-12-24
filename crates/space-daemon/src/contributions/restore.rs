//! Makes the contribution of a workspace that this host holds now its own.
//!
//! The former holder has stopped, so this host is the only one that has the workspace's branches,
//! index and operations from now on. Until all of this is done, flushes keep the contribution as
//! it was.

use super::{
    applied_name,
    apply::{change_refs, is_locked, locked, Applier, Large, GIT_DIR},
    bases_name, Copies, Unrestored,
};
use crate::snapshot_sync::{stage_file, stage_tree};
use space_core::{
    merkle::SnapshotBundle,
    model::{UnpublishedArea, WorkspaceName},
    shared::{
        contributed_branches, encode_branches, read_refs, take_over, Ancestry, AncestryQuestion,
        Branches, HeldRefs, LinkedFiles, Oid, RefFiles, RefName, RefValue, TakeOverInput,
        LINKED_REPO, MANAGED_REMOTE,
    },
    slices::CONTRIBUTED_ARTIFACTS,
    vcs::{canonical_worktree_backpointer, CANONICAL_WORKTREE_COMMONDIR, JJ_GIT_TARGET_POINTER},
    Result, SpaceError,
};
use space_nfs::{storage::EditMark, EncryptedLocalStore, SharedChange, Staged};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

const FILE_MODE: u32 = 0o644;
const JJ_REPO: &str = "repo/.jj/repo";
const JJ_HEADS: &str = "repo/.jj/repo/op_heads/heads";
/// Rounds of asking Git about the commits of branches. Only somebody who moves branches all the
/// time makes more than a few necessary.
const ROUNDS_MAX: usize = 16;

/// Everything that a change needs, so that it can be repeated.
struct Plan {
    workspace: WorkspaceName,
    /// Ends the names of copies.
    author: String,
    head: Option<Oid>,
    branches: Branches,
    bases: Branches,
    /// Other workspaces of this host.
    held: BTreeSet<WorkspaceName>,
    /// The `HEAD` of the worktree.
    checked_out: Option<RefValue>,
    /// Whether the workspace is one of `jj`, whose `head` is no commit of a branch.
    is_jj: bool,
}

/// Result of one attempt.
enum Step {
    Done,
    /// Git has to answer these first.
    Ask(BTreeSet<AncestryQuestion>),
    Locked,
}

impl Applier {
    /// Take over what `bundle`, the snapshot of `workspace`, contributes. `held` are the
    /// workspaces of this host. One transaction does all of it but the operations of `jj`. Returns
    /// what else the user has to know.
    pub async fn restore(
        &self,
        workspace: &WorkspaceName,
        held: BTreeSet<WorkspaceName>,
        bundle: &Arc<SnapshotBundle>,
        linked: &LinkedFiles<'_>,
    ) -> Result<Option<String>> {
        // From here on this host is the one that has to have all of it.
        self.held_packs.forget(linked);
        let offered = self.install(bundle, linked, Large::Fetch).await?;
        let mut problem = offered.problem;
        let branches = offered.branches.unwrap_or_default();
        let (branches, incomplete) = self.complete(branches).await?;
        if let Some(first) = incomplete.first() {
            problem.get_or_insert_with(|| format!("commits of '{first}' are missing"));
        }
        let aside = self.restore_operations(workspace, bundle, linked).await?;
        let bases = self.vfs().store().get_meta(&bases_name(workspace))?;
        let bases = contributed_branches(&read_refs(bases.as_deref(), [])?).branches;
        let plan = Arc::new(Plan {
            workspace: workspace.clone(),
            author: bundle.header.author_endpoint.short_hex(),
            head: linked.head,
            branches,
            bases,
            held,
            checked_out: worktree_head(bundle, linked)?,
            is_jj: !linked.operation_heads.is_empty(),
        });
        let mut ancestry = Ancestry::default();
        for _ in 0..ROUNDS_MAX {
            let (bundle, plan) = (Arc::clone(bundle), Arc::clone(&plan));
            let known = ancestry.clone();
            let step = self.blocking(move |vfs| {
                let mut step = Step::Locked;
                vfs.change_shared(|change| {
                    step = change_all(change, vfs.store(), &plan, &bundle, &known)?;
                    Ok(matches!(step, Step::Done).then_some(()))
                })?;
                Ok(step)
            });
            match step.await? {
                Step::Done => return Ok(problem.or(aside)),
                Step::Locked => return Err(locked()),
                Step::Ask(questions) => {
                    for question in questions {
                        let AncestryQuestion {
                            ancestor,
                            descendant,
                        } = question;
                        let answer = self.tools.is_ancestor(&ancestor, &descendant).await?;
                        ancestry.insert(question, answer.unwrap_or(false));
                    }
                }
            }
        }
        Err(SpaceError::Conflict {
            reason: "the branches of this host change all the time".into(),
        })
    }

    /// Take over the operations of `jj`. If this host has others that they do not contain, its own
    /// stay, and the reason is returned: `jj` cannot be relied on to merge them.
    async fn restore_operations(
        &self,
        workspace: &WorkspaceName,
        bundle: &Arc<SnapshotBundle>,
        linked: &LinkedFiles<'_>,
    ) -> Result<Option<String>> {
        if linked.operation_heads.is_empty() {
            return Ok(None);
        }
        let mut files = BTreeMap::new();
        for (path, entry) in &linked.operations {
            files.insert(format!("{LINKED_REPO}/{path}"), stage_file(bundle, entry)?);
        }
        let foreign = linked.operation_heads.clone();
        let added = self.blocking(move |vfs| {
            vfs.change_shared(|change| add_operations(change, files, &foreign).map(Some))
        });
        let Some(Some(local)) = added.await? else {
            return Ok(None);
        };
        let foreign = &linked.operation_heads;
        if foreign.is_subset(&local) {
            return Ok(None);
        }
        let is_newer = self.are_contained(workspace, &local, foreign).await;
        if matches!(is_newer, Ok(false)) {
            let is_older = self.are_contained(workspace, foreign, &local).await;
            if matches!(is_older, Ok(true)) {
                return Ok(None);
            }
        }
        if !matches!(is_newer, Ok(true)) {
            let why = is_newer
                .err()
                .map_or_else(String::new, |err| format!(": {err}"));
            return Ok(Some(format!(
                "the jj operations of '{workspace}' from its last host are not used, because this \
                 host has others{why}; start a new jj workspace from 'space/{workspace}/head' or \
                 the branches"
            )));
        }
        let foreign = foreign.clone();
        let replaced = self.blocking(move |vfs| {
            vfs.change_shared(|change| {
                if operation_heads(change)? != local {
                    return Ok(None);
                }
                for head in local.difference(&foreign) {
                    change.remove(&format!("{JJ_HEADS}/{head}"))?;
                }
                for head in foreign.difference(&local) {
                    let file = Staged::local(FILE_MODE, Vec::new());
                    change.put(&format!("{JJ_HEADS}/{head}"), file)?;
                }
                Ok(Some(()))
            })
        });
        match replaced.await? {
            Some(()) => Ok(None),
            None => Err(SpaceError::Conflict {
                reason: "jj has changed the repository meanwhile".into(),
            }),
        }
    }

    /// Whether each of `older` is one of `newer` or was made before one of them.
    async fn are_contained(
        &self,
        workspace: &WorkspaceName,
        older: &BTreeSet<String>,
        newer: &BTreeSet<String>,
    ) -> Result<bool> {
        for operation in older {
            let mut is_contained = false;
            for head in newer {
                is_contained |= self.tools.jj_contains(workspace, head, operation).await?;
            }
            if !is_contained {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn operation_heads(change: &SharedChange<'_>) -> Result<BTreeSet<String>> {
    let files = change.files(JJ_HEADS)?;
    let names = files
        .iter()
        .filter_map(|path| path.rsplit_once('/').map(|(_, name)| name));
    // Beside them is the lock of `jj`.
    let is_head = |name: &&str| name.bytes().all(|byte| byte.is_ascii_hexdigit());
    Ok(names.filter(is_head).map(str::to_owned).collect())
}

/// Add the files of operations, of which nothing sees any without a head. Returns the heads of
/// this host, or `None` if it had no repository of `jj` and has the `foreign` one now.
fn add_operations(
    change: &mut SharedChange<'_>,
    files: BTreeMap<String, Staged>,
    foreign: &BTreeSet<String>,
) -> Result<Option<BTreeSet<String>>> {
    // Its directories are always there.
    let is_new = !change.exists(&format!("{JJ_REPO}/store/type"))?;
    for (path, file) in files {
        if !change.exists(&path)? {
            change.put(&path, file)?;
        }
    }
    if !is_new {
        return operation_heads(change).map(Some);
    }
    let target = Staged::local(FILE_MODE, JJ_GIT_TARGET_POINTER.as_bytes().to_vec());
    change.put(&format!("{JJ_REPO}/store/git_target"), target)?;
    for head in foreign {
        let file = Staged::local(FILE_MODE, Vec::new());
        change.put(&format!("{JJ_HEADS}/{head}"), file)?;
    }
    Ok(None)
}

/// The `HEAD` in the worktree of a contribution.
fn worktree_head(bundle: &SnapshotBundle, linked: &LinkedFiles<'_>) -> Result<Option<RefValue>> {
    let Some(root) = &linked.worktree else {
        return Ok(None);
    };
    let entries = bundle.directories.get(root).into_iter().flatten();
    let head = entries.into_iter().find(|entry| entry.name == "HEAD");
    let content = head.map(super::apply::inline_content).transpose()?;
    Ok(content.and_then(|content| RefValue::from_file(&content)))
}

/// The refs of this host.
fn local_refs(change: &SharedChange<'_>) -> Result<RefFiles> {
    let packed = change.read(&format!("{GIT_DIR}/packed-refs"))?;
    let mut paths = change.files(&format!("{GIT_DIR}/refs"))?;
    paths.push(format!("{GIT_DIR}/HEAD"));
    let mut loose = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path.strip_prefix(&format!("{GIT_DIR}/"));
        let name = name.unwrap_or(&path).to_owned();
        if !name.starts_with(MANAGED_REMOTE) {
            loose.extend(change.read(&path)?.map(|content| (name, content)));
        }
    }
    let loose = loose.iter();
    let loose = loose.map(|(name, content)| (name.as_str(), content.as_slice()));
    read_refs(packed.as_deref(), loose)
}

/// Branches that are in use in the other workspaces of this host.
fn held_refs(change: &SharedChange<'_>, plan: &Plan) -> Result<HeldRefs> {
    let mut held = HeldRefs::default();
    let others = plan.held.iter().filter(|other| **other != plan.workspace);
    for other in others {
        for file in HeldRefs::FILES {
            let path = format!("{GIT_DIR}/worktrees/{other}/{file}");
            if let Some(content) = change.read(&path)? {
                held.read(file, &content);
            }
        }
    }
    // The repository itself has no files that are checked out, so its `HEAD` holds nothing.
    Ok(held)
}

/// Whether Git is changing one of `files`.
fn has_lock(files: &[String]) -> bool {
    let mut extensions = files.iter().map(|path| Path::new(path).extension());
    extensions.any(|extension| extension.is_some_and(|extension| extension == "lock"))
}

fn change_all(
    change: &mut SharedChange<'_>,
    store: &EncryptedLocalStore,
    plan: &Plan,
    bundle: &SnapshotBundle,
    ancestry: &Ancestry,
) -> Result<Step> {
    let linked = bundle.linked_files()?;
    let workspace = &plan.workspace;
    let refs = local_refs(change)?;
    let local = contributed_branches(&refs).branches;
    let others = refs.refs.keys().filter(|name| !local.contains_key(*name));
    let blocked = others.chain(&refs.skipped).cloned().collect();
    let taken = take_over(TakeOverInput {
        author_short: &plan.author,
        bases: &plan.bases,
        local: &local,
        blocked: &blocked,
        contributed: &plan.branches,
        held: &held_refs(change, plan)?,
        ancestry,
    });
    if !taken.open.is_empty() {
        return Ok(Step::Ask(taken.open));
    }
    let worktree = format!("{GIT_DIR}/worktrees/{workspace}");
    if has_lock(&change.files(&worktree)?)
        || is_locked(change, taken.changes.keys().map(RefName::as_str))?
    {
        return Ok(Step::Locked);
    }
    if !taken.changes.is_empty() {
        change_refs(change, &taken.changes)?;
    }
    if let Some(root) = &linked.worktree {
        change.put(&worktree, stage_tree(bundle, root)?)?;
        let branch = |name: &RefName| match taken.changes.get(name) {
            Some(changed) => *changed,
            None => local.get(name).copied(),
        };
        put_pointers(change, plan, &worktree, branch)?;
    }
    let conflicts = match &linked.artifacts {
        Some(root) => take_artifacts(change, bundle, root, &plan.author)?,
        None => BTreeMap::new(),
    };
    let copies = Copies {
        refs: taken.diverged.values().map(ToString::to_string).collect(),
        paths: conflicts.into_values().collect(),
    };
    Copies::add(change, store, copies)?;
    // It is no longer the contribution of another host.
    change.remove(&format!("{GIT_DIR}/{MANAGED_REMOTE}/{workspace}"))?;
    super::apply::unpack_refs(change, |name| {
        let below = name.strip_prefix(&format!("{MANAGED_REMOTE}/{workspace}"));
        below.is_some_and(|rest| rest.starts_with('/'))
    })?;
    change.remove(&format!("{CONTRIBUTED_ARTIFACTS}/{workspace}"))?;
    change.put_meta(&applied_name(workspace), b"")?;
    change.put_meta(&Unrestored::name(workspace), b"")?;
    let bases = encode_branches(&plan.branches)?;
    change.put_meta(&bases_name(workspace), bases.as_bytes())?;
    if bundle.header.linked_tree.is_some() {
        change.mark(&[
            EditMark::Area(UnpublishedArea::Repo),
            EditMark::Area(UnpublishedArea::Artifacts),
        ])?;
        // Its last snapshot is outdated, but has everything if another host takes it again.
        change.mark_behind(workspace)?;
    }
    Ok(Step::Done)
}

/// Write what each host writes itself into the worktree, and detach `HEAD` if its branch is not
/// at the commit that index and files are from.
fn put_pointers(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    worktree: &str,
    branch: impl Fn(&RefName) -> Option<Oid>,
) -> Result<()> {
    let file = |content: &str| Staged::local(FILE_MODE, content.as_bytes().to_vec());
    let back = canonical_worktree_backpointer(&plan.workspace);
    change.put(&format!("{worktree}/gitdir"), file(&back))?;
    let common = file(CANONICAL_WORKTREE_COMMONDIR);
    change.put(&format!("{worktree}/commondir"), common)?;
    if let Some(RefValue::Symbolic(name)) = &plan.checked_out {
        let head = plan.head.filter(|_| !plan.is_jj);
        let expected = plan.branches.get(name).copied().or(head);
        if let Some(oid) = expected.filter(|oid| branch(name) != Some(*oid)) {
            change.put(&format!("{worktree}/HEAD"), file(&format!("{oid}\n")))?;
        }
    }
    Ok(())
}

/// Put the artifacts below `root` into `artifacts/`. Where this host has another version, the
/// contributed one gets a name that says so.
fn take_artifacts(
    change: &mut SharedChange<'_>,
    bundle: &SnapshotBundle,
    root: &space_core::model::Blake3Digest,
    author: &str,
) -> Result<BTreeMap<String, String>> {
    let mut conflicts = BTreeMap::new();
    for (path, entry) in bundle.files_below(root)? {
        let path = format!("artifacts/{path}");
        let is_same = |change: &SharedChange<'_>, path: &str| {
            let stored = change.stored_as(path)?;
            Ok::<_, SpaceError>(stored.as_ref() == Some(&entry.payload))
        };
        let mut place = path.clone();
        let mut number = 1;
        // There are more numbers than files.
        while change.exists(&place)? && !is_same(change, &place)? {
            place = match number {
                1 => format!("{path}.conflict-{author}"),
                _ => format!("{path}.conflict-{author}-{number}"),
            };
            number += 1;
        }
        if !change.exists(&place)? {
            change.put(&place, stage_file(bundle, entry)?)?;
        }
        // This host has to contribute it from now on.
        change.publish_artifact(&place)?;
        if place != path {
            conflicts.insert(path, place);
        }
    }
    Ok(conflicts)
}

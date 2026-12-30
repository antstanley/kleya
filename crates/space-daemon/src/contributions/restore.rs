//! Makes the contribution of a workspace that this host holds now its own, or carries it on if
//! this host publishes in the shared slices.
//!
//! The former holder has stopped, so this host is the only one that has the workspace's branches,
//! index and operations from now on. Until all of this is done, flushes keep the contribution as
//! it was.
//!
//! The heads among the operations come last, with the refs in one transaction or after them: at its
//! next command, `jj` takes a ref that an operation names and Git does not have for deleted.

use super::{
    applied_name,
    apply::{
        change_refs, is_locked, locked, missing_commits, pack_refs, show_refs, unpack_own_refs,
        Applier, Large, Offered, Shown, GIT_DIR,
    },
    bases_name,
    carried::{carried_name, is_carried, last_refs, Carried},
    excludes::link_exclude,
    tools::{Before, RefEdit},
    trial::Trial,
    without_room, without_room_name, Copies, Unrestored,
};
use crate::{
    limits::{ANCESTRY_QUESTIONS_AT_ONCE, CONTRIBUTION_TOOL_TIMEOUT, JJ_HEADS_MAX},
    local_copy::keeper::LocalCopy,
    publication::CoordRefs,
    snapshot_sync::{stage_file, stage_files},
};
use space_core::{
    crypto::SnapshotRoots,
    merkle::SnapshotBundle,
    model::{Blake3Digest, InodePayload, UnpublishedArea, WorkspaceName},
    shared::{
        classify_repo_path, conflict_copy, contributed_branches, encode_branches, is_managed,
        read_refs, resolve, shown_refs, take_over, take_passed_on, Ancestry, AncestryQuestion,
        Branches, Folding, HeldRefs, LinkedFiles, Oid, PassedOn, PassedOnInput, Placed, RefFiles,
        RefName, RefValue, RepoPath, TakeOver, TakeOverInput, WithoutRoom, CONTRIBUTED_REFS,
        LINKED_REPO,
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
use tokio::task::JoinSet;
use tracing::info;

const FILE_MODE: u32 = 0o644;
const JJ_REPO: &str = "repo/.jj/repo";
const JJ_HEADS: &str = "repo/.jj/repo/op_heads/heads";
/// Rounds of asking Git about the commits of branches. Only somebody who moves branches all the
/// time makes more than a few necessary.
const ROUNDS_MAX: usize = 16;

/// A workspace whose contribution this host takes over.
#[derive(Debug, Clone)]
pub struct Takeover<'a> {
    /// The workspace.
    pub workspace: &'a WorkspaceName,
    /// The other workspaces of this host.
    pub others: BTreeSet<WorkspaceName>,
    /// Whether its branches, operations and artifacts become those of this host. A host that
    /// publishes what it has in the shared slices only carries them on.
    pub becomes_own: bool,
    /// Whether the files of the worktree are taken as well. They may already be this host's own.
    pub has_worktree: bool,
}

/// What becomes of a contribution here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// It becomes this host's own.
    Own,
    /// It stays that of the workspace, and all hosts share what it has.
    Shown,
    /// It stays that of the workspace, whose next holder needs what this one does not take.
    Carried,
}

/// Everything that a change needs, so that it can be repeated.
struct Plan {
    workspace: WorkspaceName,
    fate: Fate,
    has_worktree: bool,
    /// Ends the names of copies.
    author: String,
    offered: CompleteRefs,
    /// Branches, tags and remote-tracking refs that this host had with the workspace last.
    bases: Branches,
    /// Those that came with the workspace before, and that the disk had no room for.
    without: WithoutRoom,
    /// Other workspaces of this host.
    held: BTreeSet<WorkspaceName>,
    /// The `HEAD` of the worktree.
    checked_out: Option<RefValue>,
    /// Whether the workspace is one of `jj`, whose `head` is no commit of a branch.
    is_jj: bool,
    /// Whether nothing else than a ref can lead to `head`: this host has neither a worktree that
    /// has it checked out nor the operations of `jj` that know it.
    needs_name: bool,
    /// The heads among the operations of `jj`, if they change.
    heads: Option<NewHeads>,
    /// What the objects of tags and remote-tracking refs lead to.
    peeled: BTreeMap<Oid, Oid>,
}

/// New heads among the operations of `jj`, whose files are here.
struct NewHeads {
    /// Those of this host when that was decided.
    local: BTreeSet<String>,
    /// The ones among them that the new ones contain.
    replaced: BTreeSet<String>,
    foreign: BTreeSet<String>,
}

/// The refs of a contribution whose commits are here.
#[derive(Default)]
struct CompleteRefs {
    /// Whether the contribution has a list of them. Without one, another workspace had them, and
    /// nothing is known about them.
    has_list: bool,
    head: Option<Oid>,
    branches: Branches,
    /// Marks of `jj` that keep commits.
    kept: Branches,
    /// Tags and remote-tracking refs.
    passed_on: Branches,
    /// Names of the others.
    missing: BTreeSet<RefName>,
}

/// What has become of the operations of `jj` in a contribution.
enum Operations {
    /// It has none.
    None,
    /// They are those of this host, once these heads are.
    Taken(Option<NewHeads>),
    /// They are not used, for this reason.
    Aside(String),
}

impl Operations {
    /// Whether nothing else than a ref can lead to the current commit of `linked`, the new heads,
    /// and why the operations are not used.
    fn split(self, linked: &LinkedFiles<'_>) -> (bool, Option<NewHeads>, Option<String>) {
        match self {
            Self::None => (linked.worktree.is_none(), None, None),
            Self::Taken(heads) => (false, heads, None),
            Self::Aside(reason) => (true, None, Some(reason)),
        }
    }
}

/// Result of one attempt.
enum Step {
    Done,
    /// Git has to answer these first.
    Ask(BTreeSet<AncestryQuestion>),
    /// These have to change on the disk first, in a repository that programs use. After a pass
    /// over it, the next attempt finds them done.
    Move(Moves),
    /// Git has locked a ref.
    Locked,
    /// `jj` has made another operation since the heads were decided.
    HeadsMoved,
}

/// What the attempts before have found out.
#[derive(Clone, Default)]
struct Known {
    ancestry: Ancestry,
    /// The branch that was made for a commit without a name.
    named: Option<RefName>,
    /// Whether the repository is one on a disk, and then whether programs can have a branch of it
    /// checked out there.
    has_worktrees: Option<bool>,
    /// What that disk ignores in the names of refs. The mount ignores nothing.
    folding: Folding,
}

/// Changes of branches in a repository that is on a disk.
struct Moves {
    edits: Vec<RefEdit>,
    named: Option<RefName>,
}

impl Moves {
    /// Whether no branch that is there changes. A worktree can have checked out one, but no tag
    /// and no remote-tracking ref.
    fn are_new(&self) -> bool {
        let mut branches = self
            .edits
            .iter()
            .filter(|edit| edit.name.branch().is_some());
        branches.all(|edit| edit.before == Before::Missing)
    }
}

impl Applier {
    /// Take over what `bundle`, the snapshot of a workspace, contributes. Objects and operations
    /// come first, which nothing leads to yet. One transaction does the rest, but the refs of a
    /// repository on a disk, which Git changes before it. Returns what else the user has to know.
    pub async fn restore(
        &self,
        takeover: Takeover<'_>,
        bundle: &Arc<SnapshotBundle>,
        linked: &LinkedFiles<'_>,
    ) -> Result<Shown> {
        // From here on this host is the one that has to have all of it.
        self.held_packs.forget(linked);
        let mut offered = self.install(bundle, linked, Large::Fetch).await?;
        let mut problem = offered.problem.take();
        let offered = self.complete_refs(offered).await?;
        let missing = offered.missing.first();
        let lacks_commits = problem.is_none() && missing.is_some();
        problem = problem.or_else(|| missing.map(missing_commits));
        let Takeover {
            workspace,
            others,
            becomes_own,
            has_worktree,
        } = takeover;
        let operations = if becomes_own {
            self.restore_operations(workspace, bundle, linked).await?
        } else {
            left_operations(workspace, linked)
        };
        let fate = if becomes_own {
            Fate::Own
        } else if Carried::read(bundle)?.is_needed(&offered.for_carrying()) {
            Fate::Carried
        } else {
            Fate::Shown
        };
        // Without a list, none was deleted.
        let bases = if offered.has_list {
            own_bases(self.vfs().store(), workspace)?
        } else {
            Branches::new()
        };
        let peeled = if becomes_own {
            let named = offered.passed_on.values().copied().collect();
            self.tools.peeled(&named).await?
        } else {
            BTreeMap::new()
        };
        let (needs_name, heads, aside) = operations.split(linked);
        let plan = Arc::new(Plan {
            workspace: workspace.clone(),
            fate,
            has_worktree,
            author: bundle.header.author_endpoint.short_hex(),
            offered,
            bases,
            without: without_room(self.vfs().store(), workspace)?,
            held: others,
            checked_out: worktree_head(bundle, linked)?,
            is_jj: !linked.operation_heads.is_empty(),
            needs_name,
            heads,
            peeled,
        });
        let changed = self.change_until_done(bundle, &plan).await;
        changed?;
        Ok(Shown {
            problem: problem.or(aside),
            lacks_commits,
            lacks_large: false,
        })
    }

    /// Leave out the refs of `offered` with commits that are missing.
    async fn complete_refs(&self, offered: Offered) -> Result<CompleteRefs> {
        let has_list = offered.branches.is_some();
        let offered_refs = offered.branches.unwrap_or_default();
        let others = offered_refs.for_next_holder();
        let mut branches = offered_refs.branches;
        let head = RefName::new("HEAD")?;
        branches.extend(offered.head.map(|oid| (head.clone(), oid)));
        // Git is asked only so often. Thousands of other refs must not use that up, because a
        // branch that is not decided counts as missing.
        let (mut branches, mut missing) = self.complete(branches).await?;
        let head = branches.remove(&head);
        let (others, more) = self.complete(others).await?;
        missing.extend(more);
        let (kept, passed_on) = others
            .into_iter()
            .partition(|(name, _)| offered_refs.kept.contains_key(name));
        Ok(CompleteRefs {
            has_list,
            head,
            branches,
            kept,
            passed_on,
            missing,
        })
    }

    /// Make the changes of `plan`, after Git has said about commits what they depend on.
    async fn change_until_done(
        &self,
        bundle: &Arc<SnapshotBundle>,
        plan: &Arc<Plan>,
    ) -> Result<()> {
        let mut known = Known::default();
        for _ in 0..ROUNDS_MAX {
            if let Some(copy) = &self.copy {
                read_branches(copy).await?;
                known.has_worktrees = Some(copy.has_worktrees().await?);
                known.folding = copy.folding().await?;
            }
            let (bundle, plan) = (Arc::clone(bundle), Arc::clone(plan));
            let now = known.clone();
            let step = self.blocking(move |vfs| {
                let mut step = Step::Locked;
                vfs.change_shared(|change| {
                    step = change_all(change, vfs.store(), &plan, &bundle, &now)?;
                    Ok(matches!(step, Step::Done).then_some(()))
                })?;
                Ok(step)
            });
            match step.await? {
                Step::Done => return Ok(()),
                Step::Locked => return Err(locked()),
                Step::HeadsMoved => {
                    return Err(SpaceError::Conflict {
                        reason: "jj has changed the repository meanwhile".into(),
                    });
                }
                Step::Ask(questions) => {
                    self.ask(questions, &mut known.ancestry).await?;
                }
                Step::Move(moves) => {
                    let copy = self.copy.as_ref().ok_or_else(locked)?;
                    let changed = copy.change_branches(&self.tools, &moves.edits, moves.are_new());
                    if changed.await? {
                        known.named = known.named.or(moves.named);
                    }
                }
            }
        }
        Err(SpaceError::Conflict {
            reason: "the branches of this host change all the time".into(),
        })
    }

    /// Have Git answer `questions`, a few at the same time: there can be one for each of thousands
    /// of remote-tracking refs. What it cannot tell counts as a no.
    async fn ask(
        &self,
        questions: BTreeSet<AncestryQuestion>,
        ancestry: &mut Ancestry,
    ) -> Result<()> {
        let mut waiting = questions.into_iter();
        let mut asked = JoinSet::new();
        loop {
            while asked.len() < ANCESTRY_QUESTIONS_AT_ONCE {
                let Some(question) = waiting.next() else {
                    break;
                };
                let tools = self.tools.clone();
                asked.spawn(async move {
                    let AncestryQuestion {
                        ancestor,
                        descendant,
                    } = question;
                    (question, tools.is_ancestor(&ancestor, &descendant).await)
                });
            }
            let Some(answered) = asked.join_next().await else {
                return Ok(());
            };
            let (question, answer) = answered.map_err(std::io::Error::other)?;
            ancestry.insert(question, answer?.unwrap_or(false));
        }
    }

    /// Add the operations of `jj`, and decide which of them become heads. If this host has others
    /// that they do not contain, and `jj` cannot merge them, its own stay.
    async fn restore_operations(
        &self,
        workspace: &WorkspaceName,
        bundle: &Arc<SnapshotBundle>,
        linked: &LinkedFiles<'_>,
    ) -> Result<Operations> {
        if linked.operation_heads.is_empty() {
            return Ok(Operations::None);
        }
        let mut files = BTreeMap::new();
        for (path, entry) in &linked.operations {
            files.insert(format!("{LINKED_REPO}/{path}"), stage_file(bundle, entry)?);
        }
        let added = self.blocking(move |vfs| {
            vfs.change_shared(|change| add_operations(change, files).map(Some))
        });
        let local = added.await?.unwrap_or_default();
        let foreign = &linked.operation_heads;
        if foreign.is_subset(&local) {
            return Ok(Operations::Taken(None));
        }
        if self.copy.is_some() {
            return Ok(keep_operations(workspace, local, foreign));
        }
        // An error here says nothing about the operations, so this is tried again.
        let is_newer = self.are_contained(workspace, &local, foreign).await?;
        if is_newer == Ok(false) {
            let is_older = self.are_contained(workspace, foreign, &local).await?;
            if is_older == Ok(true) {
                return Ok(Operations::Taken(None));
            }
        }
        let mut replaced = local.clone();
        if is_newer != Ok(true) {
            let merged = match is_newer {
                Ok(_) => self.can_merge(&local, foreign).await?,
                Err(why) => Err(why),
            };
            if let Err(why) = merged {
                let head = foreign.first().map_or("", String::as_str);
                return Ok(Operations::Aside(format!(
                    "the jj operations of '{workspace}' from its last host are not used, because \
                     this host has others: {why}; start a new jj workspace from its branches, or \
                     look at them with 'jj --at-operation {head}'"
                )));
            }
            // Both stay, and the next command of `jj` merges them.
            replaced.clear();
        }
        Ok(Operations::Taken(Some(NewHeads {
            local,
            replaced,
            foreign: foreign.clone(),
        })))
    }

    /// Whether `jj` can merge the operations of `local` with the `foreign` ones, or why not.
    async fn can_merge(
        &self,
        local: &BTreeSet<String>,
        foreign: &BTreeSet<String>,
    ) -> Result<std::result::Result<(), String>> {
        let heads: BTreeSet<String> = local.union(foreign).cloned().collect();
        if heads.len() > JJ_HEADS_MAX {
            return Ok(Err(format!("there would be more than {JJ_HEADS_MAX}")));
        }
        let view = self.blocking(|vfs| vfs.store().view()).await?;
        Trial::new(self, view, heads).run().await
    }

    /// Whether each of `older` is one of `newer` or was made before one of them. The inner error
    /// says why `jj` cannot tell.
    async fn are_contained(
        &self,
        workspace: &WorkspaceName,
        older: &BTreeSet<String>,
        newer: &BTreeSet<String>,
    ) -> Result<std::result::Result<bool, String>> {
        for operation in older {
            let mut is_contained = false;
            for head in newer {
                match self.tools.jj_contains(workspace, head, operation).await? {
                    Ok(contains) => is_contained |= contains,
                    Err(why) => return Ok(Err(why)),
                }
            }
            if !is_contained {
                return Ok(Ok(false));
            }
        }
        Ok(Ok(true))
    }
}

/// The refs that this host has contributed through `workspace` last, or has taken over with it.
///
/// Those that it only repeated were never among its own. That it lacks them now does not say that
/// somebody has deleted them.
fn own_bases(store: &EncryptedLocalStore, workspace: &WorkspaceName) -> Result<Branches> {
    if is_carried(store, workspace)? {
        return Ok(Branches::new());
    }
    let last = last_refs(store, workspace)?;
    Ok(last.branches.into_iter().chain(last.passed_on).collect())
}

impl CompleteRefs {
    /// What a host that does not make it its own repeats, beside the marks that operations need.
    fn for_carrying(&self) -> Branches {
        let refs = self.branches.iter().chain(&self.passed_on);
        refs.map(|(name, oid)| (name.clone(), *oid)).collect()
    }
}

/// Keep the `foreign` operations beside those of this host, which are `local`. The files of `jj`
/// are not on the disk of a local copy, so nobody can say which are newer. The next command of `jj`
/// on a host that mounts the Space merges them.
fn keep_operations(
    workspace: &WorkspaceName,
    local: BTreeSet<String>,
    foreign: &BTreeSet<String>,
) -> Operations {
    if !has_room(&local, foreign) {
        return Operations::Aside(format!(
            "the jj operations of '{workspace}' from its last host are not used, because this \
             host has others, and there would be more than {JJ_HEADS_MAX}"
        ));
    }
    Operations::Taken(Some(NewHeads {
        local,
        replaced: BTreeSet::new(),
        foreign: foreign.clone(),
    }))
}

/// Add the new operations to the heads of this host, in place of those that they contain.
fn replace_heads(change: &mut SharedChange<'_>, heads: &NewHeads) -> Result<()> {
    assert!(heads.replaced.is_subset(&heads.local));
    for head in heads.replaced.difference(&heads.foreign) {
        change.remove(&format!("{JJ_HEADS}/{head}"))?;
    }
    for head in heads.foreign.difference(&heads.local) {
        let file = Staged::local(FILE_MODE, Vec::new());
        change.put(&format!("{JJ_HEADS}/{head}"), file)?;
    }
    Ok(())
}

/// Whether the operations of both can be the current ones beside each other.
fn has_room(local: &BTreeSet<String>, foreign: &BTreeSet<String>) -> bool {
    local.union(foreign).count() <= JJ_HEADS_MAX
}

/// Have the store know the branches of a repository on the disk.
async fn read_branches(copy: &Arc<LocalCopy>) -> Result<()> {
    if copy.pass(CONTRIBUTION_TOOL_TIMEOUT).await?.has_git_state {
        return Ok(());
    }
    Err(SpaceError::Conflict {
        reason: "the state of Git in the local copy did not keep still".into(),
    })
}

/// What becomes of the operations of a workspace on a host that shares its own ones. They go on to
/// the next holder.
fn left_operations(workspace: &WorkspaceName, linked: &LinkedFiles<'_>) -> Operations {
    if linked.operation_heads.is_empty() {
        return Operations::None;
    }
    Operations::Aside(format!(
        "the jj operations of '{workspace}' from its last host are not used, because this host \
         shares its own; start a new jj workspace from 'space/{workspace}/head' or the branches"
    ))
}

pub(crate) fn operation_heads(change: &SharedChange<'_>) -> Result<BTreeSet<String>> {
    let files = change.files(JJ_HEADS)?;
    let names = files
        .iter()
        .filter_map(|path| path.rsplit_once('/').map(|(_, name)| name));
    // Beside them is the lock of `jj`.
    let is_head = |name: &&str| name.bytes().all(|byte| byte.is_ascii_hexdigit());
    Ok(names.filter(is_head).map(str::to_owned).collect())
}

/// Add the files of operations, of which nothing sees any without a head. Returns the heads of
/// this host. If it had no repository of `jj`, it has one without any now.
fn add_operations(
    change: &mut SharedChange<'_>,
    files: BTreeMap<String, Staged>,
) -> Result<BTreeSet<String>> {
    // Its directories are always there.
    let is_new = !change.exists(&format!("{JJ_REPO}/store/type"))?;
    for (path, file) in files {
        if !change.exists(&path)? {
            change.put(&path, file)?;
        }
    }
    if is_new {
        let target = Staged::local(FILE_MODE, JJ_GIT_TARGET_POINTER.as_bytes().to_vec());
        change.put(&format!("{JJ_REPO}/store/git_target"), target)?;
    }
    operation_heads(change)
}

/// The `HEAD` in the worktree of a contribution.
fn worktree_head(bundle: &SnapshotBundle, linked: &LinkedFiles<'_>) -> Result<Option<RefValue>> {
    let Some(root) = &linked.worktree else {
        return Ok(None);
    };
    let entries = bundle.directories.get(root);
    let entries = entries.ok_or_else(|| SpaceError::Validation {
        reason: format!("snapshot missing directory {root}"),
    })?;
    let head = entries.iter().find(|entry| entry.name == "HEAD");
    let content = head.map(super::apply::inline_content).transpose()?;
    Ok(content.and_then(|content| RefValue::from_file(&content)))
}

/// The refs of this host.
pub(crate) fn local_refs(change: &SharedChange<'_>) -> Result<RefFiles> {
    let packed = change.read(&format!("{GIT_DIR}/packed-refs"))?;
    let mut paths = change.files(&format!("{GIT_DIR}/refs"))?;
    paths.push(format!("{GIT_DIR}/HEAD"));
    let mut loose = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path.strip_prefix(&format!("{GIT_DIR}/"));
        let name = name.unwrap_or(&path).to_owned();
        if !is_managed(&name) {
            loose.extend(change.read(&path)?.map(|content| (name, content)));
        }
    }
    let loose = loose.iter();
    let loose = loose.map(|(name, content)| (name.as_str(), content.as_slice()));
    read_refs(packed.as_deref(), loose)
}

/// Branches that are in use in these workspaces.
pub(crate) fn held_refs<'a>(
    change: &SharedChange<'_>,
    workspaces: impl IntoIterator<Item = &'a WorkspaceName>,
) -> Result<HeldRefs> {
    let mut held = HeldRefs::default();
    for other in workspaces {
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

/// Decide which refs change, or what Git has to answer first.
fn choose_refs(
    change: &SharedChange<'_>,
    plan: &Plan,
    local: &Branches,
    refs: &RefFiles,
    known: &Known,
) -> Result<TakeOver> {
    if plan.fate != Fate::Own {
        return Ok(TakeOver::default());
    }
    let (workspace, offered) = (&plan.workspace, &plan.offered);
    let mut bases = plan.bases.clone();
    let without = &plan.without;
    bases.extend(without.outdated(&bases, &offered.branches, &offered.missing));
    let shared = CoordRefs::read(change)?;
    for (name, oid) in local {
        // What this host only has from the shared slices is no value of its own.
        if !shared.holds(name, *oid) {
            continue;
        }
        if offered.branches.contains_key(name) {
            bases.insert(name.clone(), *oid);
        } else {
            // It is not in the contribution because all hosts have it, not because it was deleted.
            bases.remove(name);
        }
    }
    let others = refs.refs.keys().filter(|name| !local.contains_key(*name));
    let blocked = others.chain(&refs.skipped).cloned().collect();
    let is_named = |oid: &Oid| refs.refs.values().any(|value| value.oid() == Some(*oid));
    let unnamed = offered
        .head
        .filter(|head| plan.needs_name && !is_named(head));
    let mut held = held_refs(change, &plan.held)?;
    if known.has_worktrees == Some(true) {
        held.0.extend(local.keys().cloned());
    }
    Ok(take_over(TakeOverInput {
        author_short: &plan.author,
        bases: &bases,
        local,
        blocked: &blocked,
        contributed: &offered.branches,
        missing: &offered.missing,
        unnamed: unnamed.map(|head| (workspace, head)),
        held: &held,
        ancestry: &known.ancestry,
        folding: known.folding,
    }))
}

/// Decide which tags and remote-tracking refs are written, or what Git has to answer first.
fn choose_passed_on(plan: &Plan, refs: &RefFiles, known: &Known) -> PassedOn {
    if plan.fate != Fate::Own {
        return PassedOn::default();
    }
    take_passed_on(PassedOnInput {
        author_short: &plan.author,
        bases: &plan.bases,
        local: refs,
        contributed: &plan.offered.passed_on,
        ancestry: &known.ancestry,
        folding: known.folding,
    })
}

/// Write tags, remote-tracking refs and marks of `jj` into the list of refs. `before` are the refs
/// of this host: a file of its own that one of them has would hide the new value.
fn write_listed(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    listed: &Branches,
    before: &RefFiles,
) -> Result<()> {
    for name in listed.keys().filter(|name| before.refs.contains_key(*name)) {
        change.remove(&format!("{GIT_DIR}/{name}"))?;
    }
    pack_refs(change, listed, &plan.peeled)
}

fn change_all(
    change: &mut SharedChange<'_>,
    store: &EncryptedLocalStore,
    plan: &Plan,
    bundle: &SnapshotBundle,
    known: &Known,
) -> Result<Step> {
    let linked = bundle.linked_files()?;
    let workspace = &plan.workspace;
    let refs = local_refs(change)?;
    let local = contributed_branches(&refs).branches;
    if let Some(heads) = &plan.heads {
        if operation_heads(change)? != heads.local {
            return Ok(Step::HeadsMoved);
        }
    }
    let mut taken = choose_refs(change, plan, &local, &refs, known)?;
    let mut passed_on = choose_passed_on(plan, &refs, known);
    taken.open.append(&mut passed_on.open);
    if !taken.open.is_empty() {
        return Ok(Step::Ask(taken.open));
    }
    let mut listed = plan.offered.kept.clone();
    listed.retain(|name, _| plan.fate == Fate::Own && !refs.refs.contains_key(name));
    listed.append(&mut passed_on.changes);
    if known.has_worktrees.is_some() && !(taken.changes.is_empty() && listed.is_empty()) {
        return Ok(Step::Move(moves(&taken, &listed, &refs)));
    }
    let worktree = format!("{GIT_DIR}/worktrees/{workspace}");
    let changing = taken.changes.keys().chain(listed.keys());
    if has_lock(&change.files(&worktree)?) || is_locked(change, changing.map(RefName::as_str))? {
        return Ok(Step::Locked);
    }
    if !taken.changes.is_empty() {
        let changes = taken.changes.iter();
        let changes = changes.map(|(name, oid)| (name.clone(), oid.map(RefValue::Oid)));
        change_refs(change, &changes.collect())?;
    }
    if let Some(root) = linked.worktree.as_ref().filter(|_| plan.has_worktree) {
        replace_worktree(change, plan, bundle, (&worktree, root))?;
        let branch = |name: &RefName| match taken.changes.get(name) {
            Some(changed) => *changed,
            None => local.get(name).copied(),
        };
        put_pointers(change, plan, &worktree, branch)?;
    }
    let artifacts = linked.artifacts.as_ref();
    let conflicts = if plan.fate == Fate::Own {
        write_listed(change, plan, &listed, &refs)?;
        take_rest(change, plan, bundle, artifacts)?
    } else if show_carried(change, plan, bundle, artifacts)? {
        BTreeMap::new()
    } else {
        return Ok(Step::Locked);
    };
    let copies = copies_of(&taken, &passed_on, known, conflicts);
    Copies::add(change, store, copies)?;
    let has_linked = SnapshotRoots::from(&bundle.header).has_linked();
    let without = still_without_room(plan, &refs, (&taken, &passed_on), known);
    note_restored(change, plan, &without, has_linked)?;
    if let Some(heads) = &plan.heads {
        replace_heads(change, heads)?;
    }
    if !passed_on.left_out.is_empty() {
        let left_out = &passed_on.left_out;
        info!(%workspace, ?left_out, "Git cannot have these refs beside others of this host");
    }
    Ok(Step::Done)
}

/// The copies that the status names: of refs, and those that `conflicts` has of artifacts.
fn copies_of(
    taken: &TakeOver,
    passed_on: &PassedOn,
    known: &Known,
    conflicts: BTreeMap<String, String>,
) -> Copies {
    let named = taken.named.iter().chain(&known.named);
    let copies = taken.diverged.values().chain(passed_on.diverged.values());
    Copies {
        refs: copies.chain(named).map(ToString::to_string).collect(),
        paths: conflicts.into_values().collect(),
    }
}

/// What Git has to do for `taken` in a repository on a disk, where the refs are `local`, and to
/// write the `listed` refs, which are no branches.
fn moves(taken: &TakeOver, listed: &Branches, local: &RefFiles) -> Moves {
    let listed = listed.iter().map(|(name, oid)| (name, Some(*oid)));
    let changes = taken.changes.iter().map(|(name, oid)| (name, *oid));
    let before = |name: &RefName| {
        let oid = resolve(&local.refs, local.refs.get(name)?);
        oid.map(Before::Is)
    };
    let edits = changes.chain(listed).map(|(name, to)| RefEdit {
        name: name.clone(),
        before: before(name).unwrap_or(Before::Missing),
        to,
    });
    Moves {
        edits: edits.collect(),
        named: taken.named.clone(),
    }
}

/// The refs of the contribution that the disk has no room for, now that this host has the `refs`.
fn still_without_room(
    plan: &Plan,
    refs: &RefFiles,
    (taken, passed_on): (&TakeOver, &PassedOn),
    known: &Known,
) -> WithoutRoom {
    if plan.fate != Fate::Own {
        return WithoutRoom::default();
    }
    if !plan.offered.has_list {
        return plan.without.clone();
    }
    plan.without.after(Placed {
        refs,
        contributed: &plan.offered.for_carrying(),
        missing: &plan.offered.missing,
        taken,
        passed_on,
        folding: known.folding,
    })
}

/// Note that the contribution is taken over, and which of its refs are `without` room.
fn note_restored(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    without: &WithoutRoom,
    has_linked: bool,
) -> Result<()> {
    let (workspace, offered) = (&plan.workspace, &plan.offered);
    change.put_meta(&without_room_name(workspace), without.encode().as_bytes())?;
    change.put_meta(&applied_name(workspace), b"")?;
    change.put_meta(&Unrestored::name(workspace), b"")?;
    let carried: &[u8] = if plan.fate == Fate::Carried {
        b"1"
    } else {
        b""
    };
    change.put_meta(&carried_name(workspace), carried)?;
    let mut bases = offered.for_carrying();
    if plan.fate == Fate::Carried {
        bases.extend(offered.kept.clone());
    }
    let bases = encode_branches(&bases)?;
    change.put_meta(&bases_name(workspace), bases.as_bytes())?;
    if !has_linked {
        return Ok(());
    }
    // Its last snapshot is outdated, but has everything if another host takes it again.
    if plan.fate == Fate::Own {
        change.mark(&[
            EditMark::Area(UnpublishedArea::Repo),
            EditMark::Area(UnpublishedArea::Artifacts),
        ])?;
        change.take_over(workspace)
    } else {
        change.mark_behind(workspace)
    }
}

/// Take the artifacts, and show nothing any more as the contribution of another host. Returns the
/// new names of artifacts of which this host has other versions.
fn take_rest(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    bundle: &SnapshotBundle,
    artifacts: Option<&Blake3Digest>,
) -> Result<BTreeMap<String, String>> {
    let workspace = &plan.workspace;
    let conflicts = match artifacts {
        Some(root) => take_artifacts(change, bundle, root, &plan.author)?,
        None => BTreeMap::new(),
    };
    change.remove(&format!("{GIT_DIR}/{CONTRIBUTED_REFS}/{workspace}"))?;
    unpack_own_refs(change, &format!("{CONTRIBUTED_REFS}/{workspace}"))?;
    change.remove(&format!("{CONTRIBUTED_ARTIFACTS}/{workspace}"))?;
    Ok(conflicts)
}

/// Go on showing the contribution as that of the workspace. Returns `false` if Git has locked one
/// of its refs.
fn show_carried(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    bundle: &SnapshotBundle,
    artifacts: Option<&Blake3Digest>,
) -> Result<bool> {
    let (workspace, offered) = (&plan.workspace, &plan.offered);
    let (shown, _) = shown_refs(workspace, offered.head, &offered.branches);
    if !show_refs(change, workspace.as_str(), &shown, &missing_refs(plan))? {
        return Ok(false);
    }
    let place = format!("{CONTRIBUTED_ARTIFACTS}/{workspace}");
    change.remove(&place)?;
    if let Some(root) = artifacts {
        let files = bundle.artifact_files(root)?;
        change.put(&place, stage_files(bundle, &files)?)?;
    }
    Ok(true)
}

/// Names that show the refs of the contribution whose commits are not here.
fn missing_refs(plan: &Plan) -> BTreeSet<RefName> {
    let shown = |name: &RefName| {
        let below = name.branch().or_else(|| {
            let is_head = name.as_str() == "HEAD";
            is_head.then_some("head")
        });
        below.and_then(|below| {
            RefName::new(format!("{CONTRIBUTED_REFS}/{}/{below}", plan.workspace)).ok()
        })
    };
    plan.offered.missing.iter().filter_map(shown).collect()
}

/// Put the state in `root` of a contribution into the directory `worktree`, in place of what this
/// host has of that. The config, the repositories of submodules and other files that never move
/// stay.
fn replace_worktree(
    change: &mut SharedChange<'_>,
    plan: &Plan,
    bundle: &SnapshotBundle,
    (worktree, root): (&str, &Blake3Digest),
) -> Result<()> {
    let files = bundle.worktree_files(&plan.workspace, root)?;
    let below = worktree.strip_prefix("repo/").unwrap_or(worktree);
    let moves = |path: &str| {
        let path = classify_repo_path(&format!("{below}/{path}"));
        matches!(path, RepoPath::Worktree { .. } | RepoPath::Pointer)
    };
    for name in change.names(worktree)? {
        // Nothing in the directory of the submodules moves.
        if moves(&name) && moves(&format!("{name}/x")) {
            change.remove(&format!("{worktree}/{name}"))?;
        }
    }
    for (path, entry) in files {
        change.put(&format!("{worktree}/{path}"), stage_file(bundle, entry)?)?;
    }
    Ok(())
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
    link_exclude(change, worktree)?;
    if let Some(RefValue::Symbolic(name)) = &plan.checked_out {
        // Its operations are not in the contribution if all hosts have them.
        let is_jj = plan.is_jj || change.exists(&format!("ws/{}/.jj", plan.workspace))?;
        let head = plan.offered.head.filter(|_| !is_jj);
        let expected = plan.offered.branches.get(name).copied().or(head);
        if let Some(oid) = expected.filter(|oid| branch(name) != Some(*oid)) {
            change.put(&format!("{worktree}/HEAD"), file(&format!("{oid}\n")))?;
        }
    }
    Ok(())
}

/// Where a contributed file can be: at `path` if nothing else is there. Otherwise its name, or
/// that of a directory of it for which this host has a file, says whose copy it is.
fn free_place(
    change: &SharedChange<'_>,
    path: &str,
    payload: &InodePayload,
    author: &str,
) -> Result<String> {
    let renamed = change.obstacle(path)?.unwrap_or(path);
    let rest = &path[renamed.len()..];
    let mut place = path.to_owned();
    let mut number = 0;
    // There are more numbers than files.
    loop {
        let is_free = change.obstacle(&place)?.is_none()
            && (!change.exists(&place)? || change.stored_as(&place)?.as_ref() == Some(payload));
        if is_free {
            return Ok(place);
        }
        number += 1;
        place = conflict_copy(renamed, author, number) + rest;
    }
}

/// Put the artifacts below `root` into `artifacts/`. Where this host has another version, the
/// contributed one gets a name that says so.
fn take_artifacts(
    change: &mut SharedChange<'_>,
    bundle: &SnapshotBundle,
    root: &Blake3Digest,
    author: &str,
) -> Result<BTreeMap<String, String>> {
    let mut conflicts = BTreeMap::new();
    for (path, entry) in bundle.artifact_files(root)? {
        let path = format!("artifacts/{path}");
        let place = free_place(change, &path, &entry.payload, author)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contributions::tools::RepoTools,
        local_copy::{
            disk::{Disk, OWN_DIR},
            names::find_folding,
        },
    };

    const REPO: &str = "repo/.git";

    /// Run Git in the repository below `dir`, and return what it prints.
    fn git(dir: &Path, args: &[&str]) -> String {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=Kleya", "-c", "user.email=k@example.com"])
            .args(args)
            .env("GIT_DIR", dir.join(REPO))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{args:?}: {said}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    fn refs_in(dir: &Path) -> Branches {
        let listed = git(dir, &["for-each-ref", "--format=%(objectname) %(refname)"]);
        let refs = listed.lines().filter_map(|line| line.split_once(' '));
        refs.map(|(oid, name)| (RefName::new(name).unwrap(), Oid::new(oid).unwrap()))
            .collect()
    }

    /// What Git has to do on a disk with this `folding`, for a host with the refs `local`.
    fn edits_on(
        folding: Folding,
        local: &Branches,
        branches: &Branches,
        others: &Branches,
    ) -> Vec<RefEdit> {
        let refs = local.iter();
        let refs = refs.map(|(name, oid)| (name.clone(), RefValue::Oid(*oid)));
        let files = RefFiles {
            refs: refs.collect(),
            ..RefFiles::default()
        };
        let taken = take_over(TakeOverInput {
            author_short: "0a0b0c0d",
            bases: &Branches::new(),
            local,
            blocked: &BTreeSet::new(),
            contributed: branches,
            missing: &BTreeSet::new(),
            unnamed: None,
            held: &HeldRefs::default(),
            ancestry: &Ancestry::default(),
            folding,
        });
        let passed_on = take_passed_on(PassedOnInput {
            author_short: "0a0b0c0d",
            bases: &Branches::new(),
            local: &files,
            contributed: others,
            ancestry: &Ancestry::default(),
            folding,
        });
        moves(&taken, &passed_on.changes, &files).edits
    }

    /// The disk is the one on which the tests run. That of a Mac takes the names for one.
    #[tokio::test]
    async fn refs_that_a_disk_takes_for_one_do_not_stop_a_takeover() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(REPO)).unwrap();
        std::fs::create_dir(dir.path().join(OWN_DIR)).unwrap();
        git(dir.path(), &["init", "-q", "--bare"]);
        // Git for macOS would show a name in one form that it has written in the other.
        git(dir.path(), &["config", "core.precomposeUnicode", "false"]);
        let tree = git(dir.path(), &["mktree", "--missing"]);
        let commit = |of: &str| Oid::new(&git(dir.path(), &["commit-tree", "-m", of, &tree]));
        let (mine, theirs) = (commit("mine").unwrap(), commit("theirs").unwrap());
        let refs = |names: &[&str], oid: Oid| -> Branches {
            let names = names.iter();
            names.map(|it| (RefName::new(*it).unwrap(), oid)).collect()
        };
        let local = ["refs/heads/dir/a", "refs/heads/foo", "refs/tags/v1"];
        for name in local {
            git(dir.path(), &["update-ref", name, &mine.to_string()]);
        }
        let local = refs(&local, mine);
        assert_eq!(refs_in(dir.path()), local);
        let branches = ["Dir/b", "Foo", "caf\u{e9}", "cafe\u{301}"];
        let branches = branches.map(|branch| format!("refs/heads/{branch}"));
        let branches = refs(&branches.each_ref().map(String::as_str), theirs);
        let others = [
            "refs/remotes/origin/A",
            "refs/remotes/origin/a",
            "refs/tags/V1",
        ];
        let others = refs(&others, theirs);
        let edits = |folding| edits_on(folding, &local, &branches, &others);

        let folding = find_folding(&Disk::open_root(dir.path()).unwrap()).unwrap();
        let mount = dir.path().to_path_buf();
        let tools = RepoTools::new(mount, CONTRIBUTION_TOOL_TIMEOUT, Arc::default());
        if !folding.is_exact() {
            // As if the disk was like others. This is why the names count.
            let refused = tools.update_refs(&edits(Folding::default())).await;
            assert!(refused.unwrap().is_err());
            assert_eq!(refs_in(dir.path()), local);
        }
        let edits = edits(folding);
        tools.update_refs(&edits).await.unwrap().unwrap();
        let mut expected = local.clone();
        expected.extend(
            edits
                .into_iter()
                .filter_map(|edit| Some((edit.name, edit.to?))),
        );
        assert_eq!(refs_in(dir.path()), expected);
        // Every branch and tag has its commit, under one name or another.
        let written = expected.iter().filter(|(_, oid)| **oid == theirs);
        let fetched = written.filter(|(name, _)| name.as_str().starts_with("refs/remotes/"));
        let is_one = |is_one: bool| usize::from(is_one);
        assert_eq!(fetched.count(), 2 - is_one(folding.ignores_case));
        let written = expected.values().filter(|oid| **oid == theirs);
        assert_eq!(written.count(), 7 - is_one(folding.ignores_case));
    }

    #[test]
    fn operations_of_two_hosts_have_room_up_to_the_limit() {
        let heads = |first: usize, count: usize| -> BTreeSet<String> {
            (first..first + count)
                .map(|head| head.to_string())
                .collect()
        };
        let local = heads(0, 2);
        for (foreign, has) in [
            (heads(2, JJ_HEADS_MAX - 3), true),
            (heads(2, JJ_HEADS_MAX - 2), true),
            (heads(2, JJ_HEADS_MAX - 1), false),
            // One that both have counts once.
            (heads(1, JJ_HEADS_MAX - 1), true),
        ] {
            assert_eq!(has_room(&local, &foreign), has, "{}", foreign.len());
        }
    }
}

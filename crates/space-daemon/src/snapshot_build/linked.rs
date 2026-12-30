//! The linked tree of a snapshot: what the workspace contributes from the shared areas.
//!
//! All of it is read from the view that the files of the workspace are read from. Git and `jj`
//! only get names of commits and operations from it, whose content never changes.

use super::{
    joined,
    listings::read_previous,
    tree::{Slot, Walk, WalkedTree},
    Contribution, LinkedJob, SnapshotJob,
};
use crate::{
    contributions::{
        carried::{last_refs, not_contained, Carried},
        reader::Tips,
        repository::{find, Repository},
        tools::config_entries,
        without_room,
    },
    limits::JJ_HEADS_MAX,
    publication::SharedNames,
    snapshot_sync::Wanted,
};
use space_core::{
    limits::LEFT_OUT_NAMES_MAX,
    model::WorkspaceName,
    shared::{
        classify_repo_path, contributed_branches, encode_branches, repository_blocker, resolve,
        shareable_config, shown_refs, Branches, ContributedBranches, Oid, RefName, RepoPath,
        SharedConfig, WithoutRoom, LINKED_ARTIFACTS, LINKED_HEAD, LINKED_REFS, LINKED_REPO,
    },
    Result, SpaceError,
};
use space_nfs::{beside_tasks, proto::FType3, Capture};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// Directory for the state of the worktree in the tree that is stored. It has a tree of its own in
/// the snapshot.
pub(super) const WORKTREE: &str = "worktree";

/// What a snapshot contributes.
pub(super) struct Found {
    /// The tree, or `None` if there is nothing to contribute.
    pub(super) tree: Option<WalkedTree>,
    /// What it means.
    pub(super) contributed: Contribution,
}

/// What the snapshot says about the repository.
struct Chosen {
    head: Option<Oid>,
    branches: ContributedBranches,
    /// Objects of tags and remote-tracking refs that are not here.
    missing: BTreeSet<Oid>,
    /// Whether all names of commits are in it. `jj` may have more.
    is_complete: bool,
}

impl Chosen {
    /// Nothing of the repository can be shared, for this `reason`.
    fn nothing(reason: &str) -> Self {
        let mut branches = ContributedBranches::default();
        branches.left_out.insert(format!("repository: {reason}"));
        Self {
            head: None,
            branches,
            missing: BTreeSet::new(),
            is_complete: true,
        }
    }
}

impl Repository {
    /// Leave out the heads that all hosts have.
    fn leave_out_shared(&mut self, shared: &SharedNames) {
        self.operations
            .retain(|path, _| match classify_repo_path(path) {
                RepoPath::JjOperationHead(id) => !shared.has_head(&id),
                RepoPath::JjTableHead(id) => !shared.has_table(&id),
                _ => true,
            });
    }

    /// Commits, tags and staged files that somebody on this host uses. `None` if not all of them
    /// are known.
    fn tips(&self, chosen: &Chosen) -> Option<Tips> {
        if !chosen.is_complete {
            return None;
        }
        let refs = self.refs.refs.values();
        let refs = refs.filter_map(|value| resolve(&self.refs.refs, value));
        // One that the disk has no room for is only among the chosen ones.
        let refs = refs.chain(chosen.branches.passed_on.values().copied());
        let refs = refs.filter(|oid| !chosen.missing.contains(oid));
        let mut refs: BTreeSet<Oid> = refs.collect();
        refs.extend(chosen.branches.branches.values().copied());
        refs.extend(chosen.head);
        let (staged, named) = (self.staged.clone()?, self.named.clone()?);
        Some(Tips {
            refs,
            staged,
            named,
        })
    }

    /// Choose the current commit and the branches.
    async fn choose(
        &self,
        linked: &LinkedJob,
        (workspace, without): (&WorkspaceName, &WithoutRoom),
        config: SharedConfig,
        shared: &SharedNames,
    ) -> Result<Chosen> {
        let head = self.worktree_head.as_ref();
        let mut chosen = Chosen {
            head: head.and_then(|value| resolve(&self.refs.refs, value)),
            branches: contributed_branches(&shared.own_refs(&self.refs)),
            missing: BTreeSet::new(),
            is_complete: true,
        };
        let is_shared = |name: &RefName, oid| shared.has_ref(name, oid);
        without.add_to(&mut chosen.branches, &self.refs, is_shared);
        let named = chosen.branches.passed_on.values().copied().collect();
        chosen.missing = linked.reader.missing(linked.tools.as_ref(), named).await;
        chosen.branches.leave_out_missing(&chosen.missing);
        let config = config.values.into_iter();
        let config = config.filter(|(key, values)| !shared.has_config(key, values));
        let config = config.map(|(key, _)| key);
        let left_out = &mut chosen.branches.left_out;
        left_out.extend(config.map(|key| format!("config {}", key.as_str())));
        left_out.extend(self.left_in_worktrees());
        let through = self.jj_workspace.as_ref();
        if let Some(through) = through.filter(|_| !self.heads.is_empty()) {
            let is_own = through == workspace;
            self.choose_jj(&mut chosen, linked, (through, is_own), shared)
                .await?;
        }
        let branches = &chosen.branches.branches;
        let (_, hidden) = shown_refs(workspace, chosen.head, branches);
        chosen.branches.left_out.extend(hidden);
        Ok(chosen)
    }

    /// Take the bookmarks from each head among the operations, and the working-copy commit if
    /// `workspace` is the one that is stored.
    async fn choose_jj(
        &self,
        chosen: &mut Chosen,
        linked: &LinkedJob,
        (workspace, is_own): (&WorkspaceName, bool),
        shared: &SharedNames,
    ) -> Result<()> {
        if self.heads.len() > JJ_HEADS_MAX {
            return Err(SpaceError::Validation {
                reason: format!("jj has more than {JJ_HEADS_MAX} concurrent operations"),
            });
        }
        let asked: BTreeSet<String> = self.heads.iter().chain(shared.heads()).cloned().collect();
        let reader = &linked.reader;
        let states = reader.jj_states(linked.tools.as_ref(), workspace, &asked);
        let (states, known) = match states.await? {
            Ok(states) => {
                let known = states.clone();
                let own = states.into_iter();
                let own = own.filter(|(operation, _)| self.heads.contains(operation));
                (own.collect::<BTreeMap<_, _>>(), known)
            }
            Err(reason) => {
                // The last holder may have used `jj`, so the operations go on to the next one.
                chosen.branches.left_out.insert(format!("jj: {reason}"));
                chosen.is_complete = false;
                return Ok(());
            }
        };
        let bookmarks = states.values().flat_map(|state| &state.bookmarks);
        let bookmarks =
            bookmarks.flat_map(|(name, oids)| oids.iter().map(|oid| (name.as_str(), *oid)));
        // Bookmarks that all hosts have are none of this workspace.
        let is_known = |name: &str, oid: &Oid| {
            let mut known = known.iter();
            known.any(|(operation, at)| {
                let is_there = at.bookmarks.get(name).is_some_and(|it| it.contains(oid));
                shared.has_head(operation) && is_there
            })
        };
        let bookmarks = bookmarks.filter(|(name, oid)| !is_known(name, oid));
        if !is_own {
            chosen.branches.add_bookmarks(bookmarks);
            return Ok(());
        }
        // The operation that the files are from comes first.
        let first = self.checked_out.as_ref();
        let first = first.and_then(|operation| states.get(operation));
        let heads = first.into_iter().chain(states.values());
        let heads: Vec<Oid> = heads.filter_map(|state| state.head).collect();
        chosen.head = heads.first().copied().or(chosen.head);
        let others = heads.iter().filter(|head| Some(**head) != chosen.head);
        let others = others.map(|head| ("jj", *head));
        chosen.branches.add_bookmarks(bookmarks.chain(others));
        Ok(())
    }
}

/// Files by path, as directories.
#[derive(Default)]
struct Nest {
    dirs: BTreeMap<String, Nest>,
    files: BTreeMap<String, Slot>,
}

impl Nest {
    fn put(&mut self, path: &str, slot: Slot) {
        match path.split_once('/') {
            Some((dir, rest)) => self.dirs.entry(dir.to_owned()).or_default().put(rest, slot),
            None => {
                self.files.insert(path.to_owned(), slot);
            }
        }
    }

    /// Add a file unless there is one of that name.
    fn put_new(&mut self, path: &str, slot: Slot) {
        match path.split_once('/') {
            Some((dir, _)) if self.files.contains_key(dir) => {}
            Some((dir, rest)) => {
                let dir = self.dirs.entry(dir.to_owned()).or_default();
                dir.put_new(rest, slot);
            }
            None if self.dirs.contains_key(path) => {}
            None => {
                self.files.entry(path.to_owned()).or_insert(slot);
            }
        }
    }

    /// Add this directory after the ones in it, and return its index.
    fn add(self, tree: &mut WalkedTree) -> usize {
        let mut slots = self.files;
        for (name, dir) in self.dirs {
            let dir = dir.add(tree);
            slots.insert(name.clone(), Slot::plain_dir(name, dir));
        }
        tree.push_dir(slots.into_values().collect())
    }
}

/// The repository as `capture` has it.
async fn read_repository<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    capture: &Capture,
) -> Result<Repository> {
    let (vfs, view) = (Arc::clone(&job.files.vfs), capture.view.clone());
    let (guard, of) = (job.files.guard.clone(), job.held.workspace.clone());
    let with_areas = job.linked.with_areas;
    let read = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        Repository::read(&vfs, &view, Some(&of), with_areas)
    });
    let repository = joined(read).await?;
    if repository.is_unused() {
        // Nothing is asked of Git, which a host without commits need not have.
        return Ok(Repository::default());
    }
    Ok(repository)
}

/// Everything that the snapshot of the workspace of `job` contributes.
pub(super) async fn find_linked<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    linked: &LinkedJob,
    capture: &Capture,
) -> Result<Found> {
    let workspace = job.held.workspace.clone();
    let mut repository = read_repository(job, capture).await?;
    let config = config_entries(&linked.place, &repository.config).await?;
    let config = config
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()));
    let names = repository.names.iter().map(String::as_str);
    let blocker = repository_blocker(names, config.clone());
    let shared = SharedNames::read(job.files.vfs.store())?;
    let chosen = if let Some(reason) = blocker {
        repository = Repository::default();
        Chosen::nothing(reason)
    } else {
        let chosen = {
            let config = shareable_config(config);
            let without = without_room(job.files.vfs.store(), &workspace)?;
            let of = (&workspace, &without);
            repository.choose(linked, of, config, &shared).await?
        };
        let tips = repository.tips(&chosen);
        let (vfs, reader) = (&job.files.vfs, &linked.reader);
        let tools = linked.tools.as_ref();
        repository.take_needed(vfs, reader, tools, tips).await?;
        chosen
    };
    repository.leave_out_shared(&shared);
    let (carried, branches) = if linked.carries {
        find_carried(job, linked, &shared).await?
    } else {
        (Arc::default(), Branches::new())
    };
    let mut own = chosen.branches.passed_on.clone();
    own.extend(chosen.branches.branches.clone());
    let mut contributed = Contribution {
        carries: linked.carries && carried.is_needed(&branches),
        left_out: limited("", &chosen.branches.left_out),
        branches: join(&own, branches, linked.with_areas),
    };
    let parts = Parts {
        refs: join(
            &chosen.branches.kept,
            contributed.branches.clone(),
            linked.with_areas,
        ),
        carried: contributed.carries.then_some(carried),
        with_areas: linked.with_areas,
        is_shared: blocker.is_none(),
    };
    let rules = job.files.rules(CancellationToken::new());
    let (guard, view) = (job.files.guard.clone(), capture.view.clone());
    let built = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut walk = Walk::new(&view, &rules);
        let root = root_of(&mut walk, &workspace, repository, &chosen, parts)?;
        let tree = root.map(|root| {
            root.add(&mut walk.tree);
            walk.tree
        });
        Ok((tree, walk.unpublished))
    });
    let (tree, unpublished) = joined(built).await?;
    let unpublished = limited("artifacts/: ", &unpublished);
    contributed.left_out.extend(unpublished);
    Ok(Found { tree, contributed })
}

/// The refs that a snapshot lists: those of this host if it carries the shared areas, and those
/// that it repeats of the last holder.
fn join(own: &Branches, carried: Branches, with_areas: bool) -> Branches {
    let mut all = carried;
    if with_areas {
        all.extend(own.iter().map(|(name, oid)| (name.clone(), *oid)));
    }
    all
}

/// Read what the workspace repeats of its last holder, with the branches that no shared one
/// contains yet, the marks that its operations need, and the tags and remote-tracking refs that are
/// not shared.
async fn find_carried<G>(
    job: &SnapshotJob<G>,
    linked: &LinkedJob,
    shared: &SharedNames,
) -> Result<(Arc<Carried>, Branches)> {
    let (workspace, epoch) = (&job.held.workspace, job.held.epoch);
    let carried = if let Some(known) = linked.reader.carried(workspace, epoch) {
        known
    } else {
        let previous = read_previous(job, Wanted::Contribution).await?;
        let previous = beside_tasks(|| previous.map(|it| it.contribution()).transpose())?;
        let carried = previous.as_ref().map(Carried::read).transpose()?;
        let carried = Arc::new(carried.unwrap_or_default());
        let known = Arc::clone(&carried);
        linked.reader.note_carried(workspace, epoch, known);
        carried
    };
    let last = last_refs(job.files.vfs.store(), workspace)?;
    let tips = shared.branch_tips();
    let mut left = not_contained(last.branches, &tips, linked.tools.as_ref()).await;
    if carried.has_operations() {
        left.extend(last.kept);
    }
    let passed_on = last.passed_on.into_iter();
    left.extend(passed_on.filter(|(name, oid)| !shared.has_ref(name, *oid)));
    Ok((carried, left))
}

/// What goes into the linked tree beside the repository.
struct Parts {
    /// Branches, the marks of `jj` that keep commits, tags and remote-tracking refs.
    refs: Branches,
    /// What is repeated of the last holder.
    carried: Option<Arc<Carried>>,
    with_areas: bool,
    /// Whether anything of the repository can be shared.
    is_shared: bool,
}

/// The root directory of the linked tree, or `None` if nothing is in it.
fn root_of(
    walk: &mut Walk<'_>,
    workspace: &WorkspaceName,
    repository: Repository,
    chosen: &Chosen,
    parts: Parts,
) -> Result<Option<Nest>> {
    let Parts {
        refs,
        carried,
        with_areas,
        is_shared,
    } = parts;
    let mut root = Nest::default();
    let worktree = format!("repo/.git/worktrees/{workspace}");
    let mut add_dir = |walk: &mut Walk<'_>, name: &str, path: &str| -> Result<()> {
        let Some(inode) = find(walk.view, path)? else {
            return Ok(());
        };
        if inode.ftype == FType3::Dir && !walk.view.dirents(inode.ino)?.is_empty() {
            let dir = walk.dir(inode.ino, path, 0)?;
            if walk.tree.drop_empty_dir(dir) {
                return Ok(());
            }
            root.put(name, Slot::plain_dir(name.to_owned(), dir));
        }
        Ok(())
    };
    if is_shared {
        add_dir(walk, WORKTREE, &worktree)?;
    }
    if with_areas {
        add_dir(walk, LINKED_ARTIFACTS, "artifacts")?;
    }
    if let Some(head) = chosen.head {
        let slot = walk.made(LINKED_HEAD, format!("{head}\n").into_bytes());
        root.put(LINKED_HEAD, slot);
    }
    let has_repository = !repository.names.is_empty();
    let mut files = repository.own;
    if with_areas && !repository.heads.is_empty() {
        files.extend(repository.operations);
    }
    for (path, inode) in files {
        let name = path
            .rsplit_once('/')
            .map_or(path.as_str(), |(_, name)| name);
        let slot = walk.file(name.to_owned(), format!("repo/{path}"), inode)?;
        root.put(&format!("{LINKED_REPO}/{path}"), slot);
    }
    if let Some(carried) = &carried {
        for (path, entry) in &carried.files {
            let slot = walk.carried(path, entry, &carried.manifests);
            root.put_new(path, slot);
        }
    }
    if with_areas && has_repository || carried.is_some() {
        let refs = encode_branches(&refs)?;
        let name = LINKED_REFS.rsplit_once('/').map_or(LINKED_REFS, |it| it.1);
        let slot = walk.made(name, refs.into_bytes());
        root.put(&format!("{LINKED_REPO}/{LINKED_REFS}"), slot);
    }
    let is_empty = root.files.is_empty() && root.dirs.is_empty();
    Ok((!is_empty).then_some(root))
}

/// The first names of `artifacts/`, of `shared/` and of the repository, and how many more there
/// are.
pub(crate) fn limited_by_area(names: &BTreeSet<String>) -> BTreeSet<String> {
    let (artifacts, others): (BTreeSet<_>, BTreeSet<_>) = names
        .iter()
        .cloned()
        .partition(|name| name.starts_with("artifacts/"));
    let (shared, repository): (BTreeSet<_>, BTreeSet<_>) = others
        .into_iter()
        .partition(|name| name.starts_with("shared/"));
    let mut first = limited("", &repository);
    first.extend(limited("artifacts/: ", &artifacts));
    first.extend(limited("shared/: ", &shared));
    assert!(first.len() <= 3 * (LEFT_OUT_NAMES_MAX + 1));
    first
}

/// The first names, and after `area` how many more there are.
fn limited(area: &str, names: &BTreeSet<String>) -> BTreeSet<String> {
    let mut first: BTreeSet<String> = names.iter().take(LEFT_OUT_NAMES_MAX).cloned().collect();
    let more = names.len() - first.len();
    if more > 0 {
        first.insert(format!("{area}and {more} more"));
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_so_many_names_are_listed() {
        for len in [
            LEFT_OUT_NAMES_MAX - 1,
            LEFT_OUT_NAMES_MAX,
            LEFT_OUT_NAMES_MAX + 1,
        ] {
            let names: BTreeSet<String> = (0..len).map(|n| format!("refs/tags/{n:06}")).collect();
            let listed = limited("", &names);
            let has_more = len > LEFT_OUT_NAMES_MAX;
            assert_eq!(listed.contains("and 1 more"), has_more, "{len}");
            assert_eq!(listed.len(), len.min(LEFT_OUT_NAMES_MAX + 1));
        }
    }

    #[test]
    fn each_area_has_its_own_limit() {
        let many = |area: &str| -> Vec<String> {
            let names = 0..=LEFT_OUT_NAMES_MAX;
            names.map(|n| format!("{area}{n:06}")).collect()
        };
        let names = [many("artifacts/"), many("shared/"), many("refs/tags/")].concat();
        let listed = limited_by_area(&names.into_iter().collect());
        assert_eq!(listed.len(), 3 * (LEFT_OUT_NAMES_MAX + 1));
        for more in [
            "artifacts/: and 1 more",
            "shared/: and 1 more",
            "and 1 more",
        ] {
            assert!(listed.contains(more), "{more}");
        }
        assert_eq!(limited_by_area(&BTreeSet::new()), BTreeSet::new());
    }
}

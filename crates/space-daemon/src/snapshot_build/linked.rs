//! The linked tree of a snapshot: what the workspace contributes from the shared areas.
//!
//! All of it is read from the view that the files of the workspace are read from. Git and `jj`
//! only get names of commits and operations from it, whose content never changes.

use super::{
    joined,
    tree::{Slot, Walk, WalkedTree},
    Contribution, LinkedJob, SnapshotJob,
};
use crate::{
    contributions::{reader::Tips, tools::config_entries},
    limits::JJ_HEADS_MAX,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::{LEFT_OUT_NAMES_MAX, REPO_FILE_BYTES_MAX},
    model::{InodePayload, WorkspaceName},
    shared::{
        classify_repo_path, contributed_branches, encode_branches, index_objects, named_objects,
        pack_objects, read_refs, repository_blocker, resolve, shareable_config, shown_refs,
        ContributedBranches, Oid, PackPart, RefFiles, RefValue, RepoPath, SharedConfig,
        LINKED_ARTIFACTS, LINKED_HEAD, LINKED_REFS, LINKED_REPO, LINKED_WORKTREE, MANAGED_REMOTE,
    },
    Result, SpaceError,
};
use space_nfs::{
    proto::FType3,
    storage::{Contributed, StoreView, StoredInode, ROOT_INO},
    Capture, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

const JJ_REPO: &str = ".jj/repo";
/// Field of the protobuf file `checkout` with the ID of the operation: number 2, with a length.
const CHECKOUT_OPERATION: u8 = 0x12;

/// What a snapshot contributes.
pub(super) struct Found {
    /// The tree, or `None` if there is nothing to contribute.
    pub(super) tree: Option<WalkedTree>,
    /// What it means.
    pub(super) contributed: Contribution,
}

/// Files below `repo/` by their path there.
type RepoFiles = BTreeMap<String, StoredInode>;

/// A pack of another host.
#[derive(Default)]
struct ForeignPack {
    pack: Option<(String, StoredInode)>,
    index: Option<(String, StoredInode)>,
    /// What it contains, or `None` if its index cannot be read.
    objects: Option<Vec<Oid>>,
}

/// The repository as the view has it.
#[derive(Default)]
struct Repository {
    /// Objects that this host contributes whatever refers to them.
    own: RepoFiles,
    /// Objects of other hosts that nothing here has needed yet.
    loose: BTreeMap<Oid, (String, StoredInode)>,
    packs: BTreeMap<String, ForeignPack>,
    /// Operations, views and tables of `jj`.
    operations: RepoFiles,
    heads: BTreeSet<String>,
    refs: RefFiles,
    config: Vec<u8>,
    /// Why it cannot be shared, as far as the names of its files tell.
    names: Vec<String>,
    /// `HEAD` of the workspace's worktree.
    worktree_head: Option<RefValue>,
    /// Objects in the index of the worktree, or `None` if that cannot be read.
    staged: Option<BTreeSet<Oid>>,
    /// Objects that its other files name, or `None` if one cannot be read.
    named: Option<BTreeSet<Oid>>,
    /// The workspace of `jj` through which its repository is read: this one, or if it is none and
    /// carries the shared areas, any other.
    jj_workspace: Option<WorkspaceName>,
    /// The operation that the files of the workspace are from.
    checked_out: Option<String>,
}

/// What the snapshot says about the repository.
struct Chosen {
    head: Option<Oid>,
    branches: ContributedBranches,
    /// Whether all names of commits are in it. `jj` may have more.
    is_complete: bool,
}

/// Reads small files as they were captured.
struct SmallFiles<'a> {
    vfs: &'a SpaceVfs,
    view: &'a StoreView,
}

impl SmallFiles<'_> {
    fn read(&self, path: &str, inode: &StoredInode) -> Result<Vec<u8>> {
        let len = usize::try_from(inode.size).unwrap_or(usize::MAX);
        if len > REPO_FILE_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "file of the repository",
                bytes: len,
                max: REPO_FILE_BYTES_MAX,
            });
        }
        let gone = |cause: &str| {
            SpaceError::Io(std::io::Error::other(format!(
                "'repo/{path}' cannot be read: {cause}"
            )))
        };
        if inode.has_extents {
            let extents = self.view.extents(inode.ino)?;
            let read = self.vfs.store().read_extents(inode.ino, &extents, 0, len)?;
            return read.ok_or_else(|| gone("it was replaced while the volume was full"));
        }
        let chunks = match &inode.remote_payload {
            Some(InodePayload::Inline { data_b64 }) => {
                return B64.decode(data_b64).map_err(|err| gone(&err.to_string()));
            }
            Some(InodePayload::SingleChunk { blake3 }) => vec![*blake3],
            Some(InodePayload::Chunked { .. }) => {
                let manifest = inode.remote_manifest.iter().flat_map(|refs| refs.iter());
                manifest.map(|chunk| chunk.blake3).collect()
            }
            _ => Vec::new(),
        };
        let mut content = Vec::with_capacity(len);
        for digest in chunks {
            let read = Handle::current().block_on(self.vfs.flights().read_for_flush(&digest));
            let chunk = read.map_err(|err| gone(&err.to_string()))?;
            content.extend_from_slice(&chunk.ok_or_else(|| gone("it is no longer stored"))?);
        }
        if content.len() != len {
            return Err(gone("its size is another"));
        }
        Ok(content)
    }
}

/// The inode at `path`, if there is one.
fn find(view: &StoreView, path: &str) -> Result<Option<StoredInode>> {
    let mut ino = ROOT_INO;
    for name in path.split('/') {
        match view.dirents(ino)?.get(name) {
            Some(next) => ino = *next,
            None => return Ok(None),
        }
    }
    view.inode(ino)
}

/// Every regular file below the directory `path` of `repo/`.
fn files_below(view: &StoreView, path: &str) -> Result<RepoFiles> {
    let mut files = RepoFiles::new();
    let root = find(view, &format!("repo/{path}"))?;
    let mut open: Vec<(u64, String)> = Vec::new();
    open.extend(
        root.filter(|root| root.ftype == FType3::Dir)
            .map(|root| (root.ino, path.to_owned())),
    );
    while let Some((dir, path)) = open.pop() {
        for (name, ino) in view.dirents(dir)? {
            let path = format!("{path}/{name}");
            match view.inode(ino)? {
                Some(inode) if inode.ftype == FType3::Dir => open.push((ino, path)),
                Some(inode) if inode.ftype == FType3::Reg => {
                    files.insert(path, inode);
                }
                _ => {}
            }
        }
    }
    Ok(files)
}

/// What stays here of a worktree because of the file at `path` below `repo/`: its own config, or
/// the repositories of its submodules.
fn left_in_worktree(path: &str) -> Option<String> {
    let below = path.strip_prefix(".git/worktrees/")?;
    let (workspace, file) = below.split_once('/')?;
    let (first, is_dir) = file
        .split_once('/')
        .map_or((file, false), |(dir, _)| (dir, true));
    matches!(
        (first, is_dir),
        ("modules", true) | ("config.worktree", false)
    )
    .then(|| format!("worktrees/{workspace}/{first}"))
}

/// The first workspace on this host that is one of `jj`.
fn other_jj_workspace(view: &StoreView) -> Result<Option<WorkspaceName>> {
    let Some(dir) = find(view, "ws")? else {
        return Ok(None);
    };
    for name in view.dirents(dir.ino)?.into_keys() {
        let is_jj = find(view, &format!("ws/{name}/.jj"))?.is_some();
        if let Some(workspace) = WorkspaceName::new(name).ok().filter(|_| is_jj) {
            return Ok(Some(workspace));
        }
    }
    Ok(None)
}

/// The operation in a `checkout` file of `jj`.
fn checked_out(content: &[u8]) -> Option<String> {
    let (&[field, len], rest) = content.split_first_chunk::<2>()?;
    let id = rest.get(..usize::from(len))?;
    let is_operation = field == CHECKOUT_OPERATION && !id.is_empty();
    let mut digits = String::with_capacity(2 * id.len());
    for byte in id {
        for digit in [byte >> 4, byte & 0xf] {
            digits.extend(char::from_digit(u32::from(digit), 16));
        }
    }
    is_operation.then_some(digits)
}

impl Repository {
    fn read(
        vfs: &SpaceVfs,
        view: &StoreView,
        workspace: &WorkspaceName,
        with_areas: bool,
    ) -> Result<Self> {
        let small = SmallFiles { vfs, view };
        let mut found = Self::default();
        let (mut packed, mut loose) = (None, Vec::new());
        for (path, inode) in files_below(view, ".git")? {
            found.names.push(path.clone());
            let in_git = path.strip_prefix(".git/").unwrap_or(&path);
            match classify_repo_path(&path) {
                RepoPath::PackedRefs => packed = Some(small.read(&path, &inode)?),
                RepoPath::GitConfig => found.config = small.read(&path, &inode)?,
                RepoPath::GitObject(oid) if inode.contributed == Some(Contributed::Unneeded) => {
                    found.loose.insert(oid, (path, inode));
                }
                RepoPath::GitPack {
                    part: PackPart::Reverse,
                    ..
                } => {}
                RepoPath::GitPack { id, part }
                    if inode.contributed == Some(Contributed::Unneeded) =>
                {
                    let pack = found.packs.entry(id).or_default();
                    let file = match part {
                        PackPart::Index => &mut pack.index,
                        PackPart::Pack | PackPart::Reverse => &mut pack.pack,
                    };
                    *file = Some((path, inode));
                }
                RepoPath::GitObject(_) | RepoPath::GitPack { .. } => {
                    found.own.insert(path, inode);
                }
                _ if in_git.starts_with(MANAGED_REMOTE) => {}
                _ if in_git == "HEAD" || in_git.starts_with("refs/") => {
                    loose.push((in_git.to_owned(), small.read(&path, &inode)?));
                }
                _ => {}
            }
        }
        let loose = loose.iter();
        let loose = loose.map(|(name, content)| (name.as_str(), content.as_slice()));
        found.refs = read_refs(packed.as_deref(), loose)?;
        found.read_packs(&small);
        found.read_worktree(&small, workspace)?;
        found.read_jj(&small, workspace)?;
        if found.jj_workspace.is_none() && with_areas {
            found.jj_workspace = other_jj_workspace(view)?;
        }
        Ok(found)
    }

    /// Read what each pack of another host contains.
    fn read_packs(&mut self, small: &SmallFiles<'_>) {
        for pack in self.packs.values_mut() {
            let index = pack.index.as_ref();
            let content = index.and_then(|(path, inode)| small.read(path, inode).ok());
            pack.objects = content.and_then(|content| pack_objects(&content).ok());
        }
    }

    fn read_worktree(&mut self, small: &SmallFiles<'_>, workspace: &WorkspaceName) -> Result<()> {
        let read = |file: &str| {
            let path = format!(".git/worktrees/{workspace}/{file}");
            let inode = find(small.view, &format!("repo/{path}"))?;
            inode.map(|inode| small.read(&path, &inode)).transpose()
        };
        let head = read("HEAD")?;
        self.worktree_head = head.and_then(|content| RefValue::from_file(&content));
        self.staged = match read("index") {
            Ok(Some(content)) => index_objects(&content),
            Ok(None) => Some(BTreeSet::new()),
            Err(_) => None,
        };
        let mut named = BTreeSet::new();
        let dir = format!(".git/worktrees/{workspace}");
        for (path, inode) in files_below(small.view, &dir)? {
            let is_state = matches!(classify_repo_path(&path), RepoPath::Worktree { .. });
            if !is_state || path.strip_prefix(&dir) == Some("/index") {
                continue;
            }
            match small.read(&path, &inode) {
                Ok(content) => named.extend(named_objects(&content)),
                Err(_) => return Ok(()),
            }
        }
        self.named = Some(named);
        Ok(())
    }

    fn read_jj(&mut self, small: &SmallFiles<'_>, workspace: &WorkspaceName) -> Result<()> {
        for (path, inode) in files_below(small.view, JJ_REPO)? {
            match classify_repo_path(&path) {
                RepoPath::JjOperationHead(id) => {
                    self.heads.insert(id);
                }
                RepoPath::JjObject | RepoPath::JjTableHead(_) => {}
                _ => continue,
            }
            self.operations.insert(path, inode);
        }
        let dir = format!("ws/{workspace}/.jj");
        if find(small.view, &dir)?.is_some() {
            let checkout = find(small.view, &format!("{dir}/working_copy/checkout"))?;
            let content = checkout.map(|inode| small.read("checkout", &inode));
            let content = content.transpose()?;
            self.jj_workspace = Some(workspace.clone());
            self.checked_out = content.and_then(|content| checked_out(&content));
        }
        Ok(())
    }

    /// Whether it has nothing but what every host has from the first mount on.
    fn is_unused(&self) -> bool {
        const USED: [&str; 4] = ["objects/", "refs/", "packed-refs", "worktrees/"];
        let in_git = self
            .names
            .iter()
            .filter_map(|name| name.strip_prefix(".git/"));
        let mut in_git = in_git.filter(|name| !name.starts_with(MANAGED_REMOTE));
        let is_used = in_git.any(|name| USED.iter().any(|used| name.starts_with(used)));
        !is_used && self.operations.is_empty()
    }

    /// Commits, tags and staged files that somebody on this host uses. `None` if not all of them
    /// are known.
    fn tips(&self, chosen: &Chosen) -> Option<Tips> {
        if !chosen.is_complete {
            return None;
        }
        let refs = self.refs.refs.values();
        let refs = refs.filter_map(|value| resolve(&self.refs.refs, value));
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
        workspace: &WorkspaceName,
        config: SharedConfig,
    ) -> Result<Chosen> {
        let head = self.worktree_head.as_ref();
        let mut chosen = Chosen {
            head: head.and_then(|value| resolve(&self.refs.refs, value)),
            branches: contributed_branches(&self.refs),
            is_complete: true,
        };
        let config = config.values.into_keys();
        let left_out = &mut chosen.branches.left_out;
        left_out.extend(config.map(|key| format!("config {}", key.as_str())));
        left_out.extend(self.names.iter().filter_map(|path| left_in_worktree(path)));
        if let Some(through) = self
            .jj_workspace
            .as_ref()
            .filter(|_| !self.heads.is_empty())
        {
            let is_own = through == workspace;
            self.choose_jj(&mut chosen, linked, (through, is_own))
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
    ) -> Result<()> {
        if self.heads.len() > JJ_HEADS_MAX {
            return Err(SpaceError::Validation {
                reason: format!("jj has more than {JJ_HEADS_MAX} concurrent operations"),
            });
        }
        let reader = &linked.reader;
        let states = reader.jj_states(linked.tools.as_ref(), workspace, &self.heads);
        let states = match states.await? {
            Ok(states) => states,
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

    /// Move the objects of other hosts that `tips` need to those that this host contributes, and
    /// mark them.
    async fn take_needed(
        &mut self,
        vfs: &SpaceVfs,
        linked: &LinkedJob,
        mut tips: Option<Tips>,
    ) -> Result<()> {
        if self.loose.is_empty() && self.packs.is_empty() {
            return Ok(());
        }
        let needed = match &mut tips {
            Some(tips) => linked.reader.new_objects(linked.tools.as_ref(), tips).await,
            None => None,
        };
        // Without an answer, everything counts as needed. That only stores some of it twice.
        let is_needed = |oid: &Oid| {
            let is_tip = tips.as_ref().is_some_and(|tips| tips.contains(oid));
            is_tip || needed.as_ref().is_none_or(|needed| needed.contains(oid))
        };
        let loose = std::mem::take(&mut self.loose);
        let loose = loose.into_iter().filter(|(oid, _)| is_needed(oid));
        let mut taken: Vec<(String, StoredInode)> = loose.map(|(_, file)| file).collect();
        for pack in std::mem::take(&mut self.packs).into_values() {
            let has_needed = |objects: &Vec<Oid>| objects.iter().any(is_needed);
            if needed.is_none() || pack.objects.as_ref().is_none_or(has_needed) {
                taken.extend(pack.pack.into_iter().chain(pack.index));
            }
        }
        let inos: Vec<u64> = taken.iter().map(|(_, inode)| inode.ino).collect();
        vfs.set_contributed(&inos, Contributed::Needed)?;
        if let Some(tips) = tips {
            linked.reader.note_tips(tips);
        }
        self.own.extend(taken);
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

/// Everything that the snapshot of the workspace of `job` contributes.
pub(super) async fn find_linked<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    linked: &LinkedJob,
    capture: &Capture,
) -> Result<Found> {
    let workspace = job.held.workspace.clone();
    let (vfs, view) = (Arc::clone(&job.vfs), capture.view.clone());
    let (guard, of) = (job.guard.clone(), workspace.clone());
    let with_areas = linked.with_areas;
    let read = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        Repository::read(&vfs, &view, &of, with_areas)
    });
    let mut repository = joined(read).await?;
    if repository.is_unused() {
        // Nothing is asked of Git, which a host without commits need not have.
        repository = Repository::default();
    }
    let config = config_entries(&repository.config).await?;
    let config = config
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()));
    let names = repository.names.iter().map(String::as_str);
    let blocker = repository_blocker(names, config.clone());
    let chosen = if let Some(reason) = blocker {
        repository = Repository::default();
        let mut branches = ContributedBranches::default();
        branches.left_out.insert(format!("repository: {reason}"));
        Chosen {
            head: None,
            branches,
            is_complete: true,
        }
    } else {
        let chosen = {
            let config = shareable_config(config);
            repository.choose(linked, &workspace, config).await?
        };
        let tips = repository.tips(&chosen);
        repository.take_needed(&job.vfs, linked, tips).await?;
        chosen
    };
    let rules = job.rules(CancellationToken::new());
    let carried = with_areas.then(|| chosen.branches.branches.clone());
    let mut contributed = Contribution {
        branches: carried.unwrap_or_default(),
        left_out: limited("", &chosen.branches.left_out),
    };
    let (guard, view) = (job.guard.clone(), capture.view.clone());
    let is_shared = blocker.is_none();
    let built = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut walk = Walk::new(&view, &rules);
        let root = root_of(
            &mut walk, &workspace, repository, &chosen, with_areas, is_shared,
        )?;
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

/// The root directory of the linked tree, or `None` if nothing is in it.
fn root_of(
    walk: &mut Walk<'_>,
    workspace: &WorkspaceName,
    repository: Repository,
    chosen: &Chosen,
    with_areas: bool,
    is_shared: bool,
) -> Result<Option<Nest>> {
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
        add_dir(walk, LINKED_WORKTREE, &worktree)?;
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
    if with_areas && has_repository {
        let mut refs = chosen.branches.branches.clone();
        refs.extend(chosen.branches.kept.clone());
        let refs = encode_branches(&refs)?;
        let name = LINKED_REFS.rsplit_once('/').map_or(LINKED_REFS, |it| it.1);
        let slot = walk.made(name, refs.into_bytes());
        root.put(&format!("{LINKED_REPO}/{LINKED_REFS}"), slot);
    }
    let is_empty = root.files.is_empty() && root.dirs.is_empty();
    Ok((!is_empty).then_some(root))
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
    fn submodules_are_named_by_their_directory() {
        for (path, name) in [
            ("modules/lib/HEAD", "modules"),
            ("config.worktree", "config.worktree"),
        ] {
            let found = left_in_worktree(&format!(".git/worktrees/agent-1/{path}"));
            assert_eq!(found, Some(format!("worktrees/agent-1/{name}")));
        }
        for other in [
            ".git/worktrees/agent-1/HEAD",
            ".git/worktrees/agent-1/modules",
            ".git/worktrees/modules/HEAD",
            ".git/modules/lib/HEAD",
        ] {
            assert_eq!(left_in_worktree(other), None, "{other}");
        }
    }

    #[test]
    fn the_operation_of_a_checkout_is_found() {
        let mut content = vec![CHECKOUT_OPERATION, 2, 0xab, 0xcd];
        assert_eq!(checked_out(&content).as_deref(), Some("abcd"));
        content.extend([0x1a, 1, b'x']);
        assert_eq!(checked_out(&content).as_deref(), Some("abcd"));
        for bad in [&content[..3], &content[1..], &[CHECKOUT_OPERATION, 0], &[]] {
            assert_eq!(checked_out(bad), None);
        }
    }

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
}

//! The repository as a capture has it.
//!
//! Git and `jj` only get names of commits and operations from it, whose content never changes.

use super::{
    reader::{RepoReader, Tips},
    tools::RepoTools,
};
use crate::attribute_files::AttributeFiles;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::REPO_FILE_BYTES_MAX,
    model::{InodePayload, WorkspaceName},
    shared::{
        classify_repo_path, index_objects, named_objects, pack_objects, read_refs, Oid, PackPart,
        RefFiles, RefValue, RepoPath, MANAGED_REMOTE,
    },
    vcs::is_repository_config,
    Result, SpaceError,
};
use space_nfs::{
    proto::FType3,
    storage::{Contributed, StoreView, StoredInode, ROOT_INO},
    SpaceVfs,
};
use std::collections::{BTreeMap, BTreeSet};
use tokio::runtime::Handle;

const JJ_REPO: &str = ".jj/repo";
/// Field of the protobuf file `checkout` with the ID of the operation: number 2, with a length.
const CHECKOUT_OPERATION: u8 = 0x12;

/// Files below `repo/` by their path there.
pub(crate) type RepoFiles = BTreeMap<String, StoredInode>;

/// A pack of another host.
#[derive(Default)]
pub(crate) struct ForeignPack {
    pub(crate) pack: Option<(String, StoredInode)>,
    pub(crate) index: Option<(String, StoredInode)>,
    /// What it contains, or `None` if its index cannot be read.
    pub(crate) objects: Option<Vec<Oid>>,
}

/// The repository as the view has it.
#[derive(Default)]
pub(crate) struct Repository {
    /// Objects that nobody else has stored for this host.
    pub(crate) own: RepoFiles,
    /// Objects of other hosts that nothing here has needed yet.
    pub(crate) loose: BTreeMap<Oid, (String, StoredInode)>,
    pub(crate) packs: BTreeMap<String, ForeignPack>,
    /// Operations, views and tables of `jj`, without those that the shared slices hold.
    pub(crate) operations: RepoFiles,
    /// Heads among the operations.
    pub(crate) heads: BTreeSet<String>,
    /// Heads among the commit tables.
    pub(crate) table_heads: BTreeSet<String>,
    pub(crate) refs: RefFiles,
    pub(crate) config: Vec<u8>,
    /// Whether some refs are, or were, in one file.
    is_packed: bool,
    /// Inode number of the directory of the refs.
    refs_dir: Option<u64>,
    /// Inode number of the file that says how `jj` stores commits.
    jj_type: Option<u64>,
    /// Why it cannot be shared, as far as the names of its files tell.
    pub(crate) names: Vec<String>,
    /// `HEAD` of the workspace's worktree.
    pub(crate) worktree_head: Option<RefValue>,
    /// Objects in the index of the worktree, or `None` if that cannot be read.
    pub(crate) staged: Option<BTreeSet<Oid>>,
    /// Objects that its other files name, or `None` if one cannot be read.
    pub(crate) named: Option<BTreeSet<Oid>>,
    /// The workspace of `jj` through which its repository is read: this one, or if it is none and
    /// carries the shared areas, any other.
    pub(crate) jj_workspace: Option<WorkspaceName>,
    /// The operation that the files of the workspace are from.
    pub(crate) checked_out: Option<String>,
}

/// What tells one repository from another that is at the same place.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RepositoryFacts {
    /// Whether it has nothing but what every host has from the first mount on.
    pub(crate) is_unused: bool,
    /// Whether its config is one of a repository, and not what is left of a lost one.
    pub(crate) has_config: bool,
    /// Whether it has `.git/packed-refs`.
    pub(crate) is_packed: bool,
    /// Inode number of `.git/refs`.
    pub(crate) refs_dir: Option<u64>,
    /// Inode number of `.jj/repo/store/type`.
    pub(crate) jj_type: Option<u64>,
}

/// Reads small files as they were captured.
pub(crate) struct SmallFiles<'a> {
    pub(crate) vfs: &'a SpaceVfs,
    pub(crate) view: &'a StoreView,
}

impl SmallFiles<'_> {
    pub(crate) fn read(&self, path: &str, inode: &StoredInode) -> Result<Vec<u8>> {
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
pub(crate) fn find(view: &StoreView, path: &str) -> Result<Option<StoredInode>> {
    let mut ino = ROOT_INO;
    for name in path.split('/') {
        match view.dirents(ino)?.get(name) {
            Some(next) => ino = *next,
            None => return Ok(None),
        }
    }
    view.named_inode(ino).map(Some)
}

/// Every regular file below the directory `path` of `repo/`, by its path there, without the
/// attribute files of macOS.
pub(crate) fn files_below(small: &SmallFiles<'_>, path: &str) -> Result<RepoFiles> {
    let files = files_at(small, &format!("repo/{path}"))?;
    let files = files.into_iter();
    Ok(files
        .map(|(path, inode)| (path.trim_start_matches("repo/").to_owned(), inode))
        .collect())
}

/// Every regular file below the directory `path` of the Space, without the attribute files of
/// macOS.
pub(crate) fn files_at(small: &SmallFiles<'_>, path: &str) -> Result<RepoFiles> {
    let view = small.view;
    let attribute_files = AttributeFiles::new(small.vfs, view);
    let mut files = RepoFiles::new();
    let root = find(view, path)?;
    let mut open: Vec<(u64, String)> = Vec::new();
    open.extend(
        root.filter(|root| root.ftype == FType3::Dir)
            .map(|root| (root.ino, path.to_owned())),
    );
    while let Some((dir, path)) = open.pop() {
        let entries = view.dirents(dir)?;
        attribute_files.prefetch(&entries)?;
        for (name, ino) in entries {
            let path = format!("{path}/{name}");
            let inode = view.named_inode(ino)?;
            match inode.ftype {
                _ if attribute_files.has(&name, &inode)? => {}
                FType3::Dir => open.push((ino, path)),
                FType3::Reg => {
                    files.insert(path, inode);
                }
                FType3::Lnk => {}
            }
        }
    }
    Ok(files)
}

/// Whether the shared slices hold the file.
pub(crate) fn is_shared(inode: &StoredInode) -> bool {
    inode.contributed == Some(Contributed::Shared)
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

/// Whether the directory `name` in `ws/` is a workspace of `jj` that uses a repository elsewhere,
/// as those of the Space do. One with a repository of its own knows nothing of their operations.
fn shares_jj(view: &StoreView, name: &str) -> Result<bool> {
    let repo = find(view, &format!("ws/{name}/.jj/repo"))?;
    Ok(repo.is_some_and(|repo| repo.ftype != FType3::Dir))
}

/// The first workspace on this host that is one of `jj`.
fn other_jj_workspace(view: &StoreView) -> Result<Option<WorkspaceName>> {
    let Some(dir) = find(view, "ws")? else {
        return Ok(None);
    };
    for name in view.dirents(dir.ino)?.into_keys() {
        let is_jj = shares_jj(view, &name)?;
        if let Some(workspace) = WorkspaceName::new(name).ok().filter(|_| is_jj) {
            return Ok(Some(workspace));
        }
    }
    Ok(None)
}

/// The operation in a `checkout` file of `jj`.
pub(crate) fn checked_out(content: &[u8]) -> Option<String> {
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
    /// Read it for a snapshot of `workspace`, which carries the shared areas if it is
    /// `with_areas`, or for the shared slices.
    pub(crate) fn read(
        vfs: &SpaceVfs,
        view: &StoreView,
        workspace: Option<&WorkspaceName>,
        with_areas: bool,
    ) -> Result<Self> {
        let small = SmallFiles { vfs, view };
        let mut found = Self::default();
        let (mut packed, mut loose) = (None, Vec::new());
        for (path, inode) in files_below(&small, ".git")? {
            found.names.push(path.clone());
            let in_git = path.strip_prefix(".git/").unwrap_or(&path);
            let kind = classify_repo_path(&path);
            let is_object = matches!(kind, RepoPath::GitObject(_) | RepoPath::GitPack { .. });
            if is_object && is_shared(&inode) {
                continue;
            }
            match kind {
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
        found.is_packed = packed.is_some();
        found.refs_dir = find(view, "repo/.git/refs")?.map(|dir| dir.ino);
        found.jj_type = find(view, "repo/.jj/repo/store/type")?.map(|file| file.ino);
        found.read_packs(&small);
        found.read_jj(&small)?;
        if let Some(workspace) = workspace {
            found.read_worktree(&small, workspace)?;
            found.read_checkout(&small, workspace)?;
        }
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
        for (path, inode) in files_below(small, &dir)? {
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

    fn read_jj(&mut self, small: &SmallFiles<'_>) -> Result<()> {
        for (path, inode) in files_below(small, JJ_REPO)? {
            match classify_repo_path(&path) {
                RepoPath::JjOperationHead(id) => {
                    self.heads.insert(id);
                }
                RepoPath::JjTableHead(id) => {
                    self.table_heads.insert(id);
                }
                RepoPath::JjObject if is_shared(&inode) => continue,
                RepoPath::JjObject => {}
                _ => continue,
            }
            self.operations.insert(path, inode);
        }
        Ok(())
    }

    fn read_checkout(&mut self, small: &SmallFiles<'_>, workspace: &WorkspaceName) -> Result<()> {
        let dir = format!("ws/{workspace}/.jj");
        if shares_jj(small.view, workspace.as_str())? {
            let checkout = find(small.view, &format!("{dir}/working_copy/checkout"))?;
            let content = checkout.map(|inode| small.read("checkout", &inode));
            let content = content.transpose()?;
            self.jj_workspace = Some(workspace.clone());
            self.checked_out = content.and_then(|content| checked_out(&content));
        }
        Ok(())
    }

    /// Whether Git takes it for a repository at all.
    pub(crate) fn has_head(&self) -> bool {
        self.names.iter().any(|name| name == ".git/HEAD")
    }

    /// What to know it by.
    pub(crate) fn facts(&self) -> RepositoryFacts {
        RepositoryFacts {
            is_unused: self.is_unused(),
            has_config: is_repository_config(&self.config),
            is_packed: self.is_packed,
            refs_dir: self.refs_dir,
            jj_type: self.jj_type,
        }
    }

    /// Whether it has nothing but what every host has from the first mount on.
    pub(crate) fn is_unused(&self) -> bool {
        const USED: [&str; 4] = ["objects/", "refs/", "packed-refs", "worktrees/"];
        let in_git = self
            .names
            .iter()
            .filter_map(|name| name.strip_prefix(".git/"));
        let mut in_git = in_git.filter(|name| !name.starts_with(MANAGED_REMOTE));
        let is_used = in_git.any(|name| USED.iter().any(|used| name.starts_with(used)));
        !is_used && self.operations.is_empty()
    }

    /// What stays here of the worktrees.
    pub(crate) fn left_in_worktrees(&self) -> BTreeSet<String> {
        let names = self.names.iter();
        names.filter_map(|path| left_in_worktree(path)).collect()
    }

    /// Move the objects of other hosts that `tips` need to those that this host contributes, and
    /// mark them.
    pub(crate) async fn take_needed(
        &mut self,
        vfs: &SpaceVfs,
        reader: &RepoReader,
        tools: Option<&RepoTools>,
        mut tips: Option<Tips>,
    ) -> Result<()> {
        if self.loose.is_empty() && self.packs.is_empty() {
            return Ok(());
        }
        let needed = match &mut tips {
            Some(tips) => reader.new_objects(tools, tips).await,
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
        vfs.set_contributed(&inos, Some(Contributed::Needed))?;
        if let Some(tips) = tips {
            reader.note_tips(tips);
        }
        self.own.extend(taken);
        Ok(())
    }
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
}

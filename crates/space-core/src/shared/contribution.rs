//! What a workspace snapshot holds beside the files of the workspace: its contribution, in
//! `linked_tree`, and `repo/.git/worktrees/<ws>/` with branch, index and rebase, in
//! `worktree_tree`. The latter is only for the next holder of the workspace.
//!
//! | Path in `linked_tree` | Content |
//! |---|---|
//! | `head` | The current commit of the workspace |
//! | `repo/` | Objects, branches and `jj` operations, at their paths below `repo/` |
//! | `artifacts/` | Artifacts |
//!
//! Who reads one uses nothing in it but what is named here. Git and `jj` run commands that they
//! find in other files of a repository.

use super::{
    classify_repo_path,
    ref_merge::copy_ref,
    refs::{clashes, resolve},
    Oid, PackPart, RefFiles, RefMap, RefName, RefValue, RepoPath, MANAGED_REMOTE,
};
use crate::{
    artifacts::{is_transient, RESERVED_ARTIFACTS_DIR},
    error::{Result, SpaceError},
    limits::{CONTRIBUTION_BYTES_MAX, LINKED_DEPTH_MAX, LINKED_FILES_MAX},
    merkle::SnapshotBundle,
    model::{Blake3Digest, InodeEntry, InodePayload, WorkspaceName},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::collections::{BTreeMap, BTreeSet};

/// File of the linked tree that names the workspace's current commit.
pub const LINKED_HEAD: &str = "head";
/// Directory of the linked tree with files of the repository.
pub const LINKED_REPO: &str = "repo";
/// Directory of the linked tree with artifacts.
pub const LINKED_ARTIFACTS: &str = "artifacts";
/// Path below [`LINKED_REPO`] of the contributed branches and of the refs for the next holder of the
/// workspace, in the format of `packed-refs`.
pub const LINKED_REFS: &str = ".git/packed-refs";
/// Name below `refs/remotes/space/<ws>/` of the workspace's current commit.
const SHOWN_HEAD: &str = "head";
/// Where Git keeps tags.
const TAGS: &str = "refs/tags/";
/// Where Git keeps what it knows of the refs of remotes.
const REMOTES: &str = "refs/remotes/";
/// Where `jj` names each of its commits, so that Git does not delete it: `refs/jj/keep/<commit>`.
const JJ_KEPT: &str = "refs/jj/keep/";

/// A contributed Git pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContributedPack<'a> {
    /// The pack itself.
    pub pack: &'a InodeEntry,
    /// Its index, which only helps to decide whether the pack is needed.
    pub index: Option<&'a InodeEntry>,
}

/// The parts of a linked tree that other hosts may use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkedFiles<'a> {
    /// Current commit of the workspace.
    pub head: Option<Oid>,
    /// Contributed branches, and refs for the next holder of the workspace, in a file that
    /// [`super::read_refs`] reads.
    pub refs: Option<&'a InodeEntry>,
    /// Loose Git objects by their name, which their content need not match.
    pub objects: BTreeMap<Oid, &'a InodeEntry>,
    /// Git packs by the hex digits in their name.
    pub packs: BTreeMap<String, ContributedPack<'a>>,
    /// Operations, views, tables and store types of `jj`, by their path below `repo/`.
    pub operations: BTreeMap<String, &'a InodeEntry>,
    /// Heads among the operations of `jj`.
    pub operation_heads: BTreeSet<String>,
    /// Root of the worktree state. It is only for the next holder of the workspace.
    pub worktree: Option<Blake3Digest>,
    /// Root of `artifacts/`.
    pub artifacts: Option<Blake3Digest>,
}

/// Every file below the directory `root` with its path below it, in byte order.
///
/// Directories are shared by digest, so a small snapshot can describe a tree of any size. More than
/// [`LINKED_FILES_MAX`] entries, [`LINKED_DEPTH_MAX`] levels, or [`CONTRIBUTION_BYTES_MAX`] in all
/// paths together are an error.
pub fn files_below<'a>(
    directories: &'a BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    root: &Blake3Digest,
) -> Result<Vec<(String, &'a InodeEntry)>> {
    let (mut files, mut seen, mut path_bytes) = (Vec::new(), 0_usize, 0_usize);
    let mut open = vec![(*root, String::new(), 1)];
    while let Some((digest, prefix, depth)) = open.pop() {
        let entries = directories.get(&digest);
        let entries = entries.ok_or_else(|| SpaceError::Validation {
            reason: format!("snapshot missing directory {digest}"),
        })?;
        seen = seen.saturating_add(entries.len());
        if seen > LINKED_FILES_MAX || depth > LINKED_DEPTH_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "a linked tree has more than {LINKED_FILES_MAX} files or \
                     {LINKED_DEPTH_MAX} levels"
                ),
            });
        }
        for entry in entries {
            path_bytes += prefix.len() + entry.name.len();
            if path_bytes > CONTRIBUTION_BYTES_MAX {
                return Err(SpaceError::PayloadTooLarge {
                    kind: "paths of a linked tree",
                    bytes: path_bytes,
                    max: CONTRIBUTION_BYTES_MAX,
                });
            }
            let path = format!("{prefix}{}", entry.name);
            if let InodePayload::Dir { children_blake3 } = &entry.payload {
                open.push((*children_blake3, format!("{path}/"), depth + 1));
            } else {
                files.push((path, entry));
            }
        }
    }
    assert!(files.len() <= LINKED_FILES_MAX);
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

const fn is_file(entry: &InodeEntry) -> bool {
    matches!(
        entry.payload,
        InodePayload::Inline { .. }
            | InodePayload::SingleChunk { .. }
            | InodePayload::Chunked { .. }
    )
}

fn inline_text(entry: &InodeEntry) -> Option<String> {
    let InodePayload::Inline { data_b64 } = &entry.payload else {
        return None;
    };
    String::from_utf8(B64.decode(data_b64).ok()?).ok()
}

impl SnapshotBundle {
    /// Every file below the directory `root` with its path below it, in byte order. See
    /// [`files_below`].
    pub fn files_below(&self, root: &Blake3Digest) -> Result<Vec<(String, &InodeEntry)>> {
        files_below(&self.directories, root)
    }

    /// The entries of the root of the contribution. If it has one that was not put together, that
    /// is an error: nothing may look as if it had no branches or files because they were not read.
    pub fn linked_entries(&self) -> Result<&[InodeEntry]> {
        let Some(root) = &self.header.linked_tree else {
            return Ok(&[]);
        };
        let entries = self.directories.get(root);
        let entries = entries.ok_or_else(|| SpaceError::Validation {
            reason: format!("the contribution {root} of a snapshot was not read"),
        })?;
        Ok(entries)
    }

    /// The files below `root`, the root of `artifacts/`, that another host may have as well.
    ///
    /// The directory in which hosts show the artifacts of others is not one of them, and neither is
    /// a file with a name that no artifact has.
    pub fn artifact_files(&self, root: &Blake3Digest) -> Result<Vec<(String, &InodeEntry)>> {
        let is_shown = |path: &str| path.split('/').next() == Some(RESERVED_ARTIFACTS_DIR);
        let is_artifact = |path: &str| !path.split('/').any(is_transient) && !is_shown(path);
        let mut files = self.files_below(root)?;
        files.retain(|(path, entry)| is_file(entry) && is_artifact(path));
        Ok(files)
    }

    /// The files below `root`, the root of the worktree state, that the next holder of `workspace`
    /// may have. Git follows links and runs programs that it finds in some others.
    pub fn worktree_files(
        &self,
        workspace: &WorkspaceName,
        root: &Blake3Digest,
    ) -> Result<Vec<(String, &InodeEntry)>> {
        let is_state = |path: &str| {
            let path = classify_repo_path(&format!(".git/worktrees/{workspace}/{path}"));
            matches!(path, RepoPath::Worktree { .. })
        };
        let mut files = self.files_below(root)?;
        files.retain(|(path, entry)| is_file(entry) && is_state(path));
        Ok(files)
    }

    /// The usable parts of the linked tree. Whatever else is in it is left out. A contribution that
    /// was not read is an error, see [`Self::linked_entries`].
    pub fn linked_files(&self) -> Result<LinkedFiles<'_>> {
        let mut linked = LinkedFiles {
            worktree: self.header.worktree_tree,
            ..LinkedFiles::default()
        };
        for entry in self.linked_entries()? {
            let InodePayload::Dir { children_blake3 } = &entry.payload else {
                if entry.name == LINKED_HEAD {
                    linked.head =
                        inline_text(entry).and_then(|text| Oid::new(text.trim_end()).ok());
                }
                continue;
            };
            match entry.name.as_str() {
                LINKED_ARTIFACTS => linked.artifacts = Some(*children_blake3),
                LINKED_REPO => {
                    for (path, entry) in self.files_below(children_blake3)? {
                        if is_file(entry) {
                            linked.add(path, entry);
                        }
                    }
                }
                _ => {}
            }
        }
        // The index of a pack that is not there is of no use.
        linked.packs.retain(|_, pack| Some(pack.pack) != pack.index);
        Ok(linked)
    }
}

impl<'a> LinkedFiles<'a> {
    /// Add a file by its path below `repo/`. Files are added in byte order of their paths, so the
    /// index of a pack comes before the pack.
    fn add(&mut self, path: String, entry: &'a InodeEntry) {
        match classify_repo_path(&path) {
            RepoPath::GitObject(oid) => {
                self.objects.insert(oid, entry);
            }
            RepoPath::GitPack { id, part } => {
                let index = self.packs.get(&id).and_then(|known| known.index);
                let index = match part {
                    PackPart::Index => Some(entry),
                    PackPart::Pack => index,
                    PackPart::Reverse => return,
                };
                self.packs
                    .insert(id, ContributedPack { pack: entry, index });
            }
            RepoPath::PackedRefs => self.refs = Some(entry),
            RepoPath::JjObject | RepoPath::JjTableHead(_) => {
                self.operations.insert(path, entry);
            }
            RepoPath::JjOperationHead(id) => {
                self.operation_heads.insert(id);
            }
            RepoPath::GitRef(_)
            | RepoPath::GitConfig
            | RepoPath::Worktree { .. }
            | RepoPath::Pointer
            | RepoPath::HostLocal => {}
        }
    }
}

/// Branches of a host as a contribution holds them, and what is left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContributedBranches {
    /// Branches by their full name.
    pub branches: BTreeMap<RefName, Oid>,
    /// Refs that `jj` has set to keep its commits. Its operations name commits that no branch
    /// leads to, and without all of them `jj` cannot open the repository.
    pub kept: BTreeMap<RefName, Oid>,
    /// Tags and remote-tracking refs. Operations of `jj` name them, and `jj` takes one that is
    /// missing for deleted. They are only for the next holder of the workspace, and never shown.
    pub passed_on: BTreeMap<RefName, Oid>,
    /// Refs that stay on this host: a stash, notes, other refs, and branches whose name is taken
    /// by the workspace's current commit. What a fetch or `jj` can make again is not listed.
    pub left_out: BTreeSet<String>,
}

/// Hex digits of a commit in the name of a branch that stands for one side of a conflict.
const CONFLICT_HEX_LEN: usize = 8;

impl ContributedBranches {
    /// Everything that is only for the next holder of the workspace.
    #[must_use]
    pub fn for_next_holder(&self) -> BTreeMap<RefName, Oid> {
        let refs = self.kept.iter().chain(&self.passed_on);
        refs.map(|(name, oid)| (name.clone(), *oid)).collect()
    }

    /// The tags among the refs for the next holder.
    pub fn tags(&self) -> impl Iterator<Item = (&RefName, Oid)> {
        let tags = self.passed_on.iter().filter(|(name, _)| is_tag(name));
        tags.map(|(name, oid)| (name, *oid))
    }

    /// Leave out the refs for the next holder whose object is one of `missing`, because that
    /// cannot be contributed. A fetch makes a remote-tracking ref again, so only tags are listed.
    pub fn leave_out_missing(&mut self, missing: &BTreeSet<Oid>) {
        let (gone, there) = std::mem::take(&mut self.passed_on)
            .into_iter()
            .partition(|(_, oid)| missing.contains(oid));
        self.passed_on = there;
        let gone: BTreeMap<RefName, Oid> = gone;
        let tags = gone.keys().filter(|name| is_tag(name));
        self.left_out.extend(tags.map(ToString::to_string));
    }

    /// Add bookmarks of `jj`, which a repository need not have as branches. A bookmark with
    /// another commit than the branch of its name, or with several, is added under more names.
    pub fn add_bookmarks<'a>(&mut self, bookmarks: impl IntoIterator<Item = (&'a str, Oid)>) {
        for (bookmark, oid) in bookmarks {
            let full = format!("refs/heads/{bookmark}");
            let name = RefName::new(full.as_str()).ok();
            let Some(name) = name.filter(|_| !is_taken(bookmark)) else {
                self.left_out.insert(full);
                continue;
            };
            let is_there = |name: &RefName| self.branches.get(name) == Some(&oid);
            if is_there(&name) {
                continue;
            }
            let is_free = |name: &RefName| {
                !self.branches.contains_key(name) && !clashes(&self.branches, name.as_str())
            };
            let commit = &oid.to_string()[..CONFLICT_HEX_LEN];
            let other = copy_ref("refs/heads", bookmark, &format!("-{commit}"));
            if is_free(&name) {
                self.branches.insert(name, oid);
            } else if is_free(&other) {
                self.branches.insert(other, oid);
            } else if !is_there(&other) {
                self.left_out.insert(full);
            }
        }
    }
}

/// Whether the name below `refs/remotes/space/<ws>/` is the one of the current commit, or one that
/// Git cannot keep beside it.
fn is_taken(branch: &str) -> bool {
    let rest = branch.strip_prefix(SHOWN_HEAD);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether the ref is a tag.
pub(super) fn is_tag(name: &RefName) -> bool {
    name.as_str().starts_with(TAGS)
}

/// Whether a ref goes to the next holder of the workspace. A link such as `origin/HEAD` would
/// become a ref that no fetch moves, so it does not.
fn is_passed_on(name: &RefName, value: &RefValue) -> bool {
    is_tag(name) || value.oid().is_some() && name.as_str().starts_with(REMOTES)
}

/// Choose from the refs of this host, as [`super::read_refs`] returns them, those that a workspace
/// contributes.
#[must_use]
pub fn contributed_branches(files: &RefFiles) -> ContributedBranches {
    let mut found = ContributedBranches::default();
    let can_be_made_again = |name: &str| {
        let dirs = [REMOTES, "refs/jj/"];
        name == "HEAD" || dirs.iter().any(|dir| name.starts_with(dir))
    };
    for (name, value) in &files.refs {
        let branch = name.branch().filter(|branch| !is_taken(branch));
        let kept = name.as_str().strip_prefix(JJ_KEPT);
        match (branch, resolve(&files.refs, value)) {
            (Some(_), Some(oid)) => {
                found.branches.insert(name.clone(), oid);
            }
            (None, Some(oid)) if kept.is_some_and(|commit| *commit == oid.to_string()) => {
                found.kept.insert(name.clone(), oid);
            }
            (None, Some(oid)) if is_passed_on(name, value) => {
                found.passed_on.insert(name.clone(), oid);
            }
            _ if can_be_made_again(name.as_str()) => {}
            _ => {
                found.left_out.insert(name.to_string());
            }
        }
    }
    let skipped = files.skipped.iter().map(RefName::to_string);
    found.left_out.extend(skipped);
    found.left_out.extend(files.unreadable.iter().cloned());
    assert!(found.branches.keys().all(|name| name.branch().is_some()));
    let mut others = found.kept.keys().chain(found.passed_on.keys());
    assert!(others.all(|name| name.branch().is_none()));
    found
}

/// The refs below `refs/remotes/space/<place>/` for a contribution, by their full names. The place
/// is the name of the workspace or of the quarantine that has it. Branches for which Git can hold
/// no ref there are left out, and returned beside them.
#[must_use]
pub fn shown_refs(
    place: &impl std::fmt::Display,
    head: Option<Oid>,
    branches: &BTreeMap<RefName, Oid>,
) -> (BTreeMap<RefName, Oid>, BTreeSet<String>) {
    let (mut shown, mut left_out) = (BTreeMap::new(), BTreeSet::new());
    if let Some(head) = head {
        let name = format!("{MANAGED_REMOTE}/{place}/{SHOWN_HEAD}");
        shown.insert(RefName::unchecked(name), head);
    }
    for (name, oid) in branches {
        let below = name.branch().filter(|branch| !is_taken(branch));
        let full = below.map(|branch| format!("{MANAGED_REMOTE}/{place}/{branch}"));
        let full = full.and_then(|full| RefName::new(full).ok());
        if let Some(full) = full.filter(|full| !clashes(&shown, full.as_str())) {
            shown.insert(full, *oid);
        } else {
            left_out.insert(name.to_string());
        }
    }
    assert!(shown
        .keys()
        .all(|name| name.class() == super::RefClass::Managed));
    (shown, left_out)
}

/// Write contributed branches in the format of `packed-refs`. Equal sets give equal bytes.
pub fn encode_branches(branches: &BTreeMap<RefName, Oid>) -> Result<String> {
    let refs = branches.iter();
    let refs = refs.map(|(name, oid)| (name.clone(), RefValue::Oid(*oid)));
    let stored = super::encode_refs(&refs.collect::<RefMap>())?;
    assert!(stored.beside.is_empty());
    Ok(stored.packed)
}

#[cfg(test)]
mod tests;

//! Tries whether `jj` can use operations of other hosts, before a user's command has to.
//!
//! `jj` merges the operations of several heads in whichever command comes next. If they rewrote
//! commits in opposite ways, it stops with an internal error, and then no command works in the
//! repository any more. So the merge is tried in a copy first. The copy only has links to the
//! operations and tables, and an empty Git repository that finds the objects of the real one, so
//! that whatever `jj` writes ends with it.

use super::{
    apply::Applier,
    repository::{files_below, RepoFiles, SmallFiles},
};
use space_core::{Result, SpaceError};
use space_nfs::{storage::StoreView, SpaceVfs};
use std::{
    collections::BTreeSet,
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const JJ_REPO: &str = ".jj/repo";
/// Name of the workspace of the copy, which no operation knows.
const WORKSPACE: &str = "kleya-trial";
/// Files that say which form each store has.
const TYPES: [&str; 5] = [
    "store/type",
    "op_store/type",
    "op_heads/type",
    "index/type",
    "submodule_store/type",
];
/// Directories whose files the copy has links to.
const LINKED: [&str; 3] = ["op_store/", "store/extra/", "index/"];

/// One attempt to open the repository with a set of heads.
pub(crate) struct Trial<'a> {
    applier: &'a Applier,
    view: StoreView,
    heads: BTreeSet<String>,
    dir: PathBuf,
}

/// Removes a directory with everything in it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // What stays is removed before the next trial.
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The file `checkout` of a workspace at `operation`: both fields are strings with their length.
fn checkout(operation: &str) -> Result<Vec<u8>> {
    let mut content = Vec::new();
    let id = decode_hex(operation)?;
    for (field, value) in [(0x12_u8, id.as_slice()), (0x1a, WORKSPACE.as_bytes())] {
        let len = u8::try_from(value.len()).ok().filter(|len| *len < 0x80);
        let len = len.ok_or_else(|| SpaceError::Validation {
            reason: "the ID of a jj operation is too long".into(),
        })?;
        content.extend([field, len]);
        content.extend(value);
    }
    Ok(content)
}

fn decode_hex(digits: &str) -> Result<Vec<u8>> {
    let invalid = || SpaceError::Validation {
        reason: format!("'{digits}' is not the ID of a jj operation"),
    };
    if !digits.is_ascii() || !digits.len().is_multiple_of(2) {
        return Err(invalid());
    }
    let pairs = (0..digits.len()).step_by(2);
    let bytes = pairs.map(|at| u8::from_str_radix(&digits[at..at + 2], 16));
    bytes
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| invalid())
}

fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, content)
}

impl<'a> Trial<'a> {
    pub(crate) fn new(applier: &'a Applier, view: StoreView, heads: BTreeSet<String>) -> Self {
        let dir = applier.scratch.join("jj-trial");
        Self {
            applier,
            view,
            heads,
            dir,
        }
    }

    /// Have `jj` load the heads, and merge them if there are several. The inner error is what it
    /// says if it cannot.
    pub(crate) async fn run(self) -> Result<std::result::Result<(), String>> {
        assert!(!self.heads.is_empty(), "there is nothing to try");
        let Self {
            applier,
            view,
            heads,
            dir,
        } = self;
        let mountpoint = applier.tools.mountpoint().to_owned();
        let of = dir.clone();
        let copied = applier.blocking(move |vfs| copy(vfs, &view, &heads, &of, &mountpoint));
        let _scratch = Scratch(dir.clone());
        copied.await?;
        applier.tools.opens_in_jj(&dir).await
    }
}

fn copy(
    vfs: &SpaceVfs,
    view: &StoreView,
    heads: &BTreeSet<String>,
    dir: &Path,
    mountpoint: &Path,
) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    let repo = dir.join(JJ_REPO);
    let small = SmallFiles { vfs, view };
    let files: RepoFiles = files_below(&small, JJ_REPO)?;
    for (path, inode) in &files {
        let name = path.strip_prefix(".jj/repo/").unwrap_or(path);
        if TYPES.contains(&name) {
            write(&repo.join(name), &small.read(path, inode)?)?;
        } else if LINKED.iter().any(|dir| name.starts_with(dir)) {
            let place = repo.join(name);
            place.parent().map_or(Ok(()), fs::create_dir_all)?;
            symlink(mountpoint.join("repo").join(path), place)?;
        }
    }
    for head in heads {
        write(&repo.join("op_heads/heads").join(head), b"")?;
    }
    let git = dir.join("git");
    let objects = mountpoint.join("repo/.git/objects");
    let alternates = format!("{}\n", objects.display());
    write(&git.join("objects/info/alternates"), alternates.as_bytes())?;
    fs::create_dir_all(git.join("refs"))?;
    write(&git.join("HEAD"), b"ref: refs/heads/main\n")?;
    write(
        &git.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
    )?;
    let target = git.display().to_string();
    write(&repo.join("store/git_target"), target.as_bytes())?;
    let copy = dir.join(".jj/working_copy");
    write(&copy.join("type"), b"local")?;
    let first = heads.first().map_or("", String::as_str);
    write(&copy.join("checkout"), &checkout(first)?)?;
    Ok(())
}

//! The revision of the checkout a binary is built from, and the files that
//! tell when it has changed. `build.rs` uses this, and
//! `tests/build_revision.rs` runs it against repositories made for the test.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// The parts of the checkout that a binary is built from.
pub const SOURCES: [&str; 3] = ["crates", "Cargo.toml", "Cargo.lock"];

/// A checkout of this repository.
pub struct Checkout {
    /// The commit, with `-dirty` when the sources differ from it.
    pub revision: String,
    /// Files of the repository that change when the revision may have.
    pub watch: Vec<PathBuf>,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    // A hook or a wrapper may point git at a repository of its choosing.
    // The one that counts is the one these sources are in.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    // Only reading: `git status` otherwise rewrites the index it has just
    // refreshed, which is one of the watched files, and the next build
    // would run this again for nothing.
    command.arg("--no-optional-locks").arg("-C").arg(root);
    let out = command.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned())
}

fn path(root: &Path, name: &str) -> Option<PathBuf> {
    Some(root.join(git(root, &["rev-parse", "--git-path", name])?))
}

/// Cargo runs the build script again when one of these changes, and on
/// every build when one of them does not exist, which rebuilds the crate
/// each time. So a file is named only while it exists, unless leaving it
/// out could let a new commit go unseen.
///
/// `HEAD` and `index` exist in every checkout. `packed-refs` exists only
/// once refs have been packed, and from then a branch has no file of its
/// own until its next commit. That commit also adds a line to the log of
/// `HEAD`. Where there is no such log the branch is named even while it has
/// no file.
fn watched(root: &Path) -> Vec<PathBuf> {
    let mut watch = Vec::new();
    for name in ["HEAD", "index"] {
        watch.extend(path(root, name));
    }
    let log = path(root, "logs/HEAD").filter(|log| log.exists());
    watch.extend(path(root, "packed-refs").filter(|packed| packed.exists()));
    let branch = git(root, &["symbolic-ref", "-q", "HEAD"]).and_then(|name| path(root, &name));
    watch.extend(branch.filter(|branch| branch.exists() || log.is_none()));
    watch.extend(log);
    watch
}

/// The commit of this checkout. Sources unpacked inside some other
/// repository are not at that repository's commit.
pub fn commit(root: &Path) -> Option<Checkout> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    if top.canonicalize().ok()? != root.canonicalize().ok()? {
        return None;
    }
    let hash = git(root, &["rev-parse", "--short=12", "HEAD"])?;
    // Asked for by name, so that a setting of whoever builds cannot hide a
    // source git has not been told of.
    let mut status = vec!["status", "--porcelain", "--untracked-files=normal", "--"];
    status.extend(SOURCES);
    let dirty = git(root, &status).is_none_or(|changed| !changed.is_empty());
    Some(Checkout {
        revision: if dirty { format!("{hash}-dirty") } else { hash },
        watch: watched(root),
    })
}

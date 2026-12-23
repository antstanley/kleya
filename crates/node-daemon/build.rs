//! Embed `KLEYA_REVISION` and `KLEYA_TARGET` for `kleya-noded revision` and `kleya/node/1` checks.
#![allow(clippy::print_stdout)] // Cargo reads what a build script prints.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

const SOURCES: [&str; 3] = ["crates", "Cargo.toml", "Cargo.lock"];

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command.arg("--no-optional-locks").arg("-C").arg(root);
    let out = command.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned())
}

fn commit_revision(root: &Path) -> Option<String> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    if top.canonicalize().ok()? != root.canonicalize().ok()? {
        return None;
    }
    let hash = git(root, &["rev-parse", "--short=12", "HEAD"])?;
    let mut status = vec!["status", "--porcelain", "--untracked-files=normal", "--"];
    status.extend(SOURCES);
    let dirty = git(root, &status).is_none_or(|changed| !changed.is_empty());
    Some(if dirty { format!("{hash}-dirty") } else { hash })
}

fn main() {
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for source in SOURCES {
        println!("cargo:rerun-if-changed={}", root.join(source).display());
    }
    let revision = commit_revision(&root).unwrap_or(version);
    println!("cargo:rustc-env=KLEYA_REVISION={revision}");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=KLEYA_TARGET={target}");
}

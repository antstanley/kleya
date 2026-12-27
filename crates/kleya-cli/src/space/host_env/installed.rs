//! What to tell about packages that are installed in a workspace already.
//!
//! pnpm and uv delete what they have installed in another way before, and not every version says
//! so. A user must hear of it before.

use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::Read as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

/// Largest record that pnpm keeps of what it has installed. It grows with the packages.
const RECORD_BYTES_MAX: u64 = 16 * 1024 * 1024;
/// Directories that a line names.
const NAMED_MAX: usize = 3;

/// Which tools will install outside the mount.
#[derive(Debug, Default)]
pub(super) struct Moves {
    pub(super) pnpm: bool,
    pub(super) uv: bool,
    /// Projects that keep the environment of uv, by a setting of their own.
    pub(super) kept: BTreeSet<PathBuf>,
    /// The user does so for all.
    pub(super) keeps_all: bool,
}

/// How a directory of packages stands to the directory for host files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// There is none, or one that is in order, or that no tool will touch.
    Fine,
    /// It is in the mount, and the next install deletes it.
    InMount,
    /// It has links to packages that are gone.
    Dead,
}

/// `node_modules/.modules.yaml`, as far as it matters.
#[derive(Deserialize)]
struct Record {
    #[serde(rename = "storeDir")]
    store_dir: Option<PathBuf>,
}

/// Where the packages of `node_modules` come from. `None` if pnpm has not made it, and an empty
/// path if that cannot be told.
fn store_of(modules: &Path) -> Option<PathBuf> {
    if !fs::symlink_metadata(modules).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let mut options = OpenOptions::new();
    let flags = nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY;
    let file = options.read(true).custom_flags(flags);
    let file = file.open(modules.join(".modules.yaml")).ok()?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut text = String::new();
    let read = file.take(RECORD_BYTES_MAX).read_to_string(&mut text);
    let record: Option<Record> = read.ok().and_then(|_| serde_saphyr::from_str(&text).ok());
    Some(
        record
            .and_then(|record| record.store_dir)
            .unwrap_or_default(),
    )
}

fn state_of_pnpm(place: &Path, host: &Path) -> State {
    let own = host.join("pnpm");
    match store_of(&place.join("node_modules")) {
        Some(store) if !store.starts_with(&own) => State::InMount,
        Some(store) if !store.exists() => State::Dead,
        _ => State::Fine,
    }
}

fn state_of_uv(place: &Path, host: &Path) -> State {
    let venv = place.join(".venv");
    match fs::read_link(&venv) {
        Ok(target) if target.starts_with(host) && !target.exists() => State::Dead,
        // uv deletes only what is an environment.
        Err(_) if venv.join("pyvenv.cfg").is_file() => State::InMount,
        _ => State::Fine,
    }
}

/// Name some of `places`, from the root of the workspace on.
fn named(root: &Path, places: &[&PathBuf], entry: &str) -> String {
    let shown = places.iter().take(NAMED_MAX).map(|place| {
        let place = place.strip_prefix(root).unwrap_or(place);
        format!("'{}'", place.join(entry).display())
    });
    let shown: Vec<String> = shown.collect();
    let more = places.len() - shown.len();
    let shown = shown.join(", ");
    if more == 0 {
        shown
    } else {
        format!("{shown} and {more} more")
    }
}

/// Lines about the packages in `places` of the workspace `root`, if they will be deleted or are
/// gone.
pub(super) fn notes(
    root: &Path,
    places: &BTreeSet<PathBuf>,
    host: &Path,
    moves: &Moves,
) -> Vec<String> {
    let with = |state: State, of: &dyn Fn(&Path) -> State| -> Vec<&PathBuf> {
        places.iter().filter(|place| of(place) == state).collect()
    };
    let of_pnpm = |place: &Path| {
        let is_moved = moves.pnpm;
        if is_moved {
            state_of_pnpm(place, host)
        } else {
            State::Fine
        }
    };
    let of_uv = |place: &Path| {
        let is_moved = moves.uv && !moves.keeps_all && !moves.kept.contains(place);
        if is_moved {
            state_of_uv(place, host)
        } else {
            State::Fine
        }
    };
    let mut lines = Vec::new();
    let old = with(State::InMount, &of_pnpm);
    if !old.is_empty() {
        lines.push(format!(
            "{} is in the mount: the next install with pnpm 11 or later deletes it with everything \
             in it, and puts the packages outside; to keep it, use --no-host-files or set \
             virtualStoreType: project in pnpm-workspace.yaml",
            named(root, &old, "node_modules")
        ));
    }
    let old = with(State::InMount, &of_uv);
    if !old.is_empty() {
        lines.push(format!(
            "{} is in the mount: the next uv sync or uv run deletes it with everything in it, and \
             makes the environment outside; to keep it, use --no-host-files or set \
             preview-features = [] under [tool.uv] in pyproject.toml",
            named(root, &old, ".venv")
        ));
    }
    let dead = with(State::Dead, &of_pnpm);
    if !dead.is_empty() {
        lines.push(format!(
            "the packages of {} are gone, as after an unmount; delete it and run pnpm install",
            named(root, &dead, "node_modules")
        ));
    }
    let dead = with(State::Dead, &of_uv);
    if !dead.is_empty() {
        lines.push(format!(
            "the environment of {} is gone, as after an unmount; uv sync makes it again",
            named(root, &dead, ".venv")
        ));
    }
    lines
}

#[cfg(test)]
mod tests;

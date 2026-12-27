//! What to tell about packages that are installed in a workspace already.
//!
//! pnpm and uv delete what they have installed in another way before, and not every version says
//! so. A user must hear of it before.

use super::settings::{Environment, Workspace};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Read as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Component, Path, PathBuf},
};

/// Largest record that pnpm keeps of what it has installed. It grows with the packages.
const RECORD_BYTES_MAX: u64 = 16 * 1024 * 1024;
/// Directories that a line names.
const NAMED_MAX: usize = 3;

/// Entries of `node_modules`, and of a scope in it, in which a link to a package is looked for.
const LINKS_MAX: usize = 64;

/// `nodeLinker` with which pnpm copies the packages into `node_modules`.
const HOISTED: &str = "hoisted";

/// Which tools will install outside the mount.
#[derive(Debug, Default)]
pub(super) struct Moves {
    pub(super) pnpm: bool,
    pub(super) uv: bool,
    /// Directories with a project that uv manages.
    pub(super) projects: BTreeSet<PathBuf>,
    /// The roots of workspaces of uv.
    pub(super) workspaces: BTreeMap<PathBuf, Workspace>,
    /// What the directories with settings for uv say about environments.
    pub(super) of_dirs: BTreeMap<PathBuf, Environment>,
    /// What the user says, where the project does not.
    pub(super) of_user: Environment,
    /// A variable keeps uv from making them outside.
    pub(super) keeps_all: bool,
}

impl Moves {
    /// Whether the project in `place` uses the environment of a root above it, so that uv leaves
    /// its own alone.
    fn is_member(&self, place: &Path) -> bool {
        let mut roots = place.ancestors();
        let root = roots.find_map(|dir| self.workspaces.get(dir).map(|found| (dir, found)));
        root.is_some_and(|(dir, workspace)| {
            // It is the root itself if nothing is left.
            place
                .strip_prefix(dir)
                .is_ok_and(|below| workspace.has(below))
        })
    }

    /// Whether uv makes the environment of the project in `place` outside.
    fn moves_venv(&self, place: &Path) -> bool {
        // uv takes the settings of the nearest directory that has some, and no others.
        let nearest = place.ancestors().find_map(|dir| self.of_dirs.get(dir));
        let project = nearest.copied().unwrap_or_default();
        let user = self.of_user;
        let is_outside = project.is_outside.or(user.is_outside);
        let is_without_cache = project.is_without_cache.or(user.is_without_cache);
        self.uv
            && !self.keeps_all
            && self.projects.contains(place)
            && !self.is_member(place)
            && is_outside.unwrap_or(true)
            && !is_without_cache.unwrap_or(false)
    }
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
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Record {
    store_dir: PathBuf,
    /// Relative to `node_modules`, if on the same disk.
    virtual_store_dir: PathBuf,
    /// `isolated` with links to the packages, or `hoisted` with the packages themselves.
    node_linker: String,
}

/// What pnpm says about `modules`. `None` if it has not made it, or if the record cannot be read.
/// pnpm then ends with an error and deletes nothing.
fn record_of(modules: &Path) -> Option<Record> {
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
    file.take(RECORD_BYTES_MAX).read_to_string(&mut text).ok()?;
    // pnpm writes JSON, for which the limits of a reader of YAML are too low in a large project.
    let record = serde_json::from_str(&text).ok();
    record.or_else(|| serde_saphyr::from_str(&text).ok())
}

/// Whether `path` is below `dir` as it is written.
fn is_plainly_below(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir) && !path.components().any(|part| part == Component::ParentDir)
}

/// Whether a link in `modules` leads to a package in the store `own` that is gone. All of them are
/// deleted together, so the first one tells.
fn has_dead_link(modules: &Path, own: &Path) -> bool {
    // Links are relative, so only the end of the path is sure to be in them.
    let end: PathBuf = own
        .iter()
        .skip(own.iter().count().saturating_sub(3))
        .collect();
    let Some(end) = end.to_str().filter(|end| !end.is_empty()) else {
        return false;
    };
    let below = |dir: &Path| {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.take(LINKS_MAX).map(|entry| entry.path())
    };
    let is_scope = |path: &Path| {
        let name = path.file_name().unwrap_or_default();
        name.as_encoded_bytes().starts_with(b"@")
            && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
    };
    // The packages of a scope have a directory of their own.
    let links = below(modules).flat_map(|path| {
        let packages = is_scope(&path).then(|| below(&path));
        packages.into_iter().flatten().chain([path])
    });
    let mut links = links.filter(|link| {
        let target = fs::read_link(link).ok();
        target.is_some_and(|target| target.to_string_lossy().contains(end))
    });
    links.next().is_some_and(|link| !link.exists())
}

fn state_of_pnpm(place: &Path, host: &Path) -> State {
    let own = host.join("pnpm");
    let modules = place.join("node_modules");
    let Some(record) = record_of(&modules) else {
        return State::Fine;
    };
    let packages = record.virtual_store_dir;
    let is_in_modules = matches!(packages.components().next(), Some(Component::Normal(_)));
    if !is_plainly_below(&record.store_dir, &own) || is_in_modules {
        State::InMount
    } else if record.node_linker == HOISTED {
        // The packages themselves are in the mount, and need no store.
        State::Fine
    } else if !record.store_dir.exists() || has_dead_link(&modules, &own) {
        State::Dead
    } else {
        State::Fine
    }
}

fn state_of_uv(place: &Path, host: &Path) -> State {
    let venv = place.join(".venv");
    match fs::read_link(&venv) {
        Ok(target) if is_plainly_below(&target, host) && !target.exists() => State::Dead,
        // uv deletes only what is an environment.
        Err(_) if fs::symlink_metadata(venv.join("pyvenv.cfg")).is_ok() => State::InMount,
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
        if moves.pnpm {
            state_of_pnpm(place, host)
        } else {
            State::Fine
        }
    };
    let of_uv = |place: &Path| {
        if moves.moves_venv(place) {
            state_of_uv(place, host)
        } else {
            State::Fine
        }
    };
    let mut lines = Vec::new();
    let old = with(State::InMount, &of_pnpm);
    if !old.is_empty() {
        // Not where the packages go: with `nodeLinker: hoisted` they are in the mount again.
        lines.push(format!(
            "{} is in the mount: the next install with pnpm 11 or later deletes it with everything \
             in it, and installs again; to keep it, use --no-host-files or set \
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

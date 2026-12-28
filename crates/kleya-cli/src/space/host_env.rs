//! The variables with which tools keep their files outside the mount, for `kleya space exec`.
//!
//! What the project and the user have set themselves stays in force: `09-host-files.md` has the
//! rules. When in doubt, a tool gets no settings and works as it does without Kleya.

use crate::{caller::Kleya, output};
use nix::sys::statvfs::statvfs;
use space_core::{
    limits::{DISK_RESERVE_BYTES_MAX, DISK_RESERVE_PERCENT},
    model::{HostFilesPlace, HostFilesTool, SpaceName, WorkspaceName},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

mod cargo;
mod installed;
mod look;
mod settings;

use look::{Look, Seen};

/// Directory for the host files of the workspace, for programs that want to use it.
const HOST_DIR: &str = "KLEYA_HOST_DIR";
/// Names of the variables that `exec` has set, for another `exec` inside.
const HOST_VARIABLES: &str = "KLEYA_HOST_VARIABLES";
const CONFIG_DIRS: &str = "XDG_CONFIG_DIRS";
/// What an unset or empty `XDG_CONFIG_DIRS` stands for.
const CONFIG_DIRS_DEFAULT: &str = "/etc/xdg";
const PNPM_STORE_TYPE: &str = "PNPM_CONFIG_VIRTUAL_STORE_TYPE";
const PNPM_STORE_DIR: &str = "PNPM_CONFIG_STORE_DIR";
/// `pnpm dlx` keeps links into the store there, so both must go together.
const PNPM_CACHE_DIR: &str = "PNPM_CONFIG_CACHE_DIR";
/// The variables that `exec` sets for pnpm.
const PNPM_OWN: [&str; 3] = [PNPM_STORE_TYPE, PNPM_STORE_DIR, PNPM_CACHE_DIR];
/// Where Cargo from 1.91 on keeps what a build needs and nobody asked for. An older one ignores it.
const CARGO_BUILD_DIR: &str = "CARGO_BUILD_BUILD_DIR";

/// Variables with which the caller decides about pnpm, which reads them in either case.
const PNPM_CHOICES: [&str; 6] = [
    PNPM_STORE_TYPE,
    PNPM_STORE_DIR,
    PNPM_CACHE_DIR,
    "PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE",
    "PNPM_CONFIG_GLOBAL_VIRTUAL_STORE_DIR",
    "PNPM_CONFIG_VIRTUAL_STORE_DIR",
];
/// Variables with which the caller decides about uv.
const UV_CHOICES: [&str; 5] = [
    "UV_PREVIEW",
    "UV_NO_PREVIEW",
    "UV_PREVIEW_FEATURES",
    "UV_CACHE_DIR",
    "UV_CONFIG_FILE",
];
/// Variables with which the caller decides about Cargo.
const CARGO_CHOICES: [&str; 3] = [
    CARGO_BUILD_DIR,
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_TARGET_DIR",
];

const MIB: u64 = 1024 * 1024;

type Variables = BTreeMap<OsString, OsString>;

/// What a program gets that differs from the environment of `kleya`: a value, or `None` for a
/// variable that it does not get.
pub(super) type Edits = BTreeMap<&'static str, Option<OsString>>;

/// Where a program runs.
pub(super) struct Site<'a> {
    pub(super) space: &'a SpaceName,
    pub(super) workspace: &'a WorkspaceName,
    pub(super) mountpoint: &'a Path,
    /// Directory in which it starts.
    pub(super) start: &'a Path,
}

/// The value of `name` that belongs to the directory `dir`, for a variable that `exec` sets whole.
fn own_value(name: &str, dir: &str) -> Option<OsString> {
    match name {
        PNPM_STORE_TYPE => Some("global".into()),
        PNPM_STORE_DIR => Some(format!("{dir}/pnpm").into()),
        PNPM_CACHE_DIR => Some(format!("{dir}/pnpm/cache").into()),
        // Cargo puts a hash of the path of `Cargo.toml` there, so that projects with crates of the
        // same name have their own files.
        CARGO_BUILD_DIR => Some(format!("{dir}/cargo/{{workspace-path-hash}}").into()),
        _ => None,
    }
}

/// The directory that `exec` adds to `XDG_CONFIG_DIRS`.
fn config_dir(dir: &str) -> PathBuf {
    Path::new(dir).join("config")
}

/// The directories for the configuration of the system, as a tool sees them. An empty entry names
/// none, and uv before 0.14 reads nothing after it.
fn config_dirs(variables: &Variables) -> OsString {
    let set = variables.get(OsStr::new(CONFIG_DIRS));
    let dirs = set.into_iter().flat_map(std::env::split_paths);
    let dirs = dirs.filter(|dir| !dir.as_os_str().is_empty());
    // They come from such a list, so they can be put into one again.
    let dirs = std::env::join_paths(dirs).unwrap_or_default();
    if dirs.is_empty() {
        CONFIG_DIRS_DEFAULT.into()
    } else {
        dirs
    }
}

/// Take back what an outer `exec` has set. A variable that has another value now was set by the
/// caller, and stays.
fn take_back(variables: &mut Variables) -> Edits {
    let mut edits = Edits::new();
    let mut take = |variables: &mut Variables, name: &'static str| {
        let value = variables.remove(OsStr::new(name));
        if value.is_some() {
            edits.insert(name, None);
        }
        value.and_then(|value| value.into_string().ok())
    };
    let dir = take(variables, HOST_DIR);
    let names = take(variables, HOST_VARIABLES);
    let (Some(dir), Some(names)) = (dir, names) else {
        return edits;
    };
    let names: BTreeSet<&str> = names.split(' ').collect();
    for name in PNPM_OWN.into_iter().chain([CARGO_BUILD_DIR]) {
        let own = own_value(name, &dir);
        if names.contains(name) && variables.get(OsStr::new(name)) == own.as_ref() {
            variables.remove(OsStr::new(name));
            edits.insert(name, None);
        }
    }
    let dirs = variables.get(OsStr::new(CONFIG_DIRS)).cloned();
    if let Some(dirs) = dirs.filter(|_| names.contains(CONFIG_DIRS)) {
        let own = config_dir(&dir);
        let others = std::env::split_paths(&dirs).filter(|entry| *entry != own);
        // They come from such a list, so they can be put into one again.
        let others = std::env::join_paths(others).unwrap_or_default();
        let others = Some(others).filter(|others| !others.is_empty());
        edits.insert(CONFIG_DIRS, others.clone());
        match others {
            Some(others) => variables.insert(CONFIG_DIRS.into(), others),
            None => variables.remove(OsStr::new(CONFIG_DIRS)),
        };
    }
    edits
}

/// Add the variables of the Space, which replace those of the caller.
fn add(of_space: &BTreeMap<String, String>, variables: &mut Variables, edits: &mut Edits) {
    for (name, value) in of_space {
        variables.insert(name.into(), value.into());
        edits.remove(name.as_str());
    }
}

/// Whether the caller has decided about `tool` with a variable.
fn is_chosen(tool: HostFilesTool, variables: &Variables) -> bool {
    let has = |name: &str| variables.contains_key(OsStr::new(name));
    match tool {
        HostFilesTool::Pnpm => variables.keys().any(|set| {
            let is = |name: &&str| set.eq_ignore_ascii_case(name);
            PNPM_CHOICES.iter().any(is)
        }),
        HostFilesTool::Uv => UV_CHOICES.iter().any(|name| has(name)),
        HostFilesTool::Cargo => CARGO_CHOICES.iter().any(|name| has(name)),
    }
}

/// What a program gets for the tools that nothing speaks against, and a line for each that is left
/// alone because of a doubt.
fn decide(
    dir: &str,
    wanted: &BTreeSet<HostFilesTool>,
    variables: &Variables,
    seen: &Seen,
) -> (Edits, Vec<String>) {
    let mut set = Edits::new();
    let mut notes = Vec::new();
    for tool in wanted {
        match seen.of(*tool) {
            look::Finding::Free => {}
            look::Finding::Choice => continue,
            look::Finding::Doubt(why) => {
                notes.push(format!("{tool} keeps its files in the mount: {why}"));
                continue;
            }
        }
        let whole: &[&'static str] = match tool {
            HostFilesTool::Pnpm => &PNPM_OWN,
            HostFilesTool::Cargo => &[CARGO_BUILD_DIR],
            HostFilesTool::Uv => {
                let mut dirs = config_dirs(variables);
                dirs.push(":");
                dirs.push(config_dir(dir));
                set.insert(CONFIG_DIRS, Some(dirs));
                &[]
            }
        };
        set.extend(whole.iter().map(|name| (*name, own_value(name, dir))));
    }
    let names: Vec<&str> = set.keys().copied().collect();
    let names = names.join(" ");
    set.insert(HOST_DIR, Some(dir.into()));
    if !names.is_empty() {
        set.insert(HOST_VARIABLES, Some(names.into()));
    }
    (set, notes)
}

/// The space that a volume of `total` bytes should have free.
fn reserve_of(total: u64) -> u64 {
    (total / 100 * DISK_RESERVE_PERCENT).min(DISK_RESERVE_BYTES_MAX)
}

/// A warning if the volume of `dir` has less than its reserve.
fn low_disk(dir: &str, space: &SpaceName, free: u64, total: u64) -> Option<String> {
    let reserve = reserve_of(total);
    (free < reserve).then(|| {
        format!(
            "the disk of '{dir}' has {} MiB free, less than the {} MiB that should be; to delete \
             the packages and build files outside the mount: {Kleya} space scratch clean {space} \
             --host-files",
            free / MIB,
            reserve / MIB
        )
    })
}

fn check_disk(dir: &str, space: &SpaceName) -> Option<String> {
    let stat = statvfs(dir).ok()?;
    // The types of the counts differ between systems.
    #[allow(clippy::useless_conversion)]
    let (free, total) = (u64::from(stat.blocks_available()), u64::from(stat.blocks()));
    let bytes = |blocks: u64| blocks.saturating_mul(stat.fragment_size());
    low_disk(dir, space, bytes(free), bytes(total))
}

/// Where Cargo keeps its build files with `edits`, if that is outside the mount.
pub(super) fn cargo_builds(edits: &Edits) -> Option<PathBuf> {
    let template = edits.get(CARGO_BUILD_DIR)?.as_ref()?;
    // The last part stands for a name that only Cargo knows.
    Path::new(template).parent().map(Path::to_path_buf)
}

/// Decide what the program at `site` gets, and tell the user what they have to know about it.
///
/// `place` is absent if host files are switched off or cannot be had. What an outer `exec` has set
/// is taken back then, too. The program also gets `of_space`, the variables of the Space, which
/// count like those of the caller.
pub(super) async fn prepare(
    place: Option<HostFilesPlace>,
    site: &Site<'_>,
    of_space: &BTreeMap<String, String>,
) -> Edits {
    let mut variables: Variables = std::env::vars_os().collect();
    let mut edits = take_back(&mut variables);
    add(of_space, &mut variables, &mut edits);
    let Some(place) = place else {
        return edits;
    };
    let Some(dir) = place.path else {
        let why = place.error.unwrap_or_default();
        output::hint(format_args!(
            "packages and build files go into the mount, because there is no directory for them \
             outside: {why}"
        ));
        return edits;
    };
    if place.created {
        output::hint(format_args!(
            "packages and build files of workspace '{}' that are kept outside the mount are in \
             '{dir}', which is not encrypted and is deleted when the Space is unmounted",
            site.workspace
        ));
    }
    let open = |tool: &HostFilesTool| place.tools.contains(tool) && !is_chosen(*tool, &variables);
    let wanted: BTreeSet<HostFilesTool> = HostFilesTool::ALL.into_iter().filter(open).collect();
    let look = Look::new(site, variables.clone());
    let seen = look.start(wanted.clone(), &dir).await;
    let (set, notes) = decide(&dir, &wanted, &variables, &seen);
    let disk = check_disk(&dir, site.space);
    for note in notes.into_iter().chain(seen.installed).chain(disk) {
        output::hint(note);
    }
    edits.extend(set);
    edits
}

#[cfg(test)]
mod tests;

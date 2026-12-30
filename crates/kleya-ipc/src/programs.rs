//! Which programs a daemon starts by name, such as `git`.
//!
//! A daemon keeps the `PATH` of whoever started it for as long as it runs. `npm run` and `direnv`
//! put directories of a project there, and what is in these comes from everybody who can push to
//! it. So a program counts only if nobody but this user and root can replace it, and if it is
//! neither in a project nor in a Space.

use kleya_core::limits::{PROGRAM_LINKS_MAX, SEARCH_PATH_DIRS_MAX, SEARCH_PATH_LOOK_MILLIS};
use std::{
    ffi::OsStr,
    fmt, fs, io,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

const LOOK_LIMIT: Duration = Duration::from_millis(SEARCH_PATH_LOOK_MILLIS);
const _: () = assert!(0 < SEARCH_PATH_LOOK_MILLIS && SEARCH_PATH_LOOK_MILLIS < 5_000);
const _: () = assert!(SEARCH_PATH_DIRS_MAX > 0 && PROGRAM_LINKS_MAX > 0);

/// Where users have programs, below their home directory or not. A service manager starts a daemon
/// without most of these in its `PATH`.
const USUAL_DIRS: [&str; 5] = [
    ".local/bin",
    ".cargo/bin",
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
];
/// The `PATH` of a daemon that was started without a directory that counts.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// What the root of a project has, or that of a Space.
const PROJECT_MARKS: [&str; 6] = [".git", ".jj", ".hg", ".envrc", "package.json", "repo/.git"];
/// Directories of the system that can be a repository. Homebrew is one.
const NO_PROJECTS: [&str; 5] = [
    "/",
    "/usr",
    "/usr/local",
    "/opt/homebrew",
    "/home/linuxbrew/.linuxbrew",
];
/// Where npm puts the programs that a project installs.
const NODE_MODULES: &str = "node_modules";

/// Why a program that is there does not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Somebody else can write to it, to its directory, or to one of a link on the way.
    Replaceable,
    /// It is in the project with this root.
    InProject(PathBuf),
    /// A link leads into the Space of this daemon, where other hosts can change it.
    InSpace,
}

/// Why no program can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotUsed {
    /// There is none.
    NotInstalled(String),
    /// The first one that was found, and why it does not count.
    Refused(PathBuf, Refusal),
}

impl fmt::Display for NotUsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (program, refusal) = match self {
            Self::NotInstalled(name) => return write!(f, "{name} is not installed"),
            Self::Refused(program, refusal) => (program.display(), refusal),
        };
        write!(f, "{program} is not used, because ")?;
        match refusal {
            Refusal::Replaceable => {
                f.write_str("other users can change it or a directory it is in")
            }
            Refusal::InProject(root) => write!(f, "it is in the project {}", root.display()),
            Refusal::InSpace => f.write_str("it is in the Space, where other hosts can change it"),
        }
    }
}

impl From<NotUsed> for io::Error {
    fn from(reason: NotUsed) -> Self {
        Self::new(io::ErrorKind::NotFound, reason.to_string())
    }
}

/// What decides whether a program is in a project or in the Space.
#[derive(Debug, Clone, Default)]
pub struct ProgramPlace {
    /// Home directory of the user who runs the daemon.
    pub home: Option<PathBuf>,
    /// Where the daemon has mounted its Space.
    pub mountpoint: Option<PathBuf>,
}

/// Directories of the `PATH` that [`keep_own_search_path`] has left out, and why.
static LEFT_OUT: OnceLock<Vec<(PathBuf, Refusal)>> = OnceLock::new();

/// Leave in the `PATH` of this process only directories whose programs a daemon may start.
///
/// This is also for programs that a library looks up, such as the `sh` with which the AWS SDK runs
/// a `credential_process`. One that is not there, or does not answer within
/// [`SEARCH_PATH_LOOK_MILLIS`], is left out as well.
///
/// Call it before other threads run.
pub fn keep_own_search_path(home: Option<PathBuf>) {
    let place = ProgramPlace {
        home,
        mountpoint: None,
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let (kept, left_out) = judge_all(&path, &place, LOOK_LIMIT);
    // An empty `PATH` would stand for the current directory.
    let kept = match std::env::join_paths(kept) {
        Ok(kept) if !kept.is_empty() => kept,
        _ => SYSTEM_PATH.into(),
    };
    std::env::set_var("PATH", kept);
    let _ = LEFT_OUT.set(left_out);
}

/// The directories of `path` that count, and those that do not.
fn judge_all(
    path: &OsStr,
    place: &ProgramPlace,
    limit: Duration,
) -> (Vec<PathBuf>, Vec<(PathBuf, Refusal)>) {
    let dirs = std::env::split_paths(path).filter(|dir| dir.is_absolute());
    let dirs: Vec<PathBuf> = dirs.take(SEARCH_PATH_DIRS_MAX).collect();
    let (tell, told) = mpsc::channel();
    // Each in a thread of its own, because one that hangs must not hide the others.
    for (number, dir) in dirs.iter().cloned().enumerate() {
        let (tell, place) = (tell.clone(), place.clone());
        let look = move || tell.send((number, judge_dir(&dir, &place)));
        let _ = std::thread::Builder::new().spawn(look);
    }
    drop(tell);
    let deadline = Instant::now() + limit;
    let mut answers = vec![None; dirs.len()];
    while let Ok((number, answer)) =
        told.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        answers[number] = answer;
    }
    let (mut kept, mut left_out) = (Vec::new(), Vec::new());
    for (dir, answer) in dirs.into_iter().zip(answers) {
        match answer {
            Some(Ok(())) => kept.push(dir),
            Some(Err(refusal)) => left_out.push((dir, refusal)),
            None => {}
        }
    }
    (kept, left_out)
}

/// Whether the programs in `dir` count, or `None` if it is not there.
fn judge_dir(dir: &Path, place: &ProgramPlace) -> Option<Result<(), Refusal>> {
    if let Some(root) = project_of(dir, place.home.as_deref()) {
        return Some(Err(Refusal::InProject(root)));
    }
    let found = dir.canonicalize().ok()?.metadata().ok()?;
    Some(if is_private(&found) {
        Ok(())
    } else {
        Err(Refusal::Replaceable)
    })
}

/// The program `name` in the `PATH` of this process, or else where users usually have programs.
///
/// This may wait for a disk, or for a mount that this process serves.
///
/// # Errors
///
/// Returns why there is none that counts.
pub fn find_program(name: &str, place: &ProgramPlace) -> Result<PathBuf, NotUsed> {
    assert!(!name.is_empty() && !name.contains('/'));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path).filter(|dir| dir.is_absolute());
    let home = place.home.as_deref().unwrap_or(Path::new("/nonexistent"));
    // This leaves an absolute directory as it is.
    let usual = USUAL_DIRS.iter().map(|dir| home.join(dir));
    let mut refused = None;
    for dir in on_path.chain(usual) {
        let program = dir.join(name);
        // Nothing is read in the Space: this process may be the one that has to answer.
        if place.is_in_space(&program) || !is_program(&program) {
            continue;
        }
        match judge(&program, place) {
            Ok(()) => return Ok(program),
            Err(refusal) => refused.get_or_insert((program, refusal)),
        };
    }
    let left_out = LEFT_OUT.get().into_iter().flatten();
    let mut left_out = left_out.map(|(dir, refusal)| (dir.join(name), refusal.clone()));
    // One that was left out came before what was found now, or nothing was found.
    let refused = left_out
        .find(|(program, _)| !place.is_in_space(program) && is_program(program))
        .or(refused);
    Err(refused.map_or_else(
        || NotUsed::NotInstalled(name.to_owned()),
        |(program, refusal)| NotUsed::Refused(program, refusal),
    ))
}

impl ProgramPlace {
    fn is_in_space(&self, path: &Path) -> bool {
        let mountpoint = self.mountpoint.as_ref();
        mountpoint.is_some_and(|mountpoint| path.starts_with(mountpoint))
    }
}

fn is_program(file: &Path) -> bool {
    let found = fs::metadata(file);
    found.is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

fn judge(program: &Path, place: &ProgramPlace) -> Result<(), Refusal> {
    let dir = program.parent().unwrap_or(program);
    if let Some(root) = project_of(dir, place.home.as_deref()) {
        return Err(Refusal::InProject(root));
    }
    judge_links(program, place)
}

/// The root of the project that `dir` is in.
///
/// Only the path itself counts, and not where a link leads: a user who links `~/.local/bin` into a
/// repository of dotfiles has chosen that. For the same reason, the home directory is no project,
/// and neither is a hidden directory in it, such as `~/.asdf`.
fn project_of(dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let is_root = |at: &Path| PROJECT_MARKS.iter().any(|mark| exists(&at.join(mark)));
    let is_known = |at: &Path| {
        let is_hidden = |name: &OsStr| name.as_encoded_bytes().starts_with(b".");
        let is_in_home = home.is_some() && at.parent() == home;
        NO_PROJECTS.iter().any(|known| at == Path::new(known))
            || Some(at) == home
            || (is_in_home && at.file_name().is_some_and(is_hidden))
    };
    let is_modules = |at: &&Path| at.file_name() == Some(OsStr::new(NODE_MODULES));
    if let Some(modules) = dir.ancestors().filter(is_modules).last() {
        return Some(modules.parent().unwrap_or(modules).to_owned());
    }
    let mut above = dir.ancestors().filter(|at| !is_known(at));
    above.find(|at| is_root(at)).map(Path::to_owned)
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Whether only this user and root can change `program`, by the rules for `bin_dir`. It can be a
/// link, as package managers make them. Then this holds for each link up to the file, because
/// whoever can replace one of them chooses the program.
fn judge_links(program: &Path, place: &ProgramPlace) -> Result<(), Refusal> {
    let mut at = program.to_owned();
    for _ in 0..=PROGRAM_LINKS_MAX {
        let dir = at.parent().and_then(|dir| dir.canonicalize().ok());
        let dir = dir.ok_or(Refusal::Replaceable)?;
        if place.is_in_space(&dir) {
            return Err(Refusal::InSpace);
        }
        if !dir.metadata().is_ok_and(|it| is_private(&it)) {
            return Err(Refusal::Replaceable);
        }
        let found = at.symlink_metadata().map_err(|_| Refusal::Replaceable)?;
        if !found.is_symlink() {
            let is_ours = found.is_file() && is_private(&found);
            return is_ours.then_some(()).ok_or(Refusal::Replaceable);
        }
        let target = at.read_link().map_err(|_| Refusal::Replaceable)?;
        at = dir.join(target);
    }
    Err(Refusal::Replaceable)
}

/// Whether only this user and root can write to what `found` is about.
fn is_private(found: &fs::Metadata) -> bool {
    let owner = (found.uid(), nix::unistd::geteuid().as_raw());
    let by_mode = |own_group| {
        let is_macos = cfg!(target_os = "macos");
        may_be_trusted(owner, (found.gid(), own_group), found.mode(), is_macos)
    };
    by_mode(false) || (by_mode(true) && is_own_group(found.gid()))
}

/// Whether nobody but this user is in `group`. Most Linux systems give each user such a group and
/// let it write to new files.
fn is_own_group(group: u32) -> bool {
    use nix::unistd::{geteuid, Gid, Group, User};
    let user = User::from_uid(geteuid()).ok().flatten();
    let group = Group::from_gid(Gid::from_raw(group)).ok().flatten();
    let (Some(user), Some(group)) = (user, group) else {
        return false;
    };
    group.name == user.name && group.mem.iter().all(|member| *member == user.name)
}

/// Homebrew lets the group `admin` write to its directories. On a Mac, whoever is in it can become
/// root, so it counts like root.
fn may_be_trusted(
    (owner, own): (u32, u32),
    (group, is_own_group): (u32, bool),
    mode: u32,
    is_macos: bool,
) -> bool {
    const ADMIN: u32 = 80;
    let is_owner_trusted = owner == own || owner == 0;
    let is_group_trusted = mode & 0o020 == 0 || is_own_group || (is_macos && group == ADMIN);
    is_owner_trusted && is_group_trusted && mode & 0o002 == 0
}

#[cfg(test)]
mod tests;

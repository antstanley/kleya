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

/// The `PATH` of a daemon that was started without a directory that counts.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// What the root of a project has.
const PROJECT_MARKS: [&str; 5] = [".git", ".jj", ".hg", ".envrc", "package.json"];
/// What the root of a Space has, all of it. A directory with only a repository `repo` is none.
const SPACE_MARKS: [&str; 2] = ["repo/.git", "ws"];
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
/// Where `kleya-spaced` keeps what programs install for the workspaces of a Space, such as an
/// environment of Python. Below it, each Space has a directory with its ID as the name.
const HOST_FILES: &str = "kleya/workspaces";
const SPACE_ID_DIGITS: usize = 64;
/// The group `admin` of macOS.
const ADMIN: u32 = 80;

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
    /// None was found, but this directory did not answer when the daemon was started.
    NoAnswer(String, PathBuf),
}

impl fmt::Display for NotUsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (program, refusal) = match self {
            Self::NotInstalled(name) => return write!(f, "{name} is not installed"),
            Self::NoAnswer(name, dir) => {
                return write!(
                    f,
                    "{name} was not found, and {} of the PATH did not answer when this daemon was \
                     started. Start it again once the directory can be read",
                    dir.display()
                )
            }
            Self::Refused(program, refusal) => (program, refusal),
        };
        write!(f, "{} is not used, because ", program.display())?;
        match refusal {
            Refusal::Replaceable => {
                f.write_str("other users can change it or a directory it is in")
            }
            Refusal::InProject(root) => write!(f, "it is in the project {}", root.display()),
            Refusal::InSpace => f.write_str("it is in the Space, where other hosts can change it"),
        }?;
        let name = program.file_name().unwrap_or_default().display();
        write!(
            f,
            ". Install {name} outside of projects, where only you can change it"
        )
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

/// What [`keep_own_search_path`] has left out of the `PATH`.
static LEFT_OUT: OnceLock<LeftOut> = OnceLock::new();

#[derive(Debug, Default)]
struct LeftOut {
    /// Directories whose programs do not count, and why.
    refused: Vec<(PathBuf, Refusal)>,
    /// Directories that have not answered in time. Looking into one can take forever.
    silent: Vec<PathBuf>,
}

/// Leave in the `PATH` of this process only directories whose programs a daemon may start.
///
/// This is also for programs that a library looks up, such as the `sh` with which the AWS SDK runs
/// a `credential_process`. One that is not there, or does not answer within
/// [`SEARCH_PATH_LOOK_MILLIS`], is left out as well. [`find_program`] tells of the latter.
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

/// The directories of `path` that count, and what is left out.
fn judge_all(path: &OsStr, place: &ProgramPlace, limit: Duration) -> (Vec<PathBuf>, LeftOut) {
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
        answers[number] = Some(answer);
    }
    let (mut kept, mut left_out) = (Vec::new(), LeftOut::default());
    for (dir, answer) in dirs.into_iter().zip(answers) {
        match answer {
            Some(Some(Ok(()))) => kept.push(dir),
            Some(Some(Err(refusal))) => left_out.refused.push((dir, refusal)),
            // It is not there.
            Some(None) => {}
            None => left_out.silent.push(dir),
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

/// The program `name` in the `PATH` of this process, or else in one of the `usual` directories,
/// which are relative to the home directory of the user or absolute.
///
/// This may wait for a disk, or for a mount that this process serves.
///
/// # Errors
///
/// Returns why there is none that counts.
pub fn find_program(name: &str, usual: &[&str], place: &ProgramPlace) -> Result<PathBuf, NotUsed> {
    assert!(!name.is_empty() && !name.contains('/'));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path).filter(|dir| dir.is_absolute());
    let home = place.home.as_deref().unwrap_or(Path::new("/nonexistent"));
    // This leaves an absolute directory as it is.
    let usual = usual.iter().map(|dir| home.join(dir));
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
    let left_out = LEFT_OUT.get();
    let dirs = left_out.into_iter().flat_map(|left_out| &left_out.refused);
    let mut programs = dirs.map(|(dir, refusal)| (dir.join(name), refusal.clone()));
    // One that was left out came before what was found now, or nothing was found.
    let refused = programs
        .find(|(program, _)| !place.is_in_space(program) && is_program(program))
        .or(refused);
    let silent = left_out.and_then(|left_out| left_out.silent.first());
    Err(match (refused, silent) {
        (Some((program, refusal)), _) => NotUsed::Refused(program, refusal),
        (None, Some(dir)) => NotUsed::NoAnswer(name.to_owned(), dir.clone()),
        (None, None) => NotUsed::NotInstalled(name.to_owned()),
    })
}

impl ProgramPlace {
    fn is_in_space(&self, path: &Path) -> bool {
        // Every path starts with an empty one, which stands for files that are nowhere yet.
        let mountpoint = self.mountpoint.as_ref();
        let mountpoint = mountpoint.filter(|at| !at.as_os_str().is_empty());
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

/// The root of the project or Space that `dir` is in.
///
/// Only the path itself counts, and not where a link leads: a user who links `~/.local/bin` into a
/// repository of dotfiles has chosen that. For the same reason, the home directory is no project,
/// and neither is a hidden directory in it, such as `~/.asdf`.
fn project_of(dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let is_modules = |at: &&Path| at.file_name() == Some(OsStr::new(NODE_MODULES));
    if let Some(modules) = dir.ancestors().filter(is_modules).last() {
        return Some(modules.parent().unwrap_or(modules).to_owned());
    }
    // The `PATH` can name the home directory by another path than `HOME`, if one has a link in it.
    let is_home = |at: &Path| home.is_some_and(|home| at == home || is_same_dir(at, home));
    let is_hidden_in_home = |at: &Path| {
        let is_hidden = |name: &OsStr| name.as_encoded_bytes().starts_with(b".");
        at.file_name().is_some_and(is_hidden) && at.parent().is_some_and(is_home)
    };
    let is_root = |at: &&Path| {
        let has = |mark: &&str| exists(&at.join(mark));
        let is_space = SPACE_MARKS.iter().all(has) || is_host_files(at);
        let is_project = PROJECT_MARKS.iter().any(has);
        let is_system = NO_PROJECTS.iter().any(|known| *at == Path::new(known));
        (is_space || (is_project && !is_hidden_in_home(at))) && !is_system && !is_home(at)
    };
    dir.ancestors().find(is_root).map(Path::to_owned)
}

/// Whether `at` has what programs have installed for the workspaces of one Space.
fn is_host_files(at: &Path) -> bool {
    let is_id = |name: &OsStr| {
        let name = name.as_encoded_bytes();
        name.len() == SPACE_ID_DIGITS && name.iter().all(u8::is_ascii_hexdigit)
    };
    at.file_name().is_some_and(is_id) && at.parent().is_some_and(|dir| dir.ends_with(HOST_FILES))
}

fn is_same_dir(one: &Path, other: &Path) -> bool {
    let of = |dir: &Path| dir.metadata().map(|found| (found.dev(), found.ino()));
    matches!((of(one), of(other)), (Ok(one), Ok(other)) if one == other)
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
    let is_macos = cfg!(target_os = "macos");
    let (owner, group) = (found.uid(), found.gid());
    let is_own = owner == nix::unistd::geteuid().as_raw() || owner == 0;
    // Groups are looked up only if they matter, because a directory service may have to answer.
    (is_own || (is_macos && is_administrator(owner)))
        && may_be_trusted(group, found.mode(), is_macos, is_own_group)
}

/// Whether `user` is in the group `admin` of a Mac. Homebrew belongs to whoever has installed it,
/// and other users of the Mac use it too.
fn is_administrator(user: u32) -> bool {
    use nix::unistd::{Gid, Group, Uid, User};
    let user = User::from_uid(Uid::from_raw(user)).ok().flatten();
    let group = Group::from_gid(Gid::from_raw(ADMIN)).ok().flatten();
    matches!((user, group), (Some(user), Some(group)) if group.mem.contains(&user.name))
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

/// Whether nobody but the owner and root can write to something of `group` with this `mode`.
///
/// Homebrew lets the group `admin` write to its directories. On a Mac, whoever is in it can become
/// root, so it counts like root.
fn may_be_trusted(group: u32, mode: u32, is_macos: bool, is_own: impl Fn(u32) -> bool) -> bool {
    let is_group_trusted = mode & 0o020 == 0 || (is_macos && group == ADMIN) || is_own(group);
    is_group_trusted && mode & 0o002 == 0
}

#[cfg(test)]
mod tests;

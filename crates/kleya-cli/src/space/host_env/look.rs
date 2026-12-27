//! The look at what the project, the user and the host have set for pnpm, uv and Cargo.
//!
//! The project comes from other hosts, so nothing in it is started, waited for or followed.

use super::{
    cargo::SCRIPT,
    config_dir, config_dirs,
    installed::{self, Moves},
    settings::{self, Environment, Said},
    Site, Variables, CARGO_BUILD_DIR, CONFIG_DIRS,
};
use crate::library::mounts;
use nix::libc::{O_NOCTTY, O_NOFOLLOW, O_NONBLOCK};
use space_core::{
    limits::{
        HOST_FILES_LOOK_TIMEOUT_MS, HOST_FILES_PROJECT_FILES_MAX, HOST_FILES_SETTINGS_BYTES_MAX,
    },
    model::{HostFilesTool, WorkspaceName},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    future::Future,
    io::{self, Read as _},
    os::unix::{
        ffi::OsStringExt as _,
        fs::{OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt as _, process::Command, sync::oneshot, try_join};

mod scripts;

const LOOK_TIMEOUT: Duration = Duration::from_millis(HOST_FILES_LOOK_TIMEOUT_MS);
/// Longest time to list the files that Git does not track, and then to read the build scripts. Only
/// Cargo needs them, so they must not use up the time for the other tools.
const NEW_FILES_TIMEOUT: Duration = Duration::from_millis(HOST_FILES_LOOK_TIMEOUT_MS / 4);
const SCRIPTS_TIMEOUT: Duration = Duration::from_millis(HOST_FILES_LOOK_TIMEOUT_MS / 2);
/// Time after the begin of the look at which the scripts must be read, however long the rest took.
const SCRIPTS_END: Duration = Duration::from_millis(HOST_FILES_LOOK_TIMEOUT_MS / 4 * 3);
const _: () = assert!(SCRIPTS_END.as_millis() < LOOK_TIMEOUT.as_millis());
/// Largest list of tracked files that is read: each one that counts, with a long path.
const LIST_BYTES_MAX: usize = 4 * HOST_FILES_PROJECT_FILES_MAX * 4096;
/// Directories with files of a tool in which to look for settings that are not tracked, and for
/// packages. With more, the tool is left alone, because one that is not looked at can have a
/// choice.
const PLACES_MAX: usize = 2 * HOST_FILES_PROJECT_FILES_MAX;
const VERSION_BYTES_MAX: usize = 1024;
/// First uv that reads the feature from the file of the system.
const UV_NEEDED: semver::Version = semver::Version::new(0, 11, 25);
/// Settings of uv for the whole host, which it reads if `XDG_CONFIG_DIRS` has none.
const UV_OF_HOST: &str = "/etc/uv/uv.toml";
/// The same file in one of these directories.
const UV_IN_CONFIG: &str = "uv/uv.toml";
const PNPM_SETTINGS: &str = "pnpm-workspace.yaml";
const UV_SETTINGS: &str = "uv.toml";
const UV_PROJECT: &str = "pyproject.toml";
const PNPM_LOCK: &str = "pnpm-lock.yaml";
const UV_LOCK: &str = "uv.lock";
/// Settings of Cargo in a directory. If both are there, it reads the one without an ending.
const CARGO_SETTINGS: [&str; 2] = [".cargo/config", ".cargo/config.toml"];
/// In the root of a project of Cargo, however many `Cargo.toml` there are below it.
const CARGO_LOCK: &str = "Cargo.lock";
/// It says which build scripts a crate has.
const CARGO_MANIFEST: &str = "Cargo.toml";
/// Links that lead from one to another before a program, as Linux allows.
const LINKS_MAX: usize = 40;
/// Directory with the host files of all Spaces. A project decides what is installed there.
const HOST_FILES: &str = "kleya/workspaces";
/// Where programs are started for a look. One that chooses among several versions of a tool can
/// take the choice, and even a path, from a file in the current directory, so that must not be in
/// the project.
const NEUTRAL_DIR: &str = "/";
/// Files that a project tracks and that matter here. The lock files show where it is installed or
/// built.
const TRACKED: [&str; 10] = [
    PNPM_SETTINGS,
    UV_SETTINGS,
    UV_PROJECT,
    PNPM_LOCK,
    UV_LOCK,
    CARGO_LOCK,
    CARGO_SETTINGS[0],
    CARGO_SETTINGS[1],
    CARGO_MANIFEST,
    SCRIPT,
];

/// Whether a tool can get settings. The greatest of several findings counts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Finding {
    /// Nothing speaks against it.
    Free,
    /// It is not known whether something does.
    Doubt(String),
    /// Somebody has decided.
    Choice,
}

/// Tracked files that show where a project of `tool` is.
const fn marks_of(tool: HostFilesTool) -> &'static [&'static str] {
    match tool {
        HostFilesTool::Pnpm => &[PNPM_SETTINGS, PNPM_LOCK],
        HostFilesTool::Uv => &[UV_SETTINGS, UV_PROJECT, UV_LOCK],
        HostFilesTool::Cargo => &[CARGO_LOCK],
    }
}

/// The result of a look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seen {
    pub(super) pnpm: Finding,
    pub(super) uv: Finding,
    pub(super) cargo: Finding,
    /// Lines about packages that are installed already.
    pub(super) installed: Vec<String>,
}

impl Seen {
    pub(super) fn of(&self, tool: HostFilesTool) -> Finding {
        match tool {
            HostFilesTool::Pnpm => self.pnpm.clone(),
            HostFilesTool::Uv => self.uv.clone(),
            HostFilesTool::Cargo => self.cargo.clone(),
        }
    }

    /// The same for each tool, and nothing about packages.
    fn all(finding: &Finding) -> Self {
        Self {
            pnpm: finding.clone(),
            uv: finding.clone(),
            cargo: finding.clone(),
            installed: Vec::new(),
        }
    }

    fn doubt(why: &str) -> Self {
        Self::all(&Finding::Doubt(why.to_owned()))
    }
}

/// Files of the project, as paths from its root on.
struct Listed {
    tracked: Vec<PathBuf>,
    /// Those for Cargo that Git does not track, or why it is not known which there are.
    untracked: Result<Vec<PathBuf>, String>,
}

/// What a look needs to know.
#[derive(Debug, Clone)]
pub(super) struct Look {
    mountpoint: PathBuf,
    workspace: WorkspaceName,
    start: PathBuf,
    /// The environment of the caller, without what an outer `exec` has set.
    variables: Variables,
    uv_of_host: PathBuf,
}

/// What a file has.
enum Content {
    Absent,
    Text(String),
    Refused(String),
}

/// Read a settings file. Only one of the user themselves may be a link, as tools that manage such
/// files make them.
fn read(path: &Path, is_link_allowed: bool) -> Content {
    let refused = |why: &str| Content::Refused(format!("'{}' {why}", path.display()));
    let follow = if is_link_allowed { 0 } else { O_NOFOLLOW };
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOCTTY | follow);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if is_absent(&err) => return Content::Absent,
        Err(err) if err.raw_os_error() == Some(nix::libc::ELOOP) => return refused("is a link"),
        Err(err) => return refused(&format!("cannot be read: {err}")),
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return refused("is not a regular file");
    }
    let mut text = String::new();
    let limit = HOST_FILES_SETTINGS_BYTES_MAX as u64;
    match file.take(limit + 1).read_to_string(&mut text) {
        Ok(bytes) if bytes > HOST_FILES_SETTINGS_BYTES_MAX => refused(&format!(
            "has more than {HOST_FILES_SETTINGS_BYTES_MAX} bytes"
        )),
        Ok(_) => Content::Text(text),
        Err(err) => refused(&format!("cannot be read: {err}")),
    }
}

/// Whether the directory `dir` below `root` is reached without a link, which could lead anywhere.
/// A missing one is no link.
fn is_without_links(root: &Path, dir: &Path) -> bool {
    let Ok(below) = dir.strip_prefix(root) else {
        return false;
    };
    let mut path = root.to_path_buf();
    below.components().all(|part| {
        path.push(part);
        let is_link = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
        matches!(part, Component::Normal(_)) && !is_link
    })
}

/// Whether `file` is only another name for the settings of Cargo beside it. Cargo recommends such a
/// link to whoever also uses a version before 1.39.
fn is_other_name(file: &Path) -> bool {
    let names = ["config", "config.toml"].map(OsStr::new);
    let is_named = |name: &OsStr| names.contains(&name);
    let target = std::fs::read_link(file).unwrap_or_default();
    file.file_name().is_some_and(is_named)
        && is_named(target.as_os_str())
        && file.file_name() != Some(target.as_os_str())
}

/// Whether uv takes `value` of a variable for yes.
fn is_yes(value: &OsStr) -> bool {
    let value = value.to_string_lossy().to_ascii_lowercase();
    matches!(&*value, "1" | "true" | "t" | "yes" | "y" | "on")
}

fn is_absent(err: &io::Error) -> bool {
    use io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// Do work that waits for a disk. A thread that waits for ever does not keep `kleya` from ending.
async fn on_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
    let (done, result) = oneshot::channel();
    std::thread::Builder::new().spawn(move || done.send(work()))?;
    result.await.map_err(io::Error::other)
}

/// What a program prints, if that is at most `limit` bytes and it succeeds.
async fn output_of(command: &mut Command, limit: usize) -> io::Result<Vec<u8>> {
    let command = command.stdin(Stdio::null()).stderr(Stdio::null());
    let mut child = command.stdout(Stdio::piped()).kill_on_drop(true).spawn()?;
    let stdout = child.stdout.take();
    let mut stdout = stdout
        .ok_or(io::ErrorKind::BrokenPipe)?
        .take(limit as u64 + 1);
    let mut bytes = Vec::new();
    stdout.read_to_end(&mut bytes).await?;
    if bytes.len() > limit {
        return Err(io::Error::other("it prints too much"));
    }
    let status = child.wait().await?;
    if status.success() {
        return Ok(bytes);
    }
    Err(io::Error::other(format!("it ended with {status}")))
}

/// The paths in a list with a zero after each. It comes from the repository, and must not lead out
/// of the workspace.
fn paths_in(list: &[u8]) -> Vec<PathBuf> {
    let paths = list
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty());
    let paths = paths.map(|path| PathBuf::from(OsString::from_vec(path.to_vec())));
    let is_inside = |path: &PathBuf| {
        let mut parts = path.components();
        parts.all(|part| matches!(part, Component::Normal(_)))
    };
    paths.filter(is_inside).collect()
}

/// Finish `looking` in the time that a look may take, or give `late`.
async fn in_time<T>(looking: impl Future<Output = T>, late: impl FnOnce() -> T) -> T {
    let done = tokio::time::timeout(LOOK_TIMEOUT, looking).await;
    done.unwrap_or_else(|_| late())
}

/// The programs of one name in the directories of `PATH`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Programs {
    /// Those that may be started, in their order.
    trusted: Vec<PathBuf>,
    /// One that may not, because another host or the project can have put it there.
    refused: Option<PathBuf>,
}

/// Find the programs called `name`. A relative directory of `path` is one below `current`, and
/// `places` are those from which nothing is started.
fn programs(name: &str, path: &OsStr, current: &Path, places: &[PathBuf]) -> Programs {
    let mut found = Programs::default();
    for dir in std::env::split_paths(path) {
        let program = current.join(&dir).join(name);
        if !is_program(&program) {
            continue;
        }
        if dir.is_absolute() && is_apart(&program, places) {
            found.trusted.push(program);
        } else {
            found.refused = Some(program);
        }
    }
    found
}

/// Whether `program` is outside of `places`, and so is each link on the way to it: whoever can
/// write one there chooses what is started.
fn is_apart(program: &Path, places: &[PathBuf]) -> bool {
    let is_in = |path: &Path| places.iter().any(|place| mounts::is_below(path, place));
    let mut path = program.to_path_buf();
    for _ in 0..LINKS_MAX {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let Ok(real_dir) = std::fs::canonicalize(dir) else {
            return false;
        };
        let real = real_dir.join(name);
        if is_in(&path) || is_in(&real) {
            return false;
        }
        match std::fs::read_link(&real) {
            Ok(target) => path = real_dir.join(target),
            // It is no link.
            Err(err) => return err.kind() == io::ErrorKind::InvalidInput,
        }
    }
    false
}

fn is_program(path: &Path) -> bool {
    let meta = std::fs::metadata(path);
    meta.is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The version in the answer to `uv --version`, such as `uv 0.11.25 (aarch64-apple-darwin)`.
fn version_in(answer: &[u8]) -> Option<semver::Version> {
    let text = std::str::from_utf8(answer).ok()?;
    let mut words = text.split_whitespace();
    (words.next()? == "uv").then_some(())?;
    semver::Version::parse(words.next()?).ok()
}

/// Whether every version is new enough. One that is not known is not.
fn judge_versions(versions: &[(PathBuf, Option<semver::Version>)]) -> Finding {
    for (program, version) in versions {
        let program = program.display();
        let why = match version {
            Some(version) if *version >= UV_NEEDED => continue,
            Some(version) => format!("'{program}' is version {version}, and {UV_NEEDED} is needed"),
            None => format!("'{program}' does not say which version it is"),
        };
        return Finding::Doubt(why);
    }
    Finding::Free
}

impl Look {
    pub(super) fn new(site: &Site<'_>, variables: Variables) -> Self {
        Self {
            mountpoint: site.mountpoint.to_path_buf(),
            workspace: site.workspace.clone(),
            start: site.start.to_path_buf(),
            variables,
            uv_of_host: UV_OF_HOST.into(),
        }
    }

    fn root(&self) -> PathBuf {
        self.mountpoint.join("ws").join(self.workspace.as_str())
    }

    fn variable(&self, name: &str) -> Option<&OsString> {
        let value = self.variables.get(OsStr::new(name));
        value.filter(|value| !value.is_empty())
    }

    /// Look for `wanted` tools, whose files would go to the directory `host`.
    pub(super) async fn start(self, wanted: BTreeSet<HostFilesTool>, host: &str) -> Seen {
        if wanted.is_empty() {
            return Seen::all(&Finding::Choice);
        }
        let host = PathBuf::from(host);
        let looking = async move { self.look(wanted, host).await };
        let late = || {
            Seen::doubt(&format!(
                "to look for settings of the project took longer than {} s",
                LOOK_TIMEOUT.as_secs()
            ))
        };
        in_time(looking, late).await
    }

    async fn look(self, wanted: BTreeSet<HostFilesTool>, host: PathBuf) -> Seen {
        let scripts_end = Instant::now() + SCRIPTS_END;
        let this = Arc::new(self);
        let path = this.variable("PATH").cloned().unwrap_or_default();
        let (current, mountpoint) = (this.start.clone(), this.mountpoint.clone());
        let mut above = host.ancestors();
        let installed = above.find(|dir| dir.ends_with(HOST_FILES)).unwrap_or(&host);
        let installed = installed.to_path_buf();
        let found = on_thread(move || {
            // Without a list of the mounts nothing is known to be safe.
            let mut places = mounts::of_spaces().map_err(|err| err.to_string())?;
            places.extend([mountpoint, installed]);
            let find = |name: &str| programs(name, &path, &current, &places);
            Ok::<_, String>([find("git"), find("jj"), find("uv")])
        });
        let [git, jj, uv] = match found.await {
            Ok(Ok(found)) => found,
            Ok(Err(why)) => return Seen::doubt(&why),
            Err(err) => return Seen::doubt(&err.to_string()),
        };
        let wants_uv = wanted.contains(&HostFilesTool::Uv);
        let versions = async {
            if wants_uv {
                Ok(this.versions(uv).await)
            } else {
                Ok(Finding::Choice)
            }
        };
        let untracked = async { Ok(this.untracked(&git, &wanted).await) };
        let listed = async { try_join!(this.tracked(&git, &jj), untracked) };
        let (versions, (tracked, untracked)) = match try_join!(versions, listed) {
            Ok(found) => found,
            Err(why) => return Seen::doubt(&why),
        };
        let listed = Listed { tracked, untracked };
        let judging = Arc::clone(&this);
        let judged =
            on_thread(move || judging.judge(&wanted, versions, &listed, &host, scripts_end));
        judged
            .await
            .unwrap_or_else(|err| Seen::doubt(&err.to_string()))
    }

    async fn versions(&self, programs: Programs) -> Finding {
        if let Some(refused) = programs.refused {
            return Finding::Doubt(format!(
                "PATH has '{}', which another host or the project can have put there",
                refused.display()
            ));
        }
        if programs.trusted.is_empty() {
            return Finding::Choice;
        }
        let mut versions = Vec::new();
        for program in programs.trusted {
            let mut command = Command::new(&program);
            command.arg("--version").current_dir(NEUTRAL_DIR);
            command.env("PWD", NEUTRAL_DIR);
            let answer = output_of(&mut command, VERSION_BYTES_MAX).await;
            versions.push((program, answer.ok().and_then(|answer| version_in(&answer))));
        }
        judge_versions(&versions)
    }

    /// Files called as in [`TRACKED`] that the workspace tracks, from its root on. None without a
    /// repository.
    ///
    /// The file `.git` of the workspace is not used. Another host can have written it, and it could
    /// name a repository whose settings start a program.
    async fn tracked(&self, git: &Programs, jj: &Programs) -> Result<Vec<PathBuf>, String> {
        let worktree = self.worktree();
        let jj_dir = self.root().join(".jj");
        let kinds = on_thread({
            let worktree = worktree.clone();
            move || (worktree.is_dir(), jj_dir.is_dir())
        });
        let (name, found) = match kinds.await.map_err(|err| err.to_string())? {
            (true, _) => ("git", git),
            (false, true) => ("jj", jj),
            (false, false) => return Ok(Vec::new()),
        };
        let unknown = |why: &str| format!("{name} does not list the files of the project: {why}");
        let program = found
            .trusted
            .first()
            .ok_or_else(|| unknown("it is not in PATH"))?;
        let mut command = self.list_with(program, (name == "git").then_some(&*worktree));
        let list = output_of(&mut command, LIST_BYTES_MAX).await;
        let list = list.map_err(|err| unknown(&err.to_string()))?;
        Ok(paths_in(&list))
    }

    /// Files for Cargo in the start directory and below it that Git neither tracks nor ignores.
    /// `jj` alone cannot tell them without a snapshot.
    async fn untracked(
        &self,
        git: &Programs,
        wanted: &BTreeSet<HostFilesTool>,
    ) -> Result<Vec<PathBuf>, String> {
        let worktree = self.worktree();
        let is_git = on_thread({
            let worktree = worktree.clone();
            move || worktree.is_dir()
        });
        let is_wanted = wanted.contains(&HostFilesTool::Cargo);
        let is_wanted = is_wanted && self.start.starts_with(self.root());
        let program = git.trusted.first().filter(|_| is_wanted);
        // Without the program there is no list of the tracked ones either, which is told.
        let (Some(program), true) = (program, is_git.await.unwrap_or_default()) else {
            return Ok(Vec::new());
        };
        let unknown = |why: &str| format!("git does not list the files that are new: {why}");
        let mut command = self.list_untracked_with(program, &worktree);
        let list = output_of(&mut command, LIST_BYTES_MAX);
        match tokio::time::timeout(NEW_FILES_TIMEOUT, list).await {
            Ok(Ok(list)) => Ok(paths_in(&list)),
            Ok(Err(err)) => Err(unknown(&err.to_string())),
            Err(_) => Err(unknown("it takes too long")),
        }
    }

    /// The data of Git for the workspace.
    fn worktree(&self) -> PathBuf {
        let worktrees = self.mountpoint.join("repo/.git/worktrees");
        worktrees.join(self.workspace.as_str())
    }

    /// The command that lists the files with Git, whose data for the workspace is in `worktree`, or
    /// else with `jj`.
    fn list_with(&self, program: &Path, worktree: Option<&Path>) -> Command {
        let mut command = self.quiet(program);
        if let Some(worktree) = worktree {
            let mut dir = OsString::from("--git-dir=");
            dir.push(worktree);
            command.arg("-C").arg(self.root()).arg(dir);
            command.args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--"]);
            command.args(TRACKED.map(|name| format!(":(top,glob)**/{name}")));
        } else {
            command.arg("-R").arg(self.root());
            command.args(["--ignore-working-copy", "--no-pager", "--color", "never"]);
            command.args(["file", "list", "-T", r#"path ++ "\0""#]);
            command.args(TRACKED.map(|name| format!("root-glob:\"**/{name}\"")));
        }
        command
    }

    /// The command that lists what is new in the start directory and below it. Git takes the
    /// rules for what is ignored also from the directories above.
    fn list_untracked_with(&self, program: &Path, worktree: &Path) -> Command {
        let option = |name: &str, value: &Path| {
            let mut option = OsString::from(name);
            option.push(value);
            option
        };
        let mut command = self.quiet(program);
        command.arg("-C").arg(&self.start);
        command.arg(option("--git-dir=", worktree));
        command.arg(option("--work-tree=", &self.root()));
        command.args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--others"]);
        command.args(["--exclude-standard", "--full-name", "--"]);
        command.args([CARGO_MANIFEST, SCRIPT].map(|name| format!(":(glob)**/{name}")));
        command
    }

    /// Git or `jj`, without what the caller or the repository could make it do.
    fn quiet(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command.current_dir(NEUTRAL_DIR).env("PWD", NEUTRAL_DIR);
        let of_git = |name: &&OsString| name.as_encoded_bytes().starts_with(b"GIT_");
        for variable in self.variables.keys().filter(of_git) {
            command.env_remove(variable);
        }
        // The repository can be one that lacks objects and names a program that is to fetch them.
        // Git before 2.44 knows only the second variable, which allows no way to fetch.
        command.env("GIT_NO_LAZY_FETCH", "1");
        command.env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    fn judge(
        &self,
        wanted: &BTreeSet<HostFilesTool>,
        versions: Finding,
        listed: &Listed,
        host: &Path,
        scripts_end: Instant,
    ) -> Seen {
        let tracked = &listed.tracked;
        let mut moves = Moves::default();
        let mut pnpm = Finding::Choice;
        if wanted.contains(&HostFilesTool::Pnpm) {
            pnpm = self.judge_files(HostFilesTool::Pnpm, tracked, &mut moves);
            moves.pnpm = pnpm == Finding::Free;
        }
        let mut uv = versions;
        if uv != Finding::Choice {
            uv = self.judge_uv(uv, tracked, host, &mut moves);
        }
        moves.uv = uv == Finding::Free;
        let mut cargo = Finding::Choice;
        if wanted.contains(&HostFilesTool::Cargo) {
            cargo = self.judge_cargo(listed, host, scripts_end);
        }
        let places = self.install_places(tracked);
        let installed = installed::notes(&self.root(), &places, host, &moves);
        Seen {
            pnpm,
            uv,
            cargo,
            installed,
        }
    }

    fn judge_cargo(&self, listed: &Listed, host: &Path, end: Instant) -> Finding {
        let tracked = &listed.tracked;
        let found = self.judge_files(HostFilesTool::Cargo, tracked, &mut Moves::default());
        if found != Finding::Free {
            return found;
        }
        let host = host.to_string_lossy();
        if host.contains(['{', '}']) {
            // Cargo ends with an error at one that is not part of a name that it knows.
            return Finding::Doubt(format!(
                "'{host}' has a brace, which means something else to Cargo"
            ));
        }
        match &listed.untracked {
            Ok(untracked) => {
                let all = [&**tracked, untracked].concat();
                self.judge_scripts(&all, end.min(Instant::now() + SCRIPTS_TIMEOUT))
            }
            Err(why) if self.has_crate(tracked) => Finding::Doubt(why.clone()),
            // Cargo is left alone too, but that is of no interest here.
            Err(_) => Finding::Choice,
        }
    }

    /// Whether the project has a crate, as far as that is known without a list of new files.
    fn has_crate(&self, tracked: &[PathBuf]) -> bool {
        let root = self.root();
        let mut above = self.start.ancestors().filter(|dir| dir.starts_with(&root));
        tracked.iter().any(|file| file.ends_with(CARGO_MANIFEST))
            || above.any(|dir| std::fs::symlink_metadata(dir.join(CARGO_MANIFEST)).is_ok())
    }

    /// The finding for uv, after that about its `versions`.
    fn judge_uv(
        &self,
        versions: Finding,
        tracked: &[PathBuf],
        host: &Path,
        moves: &mut Moves,
    ) -> Finding {
        let root = self.root();
        let files = self.files(HostFilesTool::Uv, tracked);
        let is_used = files.iter().any(|file| file.starts_with(&root));
        // A doubt about the version is of no interest to a project without uv.
        if self.has_host_settings() || (versions != Finding::Free && !is_used) {
            return Finding::Choice;
        }
        let host = host.to_string_lossy();
        let own = config_dir(&host).join(UV_IN_CONFIG);
        let mut found = versions.max(self.judge_files(HostFilesTool::Uv, tracked, moves));
        if !own.is_file() {
            // As with a daemon that does not write it yet.
            found = found.max(Finding::Doubt(format!("'{}' is missing", own.display())));
        }
        if host.contains(':') {
            found = found.max(Finding::Doubt(format!(
                "'{host}' has a colon, which cannot stand in {CONFIG_DIRS}"
            )));
        }
        let is_on = |name: &str| self.variable(name).is_some_and(|value| is_yes(value));
        moves.keeps_all = self.variable("UV_PROJECT_ENVIRONMENT").is_some()
            || is_on("UV_NO_CONFIG")
            || is_on("UV_NO_CACHE");
        found
    }

    /// Directories with projects of `tool`, as far as the tracked files tell. `None` if there are
    /// too many to look at.
    fn places(&self, tool: HostFilesTool, tracked: &[PathBuf]) -> Option<BTreeSet<PathBuf>> {
        let root = self.root();
        let is_mark = |file: &&PathBuf| marks_of(tool).iter().any(|name| file.ends_with(name));
        let marks = tracked.iter().filter(is_mark);
        let places = marks.filter_map(|file| file.parent());
        let places: BTreeSet<_> = places.map(|dir| root.join(dir)).collect();
        (places.len() <= PLACES_MAX).then_some(places)
    }

    /// Directories in which packages can be installed. Of a tool with too many of them there are
    /// none here, because it is left alone.
    fn install_places(&self, tracked: &[PathBuf]) -> BTreeSet<PathBuf> {
        let root = self.root();
        let above = self.start.ancestors().filter(|dir| dir.starts_with(&root));
        let tools = [HostFilesTool::Pnpm, HostFilesTool::Uv];
        let of_tools = tools.map(|tool| self.places(tool, tracked));
        let of_tools = of_tools.into_iter().flatten().flatten();
        let places = above.map(Path::to_path_buf).chain(of_tools);
        // Packages behind a link are not those of the project.
        let is_own = |dir: &PathBuf| is_without_links(&root, dir);
        places.filter(is_own).collect()
    }

    /// The settings files of projects for `tool`, whether or not they are there.
    fn files(&self, tool: HostFilesTool, all: &[PathBuf]) -> BTreeSet<PathBuf> {
        let names: &[&str] = match tool {
            HostFilesTool::Pnpm => &[PNPM_SETTINGS],
            HostFilesTool::Uv => &[UV_SETTINGS, UV_PROJECT],
            HostFilesTool::Cargo => &CARGO_SETTINGS,
        };
        let is_named = |file: &&PathBuf| names.iter().any(|name| file.ends_with(name));
        let root = self.root();
        let tracked = all.iter().filter(is_named).map(|file| root.join(file));
        let above = self.start.ancestors();
        // Beside a lock file there can be settings that are not tracked.
        // Settings of Cargo that are behind a link are a doubt, and are not left out here.
        let is_own = |dir: &PathBuf| tool == HostFilesTool::Cargo || is_without_links(&root, dir);
        let places = self.places(tool, all).unwrap_or_default();
        let places = places.into_iter().filter(is_own);
        let dirs = above.map(Path::to_path_buf).chain(places);
        let others = dirs.flat_map(|dir| names.iter().map(move |name| dir.join(name)));
        // Of these, only a file that is there counts for the limit.
        let others = others.filter(|file| std::fs::symlink_metadata(file).is_ok());
        let files = tracked.chain(others);
        files.filter(|file| !is_other_name(file)).collect()
    }

    /// What the files of projects and of the user say for `tool`.
    fn judge_files(&self, tool: HostFilesTool, tracked: &[PathBuf], moves: &mut Moves) -> Finding {
        if self.places(tool, tracked).is_none() {
            return Finding::Doubt(format!(
                "the project has more than {PLACES_MAX} directories with files of it"
            ));
        }
        let projects = self.files(tool, tracked);
        if projects.len() > HOST_FILES_PROJECT_FILES_MAX {
            return Finding::Doubt(format!(
                "the project has more than {HOST_FILES_PROJECT_FILES_MAX} settings files for it"
            ));
        }
        // Cargo reads `~/.cargo` also as a directory above a mount in the home directory. What is
        // there comes from no other host, and may be a link.
        let is_local =
            |file: &Path| tool == HostFilesTool::Cargo && !file.starts_with(&self.mountpoint);
        let projects = projects.into_iter().map(|file| {
            let is_local = is_local(&file);
            (file, is_local)
        });
        let own = self.user_files(tool).into_iter().map(|file| (file, true));
        let files = projects.chain(own);
        let mut worst = Finding::Free;
        for (file, is_own) in files {
            let found = match self.read_settings(&file, is_own) {
                Content::Absent => continue,
                Content::Refused(why) => Finding::Doubt(why),
                Content::Text(text) => {
                    let said = settings::read(tool, &text, file.ends_with(UV_PROJECT));
                    let found = finding_of(said.as_ref(), &file);
                    if let Some(said) = said.filter(|_| tool == HostFilesTool::Uv) {
                        note_uv(said, &file, is_own, moves);
                    }
                    found
                }
            };
            worst = worst.max(found);
        }
        worst
    }

    fn read_settings(&self, file: &Path, is_own: bool) -> Content {
        let root = self.root();
        let dir = file.parent().unwrap_or(file);
        if !is_own && file.starts_with(&root) && !is_without_links(&root, dir) {
            return Content::Refused(format!("'{}' is behind a link", file.display()));
        }
        read(file, is_own)
    }

    /// Where a version of `tool` looks for the settings of the user.
    fn user_files(&self, tool: HostFilesTool) -> Vec<PathBuf> {
        let home = self.variable("HOME").map(PathBuf::from);
        let config = self.variable("XDG_CONFIG_HOME").map(PathBuf::from);
        if tool == HostFilesTool::Uv {
            let config = config.filter(|dir| dir.is_absolute());
            let dir = config.or_else(|| Some(home?.join(".config")));
            return dir.map(|dir| dir.join(UV_IN_CONFIG)).into_iter().collect();
        }
        if tool == HostFilesTool::Cargo {
            let own = self.variable("CARGO_HOME").map(PathBuf::from);
            let Some(dir) = own.or_else(|| Some(home?.join(".cargo"))) else {
                return Vec::new();
            };
            let names = ["config", "config.toml"];
            let files = names.map(|name| self.start.join(&dir).join(name));
            return files
                .into_iter()
                .filter(|file| !is_other_name(file))
                .collect();
        }
        let of_system = if cfg!(target_os = "macos") {
            "Library/Preferences/pnpm"
        } else {
            ".config/pnpm"
        };
        // pnpm 11 and 12.0 do not know this one, and read the other directory.
        let own = self.variable("PNPM_CONFIG_HOME").map(PathBuf::from);
        let dir = config.map(|dir| dir.join("pnpm"));
        let dir = dir.or_else(|| Some(home?.join(of_system)));
        let dirs = own.into_iter().chain(dir);
        dirs.map(|dir| self.start.join(dir).join("config.yaml"))
            .collect()
    }

    /// Whether the host has settings for uv, which would hide those of Kleya or be hidden by them.
    fn has_host_settings(&self) -> bool {
        let dirs = config_dirs(&self.variables);
        let dirs = std::env::split_paths(&dirs);
        let mut files = dirs.map(|dir| self.start.join(dir).join(UV_IN_CONFIG));
        // One that cannot be looked at is there.
        let is_there = |file: &Path| match std::fs::metadata(file) {
            Ok(_) => true,
            Err(err) => !is_absent(&err),
        };
        is_there(&self.uv_of_host) || files.any(|file| is_there(&file))
    }
}

/// Remember what the file says about the environments of uv.
fn note_uv(said: Said, file: &Path, is_own: bool, moves: &mut Moves) {
    let Some(dir) = file.parent().filter(|_| !is_own) else {
        moves.of_user = said.uv.unwrap_or_default();
        return;
    };
    if file.ends_with(UV_PROJECT) && !said.is_unmanaged {
        moves.projects.insert(dir.to_path_buf());
    }
    if let Some(workspace) = said.workspace {
        moves.workspaces.insert(dir.to_path_buf(), workspace);
    }
    if let Some(environment) = said.uv {
        let of_dirs: &mut BTreeMap<PathBuf, Environment> = &mut moves.of_dirs;
        // Of both files in a directory, uv reads only `uv.toml`, which comes last.
        assert!(UV_PROJECT < UV_SETTINGS, "files are read in their order");
        of_dirs.insert(dir.to_path_buf(), environment);
    }
}

fn finding_of(said: Option<&Said>, file: &Path) -> Finding {
    match said {
        Some(said) if said.is_choice => Finding::Choice,
        Some(_) => Finding::Free,
        None => Finding::Doubt(format!("'{}' cannot be parsed", file.display())),
    }
}

#[cfg(test)]
mod tests;

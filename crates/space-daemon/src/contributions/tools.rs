//! Runs Git and `jj` on the repository of the Space.
//!
//! Both read through the mount of this daemon, or in its local copy. Whoever calls this holds no
//! lock that an NFS call needs, nor the state of the daemon. They run without the config of the
//! user and without hooks, and see nothing of the environment of the daemon.

use super::jj_setting::{may_ask, Unasked, NOT_INSTALLED};
use crate::limits::{CONNECTIVITY_CHECKS_MAX, GIT_TIMEOUT, JJ_LINKS_MAX, JJ_SETTING_PAUSE};
use space_core::{
    limits::{JJ_VERSION_MIN, REPO_TOOL_OUTPUT_BYTES_MAX},
    model::WorkspaceName,
    shared::{ConfigKey, Oid, RefName},
    vcs::parse_jj_version,
    Result, SpaceError,
};
use space_nfs::beside_tasks;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    process::{Child, ChildStdin, Command},
    runtime::Handle,
    sync::{OwnedRwLockReadGuard, RwLock},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// What `jj` prints for its root commit.
const ROOT_COMMIT: &[u8] = &[b'0'; 40];
/// What Git takes for the value of a ref that is not there.
const NO_OBJECT: &str = "0000000000000000000000000000000000000000";
/// Exit code of `git config --unset-all` for a key that is not there.
const CONFIG_KEY_MISSING: i32 = 5;
/// How many objects of a pack are looked for before the others.
const SAMPLE_OBJECTS: usize = 1_024;
/// Longest part of an error message of a tool that is passed on.
const STDERR_BYTES_MAX: u64 = 1_024;
/// Prints the name of a local bookmark as a JSON string, and then its commits. `jj` also lists one
/// that was deleted while its remote still has it, and then the one of the remote. If the first is
/// asked for commits, it prints an error.
const BOOKMARKS: &str = "if(!remote, name.escape_json() ++ \" \" ++ \
     if(present, added_targets.map(|c| c.commit_id()).join(\",\")) ++ \"\\n\")";

/// The setting without which `jj` hides the commits of a ref that is gone.
const ABANDON_UNREACHABLE: &str = "git.abandon-unreachable-commits";
/// What `jj` does with the commits of a ref that is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unreachable {
    Kept,
    /// The user has set it so.
    Hidden,
}

/// Why a command about settings has printed nothing.
enum Failed {
    /// `jj` has ended with this error.
    Reported(String),
    /// It is not there, or did not end in time.
    NoAnswer(String),
}

impl Failed {
    fn into_reason(self) -> String {
        match self {
            Self::Reported(reason) | Self::NoAnswer(reason) => reason,
        }
    }
}

/// How often it is made if it is not there afterwards. When the user changes settings at the same
/// moment, one of the two changes can be lost.
const SETTING_ATTEMPTS: usize = 2;
/// A program that is not there.
const NO_JJ: &str = "/nonexistent/jj";
/// Where users have `jj`, below their home directory or not. A service manager starts the daemon
/// without these in its `PATH`.
const JJ_DIRS: [&str; 4] = [
    ".local/bin",
    ".cargo/bin",
    "/opt/homebrew/bin",
    "/usr/local/bin",
];

/// Where the user who runs this daemon has the settings of programs.
#[derive(Debug, Clone, Default)]
pub struct UserConfig {
    /// The home directory.
    pub home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME`, if it is set.
    pub config_home: Option<PathBuf>,
}

/// What a workspace of `jj` was at one operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JjState {
    /// Its working-copy commit, unless the operation does not know the workspace.
    pub head: Option<Oid>,
    /// Commits of each local bookmark. A conflicted one has several, and a deleted one none.
    pub bookmarks: BTreeMap<String, BTreeSet<Oid>>,
}

/// What a ref has to be before it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Before {
    /// Whatever it is. Only the daemon writes the ref.
    Any,
    /// It is not there.
    Missing,
    /// It has this value.
    Is(Oid),
}

/// One change of a ref with [`RepoTools::update_refs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEdit {
    /// The ref.
    pub name: RefName,
    /// What it has to be before.
    pub before: Before,
    /// Its new value, or `None` to delete it.
    pub to: Option<Oid>,
}

/// `edits` as the input of `git update-ref --stdin -z`. Refs are deleted in a transaction of their
/// own if others are written, because Git does not let `a` take the place of `a/b` in one.
fn ref_commands(edits: &[RefEdit]) -> String {
    let (deleted, written): (Vec<_>, Vec<_>) = edits.iter().partition(|edit| edit.to.is_none());
    let mut commands = String::new();
    for edits in [deleted, written] {
        if edits.is_empty() {
            continue;
        }
        commands.push_str("start\0");
        for RefEdit { name, before, to } in edits {
            let before = match before {
                Before::Any => String::new(),
                Before::Missing => NO_OBJECT.to_owned(),
                Before::Is(oid) => oid.to_string(),
            };
            let line = match to {
                Some(to) => format!("update {name}\0{to}\0{before}\0"),
                None => format!("delete {name}\0{before}\0"),
            };
            commands.push_str(&line);
        }
        commands.push_str("commit\0");
    }
    commands
}

/// Knows which commands run in the mount. Their files and directories there would keep the kernel
/// from unmounting it.
#[derive(Debug, Default)]
pub struct MountUse {
    stop: Mutex<CancellationToken>,
    users: Arc<RwLock<()>>,
}

impl MountUse {
    fn stop(&self) -> MutexGuard<'_, CancellationToken> {
        self.stop.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Permission to run a command until the token is cancelled.
    async fn begin(&self) -> Result<(OwnedRwLockReadGuard<()>, CancellationToken)> {
        let user = Arc::clone(&self.users).read_owned().await;
        let stop = self.stop().clone();
        if stop.is_cancelled() {
            return Err(failed("the Space is not mounted"));
        }
        Ok((user, stop))
    }

    /// End every command, and wait until none is left. Later ones fail.
    pub async fn close(&self) {
        self.stop().cancel();
        drop(self.users.write().await);
    }

    /// Let commands run again.
    pub fn open(&self) {
        let mut stop = self.stop();
        if stop.is_cancelled() {
            *stop = CancellationToken::new();
        }
    }
}

/// Git and `jj`, for the repository of a Space that is mounted.
#[derive(Debug, Clone)]
pub struct RepoTools {
    mountpoint: PathBuf,
    in_use: Arc<MountUse>,
    /// Configuration directory of the `jj` that asks about operations.
    jj_config: Option<PathBuf>,
    /// Home directory of the user, below which `jj` may be.
    home: Option<PathBuf>,
    /// How long one command may take.
    limit: Duration,
    /// When the last one has to end.
    until: Option<Instant>,
}

/// How a command ended, and what it has printed.
struct Finished {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: String,
}

impl Finished {
    fn checked(self, what: &str) -> Result<Vec<u8>> {
        if self.status.success() {
            return Ok(self.stdout);
        }
        let detail = self.stderr.trim();
        Err(failed(&format!("{what} failed: {detail}")))
    }
}

fn failed(reason: &str) -> SpaceError {
    SpaceError::Io(std::io::Error::other(reason.to_owned()))
}

/// Messages of Git that are about this host and not about what it was given. The first ones are
/// those of the system.
const HOST_FAILURES: [&str; 14] = [
    "No space left on device",
    "Disk quota exceeded",
    "Input/output error",
    "Read-only file system",
    "Permission denied",
    "Stale file handle",
    "Too many open files",
    "Resource temporarily unavailable",
    "Cannot allocate memory",
    "ut of memory",
    "not a git repository",
    "requires a git repository",
    "dubious ownership",
    "bad config",
];

/// Whether the failure of a command says something about what it was given. It does not if
/// something has ended the command, or if this host could not do its part.
fn is_about_input(finished: &Finished) -> bool {
    let is_of_host = HOST_FAILURES.iter().any(|of| finished.stderr.contains(of));
    finished.status.code().is_some() && !is_of_host
}

/// Whether a command could not be run because its program is not there.
fn is_not_installed(error: &SpaceError) -> bool {
    matches!(error, SpaceError::Io(err) if err.kind() == ErrorKind::NotFound)
}

/// A command that does what its arguments say, whatever the environment and the user's config.
///
/// Its directory is never in the mount. This process waits until the new one has entered it, and
/// the thread that waits may be the one that has to answer the kernel.
fn plain_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// The `jj` on the `PATH` of this process, or else where it usually is for a user with this
/// `home`. The error says why there is none to use.
///
/// The owner of the process has chosen its `PATH`. Only a directory in the Space at `mountpoint`
/// does not count: other hosts can change what is in there, and the shell from which the daemon was
/// started may have been in a project. Nobody has chosen the other directories, so one of them
/// counts only if nobody else can put a program there.
///
/// This may wait for a disk, or for a mount that this process serves.
fn find_jj(home: Option<&Path>, mountpoint: &Path) -> std::result::Result<PathBuf, String> {
    let is_program = |file: &PathBuf| {
        let found = std::fs::metadata(file);
        found.is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path).map(|dir| dir.join("jj"));
    let mut on_path = on_path.filter(|jj| jj.is_absolute() && !jj.starts_with(mountpoint));
    if let Some(jj) = on_path.find(is_program) {
        return Ok(jj);
    }
    let home = home.unwrap_or(Path::new("/nonexistent"));
    let mut refused = None;
    for dir in JJ_DIRS.map(Path::new) {
        // This leaves an absolute `dir` as it is.
        let jj = home.join(dir).join("jj");
        if !is_program(&jj) {
            continue;
        }
        if is_only_ours(&jj) {
            return Ok(jj);
        }
        refused.get_or_insert(jj);
    }
    Err(refused.map_or_else(
        || NOT_INSTALLED.to_owned(),
        |jj| {
            let jj = jj.display();
            format!("{jj} is not used, because other users can change it or a directory it is in")
        },
    ))
}

/// Whether only this user and root can change `program`, by the rules for `bin_dir`. It can be a
/// link, as package managers make them. Then this holds for each link up to the file, because
/// whoever can replace one of them chooses the program.
fn is_only_ours(program: &Path) -> bool {
    let mut at = program.to_owned();
    for _ in 0..=JJ_LINKS_MAX {
        let dir = at.parent().and_then(|dir| dir.canonicalize().ok());
        let Some(dir) = dir.filter(|dir| dir.metadata().is_ok_and(|it| is_private(&it))) else {
            return false;
        };
        let Ok(found) = at.symlink_metadata() else {
            return false;
        };
        if !found.is_symlink() {
            return found.is_file() && is_private(&found);
        }
        let Ok(target) = at.read_link() else {
            return false;
        };
        at = dir.join(target);
    }
    false
}

/// Whether only this user and root can write to what `found` is about.
fn is_private(found: &std::fs::Metadata) -> bool {
    let owner = (found.uid(), nix::unistd::geteuid().as_raw());
    may_be_trusted(owner, found.gid(), found.mode(), cfg!(target_os = "macos"))
}

/// Homebrew lets the group `admin` write to its directories. On a Mac, whoever is in it can become
/// root, so it counts like root.
fn may_be_trusted((owner, own): (u32, u32), group: u32, mode: u32, is_macos: bool) -> bool {
    const ADMIN: u32 = 80;
    let is_owner_trusted = owner == own || owner == 0;
    let is_group_trusted = mode & 0o020 == 0 || (is_macos && group == ADMIN);
    is_owner_trusted && is_group_trusted && mode & 0o002 == 0
}

/// The errors in what `jj` has printed, on one line and without the warnings before them.
fn errors_of(stderr: &str) -> String {
    let is_error = |line: &str| {
        let kind = line.split_once(": ").map(|(kind, _)| kind);
        matches!(kind, Some("Error" | "Config error" | "Internal error"))
    };
    let from = stderr.lines().position(is_error);
    let words = stderr.lines().skip(from.unwrap_or(0));
    let words: Vec<&str> = words.flat_map(str::split_whitespace).collect();
    words.join(" ")
}

fn git_command() -> Command {
    let mut command = plain_command("git");
    command
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

/// The beginning of what a tool has to say. The rest is read as well, so that it can go on.
async fn read_messages(mut from: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut messages = Vec::new();
    (&mut from)
        .take(STDERR_BYTES_MAX)
        .read_to_end(&mut messages)
        .await?;
    tokio::io::copy(&mut from, &mut tokio::io::sink()).await?;
    Ok(messages)
}

/// Talk to `child` until it has ended, while `feed` writes to it.
async fn finish<F: Future<Output = Result<()>>>(
    child: &mut Child,
    feed: impl FnOnce(ChildStdin) -> F,
) -> Result<Finished> {
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
        return Err(failed("a command has no pipes"));
    };
    let most = u64::try_from(REPO_TOOL_OUTPUT_BYTES_MAX + 1).unwrap_or(u64::MAX);
    // This closes the pipe at the limit, so that a tool that prints more ends as well.
    let read = async move {
        let mut output = Vec::new();
        let read = stdout.take(most).read_to_end(&mut output).await;
        read.map(|_| output)
    };
    let (written, output, messages) = tokio::join!(feed(stdin), read, read_messages(stderr));
    let output = output?;
    if output.len() > REPO_TOOL_OUTPUT_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "output of a repository tool",
            bytes: output.len(),
            max: REPO_TOOL_OUTPUT_BYTES_MAX,
        });
    }
    let status = child.wait().await?;
    // A tool that has failed no longer reads, and has said why.
    if status.success() {
        written?;
    }
    Ok(Finished {
        status,
        stdout: output,
        stderr: String::from_utf8_lossy(&messages?).into_owned(),
    })
}

/// A command that has not ended, and the permission to use the mount that it has until then.
///
/// Whoever waits for it may be dropped, for example because the keys have to go. The mount is still
/// in use after that, until the command is gone.
struct Running {
    child: Option<Child>,
    user: Option<OwnedRwLockReadGuard<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let (Some(mut child), user) = (self.child.take(), self.user.take()) else {
            return;
        };
        // Without a runtime, the child is killed when it is dropped.
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = child.kill().await {
                    tracing::warn!(%error, "a command on the repository could not be ended");
                }
                drop(user);
            });
        }
    }
}

/// Run `command` for at most `limit` and until `stop`, while `feed` writes to it. It has ended
/// when this returns, and `user` is released.
async fn run<F: Future<Output = Result<()>>>(
    mut command: Command,
    user: Option<OwnedRwLockReadGuard<()>>,
    (limit, stop): (Duration, &CancellationToken),
    feed: impl FnOnce(ChildStdin) -> F,
) -> Result<Finished> {
    // The new process looks for its directory in the mount, which other tasks here serve.
    let child = beside_tasks(|| command.spawn()).map_err(|error| {
        if error.kind() != ErrorKind::NotFound {
            return error;
        }
        let program = command.as_std().get_program().to_string_lossy();
        std::io::Error::new(error.kind(), format!("{program} is not installed"))
    })?;
    let mut running = Running {
        child: Some(child),
        user,
    };
    let Some(child) = running.child.as_mut() else {
        return Err(failed("a command has not begun"));
    };
    let finished = tokio::select! {
        () = stop.cancelled() => Err(failed("a command on the repository was stopped")),
        finished = tokio::time::timeout(limit, finish(child, feed)) => finished
            .unwrap_or_else(|_| Err(failed("a command on the repository took too long"))),
    };
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    running.child = None;
    finished
}

/// Write all of `input` to a command.
async fn write_input(mut stdin: ChildStdin, input: &[u8]) -> Result<()> {
    stdin.write_all(input).await?;
    stdin.shutdown().await?;
    Ok(())
}

/// Run a `command` that does not use the mount, with `input` as its standard input.
async fn run_elsewhere(command: Command, input: &[u8]) -> Result<Finished> {
    let never = CancellationToken::new();
    let feed = |stdin| write_input(stdin, input);
    run(command, None, (GIT_TIMEOUT, &never), feed).await
}

/// Each of `oids` on a line of its own, after `prefix`.
fn lines_of<'a>(prefix: &str, oids: impl IntoIterator<Item = &'a Oid>) -> String {
    let mut lines = String::new();
    for oid in oids {
        lines.push_str(prefix);
        lines.push_str(&oid.to_string());
        lines.push('\n');
    }
    lines
}

fn parse_oid(text: &[u8]) -> Result<Oid> {
    let text = std::str::from_utf8(text).map_err(|_| failed("a tool printed no object name"))?;
    Oid::new(text)
}

fn parse_oids(lines: &[u8]) -> Result<BTreeSet<Oid>> {
    let lines = lines.split(|byte| *byte == b'\n');
    lines
        .filter(|line| !line.is_empty())
        .map(parse_oid)
        .collect()
}

/// Entries of a Git config file, as `git config --list` prints them.
pub async fn config_entries(content: &[u8]) -> Result<Vec<(String, String)>> {
    if content.is_empty() {
        return Ok(Vec::new());
    }
    let mut command = git_command();
    command.args(["config", "--list", "-z", "--file", "-"]);
    let listed = run_elsewhere(command, content)
        .await?
        .checked("git config")?;
    let entries = listed.split(|byte| *byte == 0).filter(|it| !it.is_empty());
    let entries = entries.map(|entry| {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        (key.to_owned(), value.to_owned())
    });
    Ok(entries.collect())
}

/// Set each key of `changes` in the config file with this `content` to all of its values, or
/// remove it. Git does that in a copy in the directory `scratch`, so that everything else in the
/// file stays as it is.
pub async fn edit_config(
    scratch: &Path,
    content: &[u8],
    changes: &BTreeMap<ConfigKey, Option<Vec<String>>>,
) -> Result<Vec<u8>> {
    tokio::fs::create_dir_all(scratch).await?;
    let file = scratch.join("config");
    tokio::fs::write(&file, content).await?;
    let edited = edit_file(&file, changes).await;
    tokio::fs::remove_file(&file).await?;
    edited
}

async fn edit_file(
    file: &Path,
    changes: &BTreeMap<ConfigKey, Option<Vec<String>>>,
) -> Result<Vec<u8>> {
    let git = |option: &str, key: &ConfigKey| {
        let mut command = git_command();
        command.arg("config").arg("--file").arg(file);
        command.args([option, key.as_str()]);
        command
    };
    for (key, values) in changes {
        let removed = run_elsewhere(git("--unset-all", key), b"").await?;
        if removed.status.code() != Some(CONFIG_KEY_MISSING) {
            removed.checked("git config --unset-all")?;
        }
        for value in values.iter().flatten() {
            let mut add = git("--add", key);
            add.arg(value);
            run_elsewhere(add, b"").await?.checked("git config --add")?;
        }
    }
    Ok(tokio::fs::read(file).await?)
}

/// Whether `program` is a recent enough `jj`. See [`RepoTools::check_jj`].
async fn check_version_of(program: impl AsRef<OsStr>) -> Result<std::result::Result<(), String>> {
    let mut command = plain_command(program);
    command.arg("--version");
    let finished = match run_elsewhere(command, b"").await {
        Err(error) if is_not_installed(&error) => return Ok(Err(NOT_INSTALLED.to_owned())),
        finished => finished?,
    };
    let printed = String::from_utf8_lossy(&finished.stdout).into_owned();
    if parse_jj_version(&printed).is_some_and(|version| version >= JJ_VERSION_MIN) {
        return Ok(Ok(()));
    }
    let (major, minor, patch) = JJ_VERSION_MIN;
    let found = printed.trim();
    Ok(Err(format!(
        "'{found}' is not jj {major}.{minor}.{patch} or newer"
    )))
}

/// Commits with commas between them. The root commit of `jj`, whose name is all zeros, is none that
/// Git has.
fn parse_commits(listed: &[u8]) -> Result<BTreeSet<Oid>> {
    let commits = listed.split(|byte| *byte == b',');
    let is_commit = |commit: &&[u8]| !commit.is_empty() && **commit != *ROOT_COMMIT;
    commits.filter(is_commit).map(parse_oid).collect()
}

/// Parse lines of a name as a JSON string, a space, and commits with commas between them.
fn parse_bookmarks(listed: &[u8]) -> Result<BTreeMap<String, BTreeSet<Oid>>> {
    let unknown = || failed("jj printed no bookmark");
    let mut bookmarks = BTreeMap::new();
    let lines = listed.split(|byte| *byte == b'\n');
    for line in lines.filter(|line| !line.is_empty()) {
        let space = line.iter().rposition(|byte| *byte == b' ');
        let (name, commits) = line.split_at(space.ok_or_else(unknown)?);
        let name: String = serde_json::from_slice(name).map_err(|_| unknown())?;
        bookmarks.insert(name, parse_commits(&commits[1..])?);
    }
    Ok(bookmarks)
}

impl RepoTools {
    /// Tools for the Space that is mounted at `mountpoint`. Each command ends within `limit`, and
    /// before `in_use` is closed.
    #[must_use]
    pub const fn new(mountpoint: PathBuf, limit: Duration, in_use: Arc<MountUse>) -> Self {
        Self {
            mountpoint,
            in_use,
            jj_config: None,
            home: None,
            limit,
            until: None,
        }
    }

    /// The same tools, which also find a `jj` that the user with this home directory has there.
    #[must_use]
    pub fn with_home(mut self, home: Option<PathBuf>) -> Self {
        self.home = home;
        self
    }

    fn find_jj(&self) -> std::result::Result<PathBuf, String> {
        beside_tasks(|| find_jj(self.home.as_deref(), &self.mountpoint))
    }

    /// The command `jj`. Without one, it fails as not installed.
    fn jj_command(&self) -> Command {
        // The name alone would be looked up again, also where it does not count.
        plain_command(self.find_jj().unwrap_or_else(|_| NO_JJ.into()))
    }

    /// Whether the installed `jj` is recent enough. The inner error says why it cannot be used,
    /// and the outer one why that is not known now.
    ///
    /// Older ones write absolute paths into a workspace.
    pub async fn check_jj(&self) -> Result<std::result::Result<(), String>> {
        match self.find_jj() {
            Ok(jj) => check_version_of(jj).await,
            Err(reason) => Ok(Err(reason)),
        }
    }

    /// The same tools, with a private configuration directory for `jj`. In a repository that has
    /// settings, `jj` stops if it cannot write to such a directory.
    #[must_use]
    pub fn with_jj_config(mut self, dir: PathBuf) -> Self {
        self.jj_config = Some(dir);
        self
    }

    /// The same tools, with a time at which every command ends.
    #[must_use]
    pub const fn until(mut self, until: Instant) -> Self {
        self.until = Some(until);
        self
    }

    /// Run a `command` in the mount while `feed` writes to it.
    async fn run_fed<F: Future<Output = Result<()>>>(
        &self,
        command: Command,
        feed: impl FnOnce(ChildStdin) -> F,
    ) -> Result<Finished> {
        let (user, stop) = self.in_use.begin().await?;
        let left = self
            .until
            .map(|until| until.saturating_duration_since(Instant::now()));
        let limit = left.map_or(self.limit, |left| left.min(self.limit));
        run(command, Some(user), (limit, &stop), feed).await
    }

    /// Where the Space is mounted.
    #[must_use]
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Whether `jj` can open the repository in the directory `dir`, which is not in the mount but
    /// has links into it. If it cannot, the inner error is what it says.
    pub async fn opens_in_jj(&self, dir: &Path) -> Result<std::result::Result<(), String>> {
        let mut command = self.jj_command();
        command
            .arg("--repository")
            .arg(dir)
            .args(["--ignore-working-copy", "--no-pager", "--color", "never"])
            .args(["log", "--no-graph", "-r", "none()", "-T", "commit_id"])
            .env("JJ_CONFIG", "/dev/null");
        let finished = self.run_with(command, b"").await?;
        if finished.status.success() {
            return Ok(Ok(()));
        }
        if !is_about_input(&finished) {
            finished.checked("jj log")?;
            return Ok(Ok(()));
        }
        let said = finished.stderr.lines().find(|line| !line.trim().is_empty());
        Ok(Err(said
            .unwrap_or("it stopped without a message")
            .to_owned()))
    }

    /// Run a `command` in the mount with `input` as its standard input.
    async fn run_with(&self, command: Command, input: &[u8]) -> Result<Finished> {
        self.run_fed(command, |stdin| write_input(stdin, input))
            .await
    }

    fn git(&self) -> Command {
        let mut command = git_command();
        command.env("GIT_DIR", self.mountpoint.join("repo/.git"));
        command
    }

    /// Every object that `tips` lead to, without those that `known` lead to. Fails if one is
    /// missing.
    pub async fn objects_of(
        &self,
        tips: &BTreeSet<Oid>,
        known: &BTreeSet<Oid>,
    ) -> Result<BTreeSet<Oid>> {
        if tips.is_subset(known) {
            return Ok(BTreeSet::new());
        }
        let mut command = self.git();
        command.args(["rev-list", "--objects", "--no-object-names", "--stdin"]);
        let input = lines_of("", tips) + &lines_of("^", known);
        let listed = self.run_with(command, input.as_bytes()).await?;
        parse_oids(&listed.checked("git rev-list")?)
    }

    /// Those of `tips` with everything that they lead to here, apart from what the refs of this
    /// repository lead to already.
    pub async fn complete_ones(&self, mut tips: BTreeSet<Oid>) -> Result<BTreeSet<Oid>> {
        let all: Vec<Oid> = tips.iter().copied().collect();
        // Mostly one command says it all. Each reads the refs through the mount.
        if self.are_complete(&all, true).await? {
            return Ok(tips);
        }
        for missing in self.missing_objects(&tips).await? {
            tips.remove(&missing);
        }
        let mut complete = BTreeSet::new();
        let mut open: Vec<Vec<Oid>> = vec![tips.into_iter().collect()];
        for _ in 0..CONNECTIVITY_CHECKS_MAX {
            let Some(mut tips) = open.pop() else {
                break;
            };
            if tips.is_empty() || self.are_complete(&tips, false).await? {
                complete.extend(tips);
            } else if tips.len() > 1 {
                open.push(tips.split_off(tips.len() / 2));
                open.push(tips);
            }
        }
        Ok(complete)
    }

    /// Whether `tips` and everything that they lead to is here.
    ///
    /// If this `is_strict`, one damaged ref of this host makes the answer a no. Otherwise, a tip
    /// that is not here makes no difference.
    async fn are_complete(&self, tips: &[Oid], is_strict: bool) -> Result<bool> {
        let mut command = self.git();
        command.args(["rev-list", "--objects", "--quiet", "--stdin"]);
        if !is_strict {
            command.arg("--ignore-missing");
        }
        command.args(["--not", "--all"]);
        let input = lines_of("", tips);
        let finished = self.run_with(command, input.as_bytes()).await?;
        if finished.status.success() || is_about_input(&finished) {
            return Ok(finished.status.success());
        }
        finished.checked("git rev-list").map(|_| true)
    }

    /// Whether `ancestor` is `descendant` or leads to it. `None` if Git cannot tell, because it
    /// has not got all the commits.
    pub async fn is_ancestor(&self, ancestor: &Oid, descendant: &Oid) -> Result<Option<bool>> {
        let mut command = self.git();
        command.args(["merge-base", "--is-ancestor"]);
        command.args([ancestor.to_string(), descendant.to_string()]);
        let finished = self.run_with(command, b"").await?;
        match finished.status.code() {
            Some(0) => Ok(Some(true)),
            Some(1) => Ok(Some(false)),
            _ if is_about_input(&finished) => Ok(None),
            _ => finished.checked("git merge-base").map(|_| None),
        }
    }

    /// Whether one of `tips` is the commit `oid` or leads to it. Fails if Git cannot tell.
    pub async fn is_contained(&self, oid: &Oid, tips: &BTreeSet<Oid>) -> Result<bool> {
        let mut command = self.git();
        command.args(["rev-list", "--max-count=1", "--stdin"]);
        let input = format!("{oid}\n{}", lines_of("^", tips));
        let finished = self.run_with(command, input.as_bytes()).await?;
        let first = finished.checked("git rev-list")?;
        Ok(first.trim_ascii().is_empty())
    }

    /// Which of `objects` this repository does not have.
    pub async fn missing_objects(&self, objects: &BTreeSet<Oid>) -> Result<BTreeSet<Oid>> {
        if objects.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut command = self.git();
        command.args(["cat-file", "--batch-check=%(objectname)", "--buffer"]);
        let input = lines_of("", objects);
        let listed = self.run_with(command, input.as_bytes()).await?;
        let listed = listed.checked("git cat-file")?;
        let lines = listed.split(|byte| *byte == b'\n');
        let missing = lines.filter_map(|line| line.strip_suffix(b" missing"));
        missing.map(parse_oid).collect()
    }

    /// For each of `objects` that is here, what it leads to: itself, or if it is a tag, the commit
    /// or other object that is tagged. One without that counts as missing.
    pub async fn peeled(&self, objects: &BTreeSet<Oid>) -> Result<BTreeMap<Oid, Oid>> {
        if objects.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut command = self.git();
        command.args(["cat-file", "--batch-check=%(objectname)", "--buffer"]);
        let mut input = String::new();
        for oid in objects {
            input.extend([&oid.to_string(), "^{}\n"]);
        }
        let listed = self.run_with(command, input.as_bytes()).await?;
        let listed = listed.checked("git cat-file")?;
        let lines: Vec<&[u8]> = listed
            .trim_ascii_end()
            .split(|byte| *byte == b'\n')
            .collect();
        if lines.len() != objects.len() {
            return Err(failed("git cat-file has not answered for each object"));
        }
        let there = objects.iter().zip(lines);
        let there = there.filter(|(_, line)| !line.ends_with(b" missing"));
        there
            .map(|(oid, line)| Ok((*oid, parse_oid(line)?)))
            .collect()
    }

    /// Whether this repository has all of `objects`.
    ///
    /// Git looks for a file for each object that it does not have, which takes minutes for those
    /// of a large pack. Names of objects are hashes, so the first ones are a random sample. If
    /// all of them are here, few of the others can be missing.
    pub async fn has_objects(&self, objects: &BTreeSet<Oid>) -> Result<bool> {
        let mut objects = objects.iter().copied();
        let sample: BTreeSet<Oid> = objects.by_ref().take(SAMPLE_OBJECTS).collect();
        if !self.missing_objects(&sample).await?.is_empty() {
            return Ok(false);
        }
        let others: BTreeSet<Oid> = objects.collect();
        debug_assert!(others.is_empty() || sample.len() == SAMPLE_OBJECTS);
        Ok(self.missing_objects(&others).await?.is_empty())
    }

    /// Check a pack that `feed` writes, and add it with an index made here. Returns the hex
    /// digits in its name. The inner error says why Git refuses the pack.
    pub async fn index_pack<F: Future<Output = Result<()>>>(
        &self,
        feed: impl FnOnce(ChildStdin) -> F,
    ) -> Result<std::result::Result<String, String>> {
        let mut command = self.git();
        command.args(["index-pack", "--stdin"]);
        let finished = self.run_fed(command, feed).await?;
        if !finished.status.success() && is_about_input(&finished) {
            return Ok(Err(finished.stderr.trim().to_owned()));
        }
        let printed = finished.checked("git index-pack")?;
        let id = printed.trim_ascii().strip_prefix(b"pack\t");
        let id = id.ok_or_else(|| failed("git index-pack has not named the pack"))?;
        Ok(Ok(parse_oid(id)?.to_string()))
    }

    /// Delete refs of this repository, and then write others. Of each of the two, Git does all or
    /// nothing, and a ref changes only while it is what its edit says. The inner error is what Git
    /// says, for example that a command has locked a ref.
    ///
    /// Git makes no reflog for them, and follows no symbolic ref.
    pub async fn update_refs(&self, edits: &[RefEdit]) -> Result<std::result::Result<(), String>> {
        if edits.is_empty() {
            return Ok(Ok(()));
        }
        let mut command = self.git();
        command.args(["-c", "core.logAllRefUpdates=false"]).args([
            "update-ref",
            "--no-deref",
            "--stdin",
            "-z",
        ]);
        let input = ref_commands(edits);
        let finished = self.run_with(command, input.as_bytes()).await?;
        if !finished.status.success() && is_about_input(&finished) {
            return Ok(Err(finished.stderr.trim().to_owned()));
        }
        finished
            .checked("git update-ref")
            .map(|_| Ok::<(), String>(()))
    }

    fn jj(&self, workspace: &WorkspaceName, operation: &str) -> Command {
        let dir = self.mountpoint.join("ws").join(workspace.as_str());
        let mut command = self.jj_command();
        // Without these, `jj` would merge concurrent operations and write one of its own.
        command
            .arg("--repository")
            .arg(dir)
            .args(["--ignore-working-copy", "--at-operation", operation])
            .args(["--no-pager", "--color", "never", "--quiet"])
            .env("JJ_CONFIG", "/dev/null");
        if let Some(dir) = &self.jj_config {
            command.env("XDG_CONFIG_HOME", dir);
        }
        command
    }

    /// Have `jj` keep the commits of refs that are gone, in the repository that `workspace` uses.
    /// A value that the user has set there stays, and is what this returns. The inner error says why
    /// that is not done.
    ///
    /// This is the one command that finds the settings of the user. It reads only those of the
    /// repository, and commands about settings run no program that these name.
    pub(super) async fn keep_unreachable(
        &self,
        workspace: &WorkspaceName,
        user: &UserConfig,
    ) -> Result<std::result::Result<Unreachable, String>> {
        let Some(home) = &user.home else {
            return Ok(Err("the home directory of the user is not known".to_owned()));
        };
        let jj = match beside_tasks(|| find_jj(Some(home), &self.mountpoint)) {
            Ok(jj) => jj,
            Err(reason) => return Ok(Err(reason)),
        };
        let config = |action: &str, more: &[&str]| {
            let mut command = self.jj_config_command(workspace, (&jj, home, user), action);
            command.args(more).arg(ABANDON_UNREACHABLE);
            command
        };
        // The user can have changed how values are printed, or have another one on top of it.
        let shown = [
            "--include-overridden",
            "-T",
            "name ++ \"=\" ++ value ++ \"\\n\"",
        ];
        for attempt in 0..=SETTING_ATTEMPTS {
            let asked = match self.run_setting(|| config("list", &shown)).await? {
                Ok(printed) => printed,
                Err(reason) => return Ok(Err(reason)),
            };
            let value = asked.trim_ascii().rsplit(|byte| *byte == b'=').next();
            match value {
                None | Some(b"") => {}
                Some(b"false") => return Ok(Ok(Unreachable::Kept)),
                Some(_) => return Ok(Ok(Unreachable::Hidden)),
            }
            if attempt < SETTING_ATTEMPTS {
                let set = || {
                    let mut set = config("set", &[]);
                    set.arg("false");
                    set
                };
                if let Err(reason) = self.run_setting(set).await? {
                    return Ok(Err(reason));
                }
            }
        }
        Ok(Err("another program changes its settings".to_owned()))
    }

    /// `jj config <action> --repo`, for the repository that `workspace` uses.
    fn jj_config_command(
        &self,
        workspace: &WorkspaceName,
        (jj, home, user): (&Path, &Path, &UserConfig),
        action: &str,
    ) -> Command {
        let mut command = plain_command(jj);
        command
            .arg("--repository")
            .arg(self.mountpoint.join("ws").join(workspace.as_str()))
            .args(["--ignore-working-copy", "--no-pager", "--color", "never"])
            .args(["config", action, "--repo"])
            .env("HOME", home)
            .env("JJ_CONFIG", "/dev/null");
        if let Some(config_home) = &user.config_home {
            command.env("XDG_CONFIG_HOME", config_home);
        }
        command
    }

    /// Run a `command` about settings, and return what it prints or why it has failed. An error that
    /// `jj` itself reports counts only if it does so twice.
    async fn run_setting(
        &self,
        command: impl Fn() -> Command,
    ) -> Result<std::result::Result<Vec<u8>, String>> {
        match self.run_setting_once(command()).await? {
            Err(Failed::Reported(_)) => {}
            ended => return Ok(ended.map_err(Failed::into_reason)),
        }
        tokio::time::sleep(JJ_SETTING_PAUSE).await;
        let ended = self.run_setting_once(command()).await?;
        Ok(ended.map_err(Failed::into_reason))
    }

    async fn run_setting_once(
        &self,
        command: Command,
    ) -> Result<std::result::Result<Vec<u8>, Failed>> {
        let finished = match self.run_with(command, b"").await {
            Err(error) if is_not_installed(&error) => {
                return Ok(Err(Failed::NoAnswer(NOT_INSTALLED.to_owned())));
            }
            Err(_) if self.until.is_some_and(|until| Instant::now() >= until) => {
                let seconds = self.limit.as_secs();
                let reason = format!("jj has not answered within {seconds} seconds");
                return Ok(Err(Failed::NoAnswer(reason)));
            }
            finished => finished?,
        };
        if finished.status.success() {
            return Ok(Ok(finished.stdout));
        }
        Ok(Err(Failed::Reported(errors_of(&finished.stderr))))
    }

    /// Whether the `jj` of [`Self::jj`] may open the repository through `workspace`.
    pub(super) async fn may_ask_jj(
        &self,
        workspace: &WorkspaceName,
    ) -> Result<std::result::Result<(), Unasked>> {
        may_ask(&self.mountpoint, workspace).await
    }

    /// The working-copy commit of `workspace` and all bookmarks at `operation`.
    pub async fn jj_state(&self, workspace: &WorkspaceName, operation: &str) -> Result<JjState> {
        let mut command = self.jj(workspace, operation);
        command.args(["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
        // An operation from before the workspace was added knows no `@`.
        let found = self.run_with(command, b"").await?;
        let head = found.status.success().then_some(found.stdout);
        let head = head.filter(|text| !text.is_empty());
        let mut command = self.jj(workspace, operation);
        command.args(["bookmark", "list", "-T", BOOKMARKS]);
        let listed = self.run_with(command, b"").await?;
        Ok(JjState {
            head: head
                .map(|text| parse_commits(&text))
                .transpose()?
                .and_then(|commits| commits.into_iter().next()),
            bookmarks: parse_bookmarks(&listed.checked("jj bookmark list")?)?,
        })
    }

    /// Whether the operation `descendant` is `ancestor` or was made after it. The inner error says
    /// why `jj` cannot tell.
    pub async fn jj_contains(
        &self,
        workspace: &WorkspaceName,
        descendant: &str,
        ancestor: &str,
    ) -> Result<std::result::Result<bool, String>> {
        match self.may_ask_jj(workspace).await? {
            Ok(()) => {}
            Err(Unasked::Elsewhere(reason)) => return Ok(Err(reason)),
            // This says nothing about the operations, and will change.
            Err(Unasked::OldSettings(reason)) => return Err(failed(&reason)),
        }
        if let Err(reason) = self.find_jj() {
            return Ok(Err(reason));
        }
        let mut command = self.jj(workspace, descendant);
        command.args(["op", "log", "--no-graph", "-T", "id ++ \"\\n\""]);
        let finished = match self.run_with(command, b"").await {
            Err(error) if is_not_installed(&error) => return Ok(Err(NOT_INSTALLED.to_owned())),
            finished => finished?,
        };
        if !finished.status.success() && is_about_input(&finished) {
            return Ok(Err(finished.stderr.trim().to_owned()));
        }
        let listed = finished.checked("jj op log")?;
        let mut lines = listed.split(|byte| *byte == b'\n');
        Ok(Ok(lines.any(|line| line == ancestor.as_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::shared::encode_config;

    #[test]
    fn errors_of_jj_come_without_its_warnings() {
        for (printed, errors) in [
            ("Error: no\nCaused by: that\n", "Error: no Caused by: that"),
            (
                "Warning: Error: x\nmore\nInternal error: a\n  b",
                "Internal error: a b",
            ),
            (
                "Config error: bad\nHint: file",
                "Config error: bad Hint: file",
            ),
            ("  something\nelse", "something else"),
            ("", ""),
        ] {
            assert_eq!(errors_of(printed), errors, "{printed}");
        }
    }

    #[test]
    fn bookmarks_are_read_as_jj_prints_them() {
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let root = "0".repeat(40);
        let listed =
            format!("\"main\" {one}\n\"a \\\"b\\\"\" {one},{two}\n\"gone\" \n\"root\" {root}\n");
        let bookmarks = parse_bookmarks(listed.as_bytes()).unwrap();
        let oid = |text: &str| Oid::new(text).unwrap();
        assert_eq!(bookmarks["main"], [oid(&one)].into());
        assert_eq!(bookmarks["a \"b\""], [oid(&one), oid(&two)].into());
        assert!(bookmarks["gone"].is_empty() && bookmarks["root"].is_empty());
        for bad in ["main", "main 12", "\"main\" 12"] {
            assert!(parse_bookmarks(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    /// The stored config is written by [`encode_config`] and read by Git. Whatever is in a name or
    /// value, nothing else comes out, and no other section can be opened by it.
    #[tokio::test]
    async fn git_reads_a_stored_config_as_it_was_written() {
        let places = ["up", "a.b", "with \"quotes\"", "back\\slash", "x]\n"];
        let values = ["", " two  words ", "a;b#c", "say \"hi\"", "c:\\dir\\", "é"];
        let mut written = BTreeMap::new();
        for place in places {
            let keys = ["url", "fetch"].map(|name| format!("remote.{place}.{name}"));
            for key in keys.iter().filter_map(|key| ConfigKey::new(key)) {
                written.insert(key, values.map(str::to_owned).to_vec());
            }
        }
        assert_eq!(written.len(), 8, "a line break is in no key");
        let config = encode_config(&written);
        let mut read: BTreeMap<ConfigKey, Vec<String>> = BTreeMap::new();
        for (key, value) in config_entries(config.as_bytes()).await.unwrap() {
            let key = ConfigKey::new(&key).unwrap();
            read.entry(key).or_default().push(value);
        }
        assert_eq!(read, written);
        assert_eq!(encode_config(&read), config);
        assert_eq!(encode_config(&BTreeMap::new()), "");
    }

    #[tokio::test]
    async fn commands_end_before_the_mount_is_given_up() {
        let (dir, in_use) = (tempfile::tempdir().unwrap(), Arc::new(MountUse::default()));
        let limit = Duration::from_secs(3_600);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::clone(&in_use));
        let (started, wait) = tokio::sync::oneshot::channel();
        let waiting = tokio::spawn(async move {
            let command = plain_command("cat");
            let (user, stop) = tools.in_use.begin().await.unwrap();
            let feed = |stdin: ChildStdin| async move {
                started.send(()).unwrap();
                std::future::pending::<()>().await;
                drop(stdin);
                Ok(())
            };
            let ended = run(command, Some(user), (limit, &stop), feed).await;
            (ended.err().unwrap().to_string(), tools)
        });
        wait.await.unwrap();
        in_use.close().await;
        let (reason, tools) = waiting.await.unwrap();
        assert!(reason.contains("was stopped"), "{reason}");
        let oid = Oid::new(&"1".repeat(40)).unwrap();
        let refused = tools.is_ancestor(&oid, &oid).await.unwrap_err();
        assert!(refused.to_string().contains("not mounted"), "{refused}");
        in_use.open();
        // Git runs again, and finds no repository, which says nothing about the commits.
        let failed = tools.is_ancestor(&oid, &oid).await.unwrap_err();
        assert!(failed.to_string().contains("not a git"), "{failed}");
        let made = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(tools.mountpoint().join("repo/.git"))
            .status();
        assert!(made.unwrap().success());
        assert_eq!(tools.is_ancestor(&oid, &oid).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_command_that_nobody_waits_for_is_gone_before_the_mount_is_given_up() {
        let in_use = Arc::new(MountUse::default());
        let limit = Duration::from_secs(3_600);
        let (user, stop) = in_use.begin().await.unwrap();
        let (started, wait) = tokio::sync::oneshot::channel();
        let mut command = plain_command("sh");
        command.args(["-c", "echo $$ >&2; exec sleep 3600"]);
        let feed = |stdin: ChildStdin| async move {
            started.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(stdin);
            Ok(())
        };
        let mut running = Box::pin(run(command, Some(user), (limit, &stop), feed));
        tokio::select! {
            _ = &mut running => panic!("it goes on"),
            _ = wait => {}
        }
        drop(running);
        assert!(in_use.users.try_write().is_err(), "it is not gone yet");
        in_use.close().await;
        assert!(in_use.users.try_write().is_ok());
    }

    #[tokio::test]
    async fn commands_share_a_deadline_and_end_when_they_print_too_much() {
        let dir = tempfile::tempdir().unwrap();
        let limit = Duration::from_secs(3_600);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        let mut endless = plain_command("yes");
        endless.arg("x".repeat(100_000));
        let ended = tools.run_with(endless, b"").await.err().unwrap();
        assert!(
            matches!(ended, SpaceError::PayloadTooLarge { .. }),
            "{ended}"
        );
        let tools = tools.until(Instant::now());
        let mut long = plain_command("sleep");
        long.arg("3600");
        let ended = tools.run_with(long, b"").await.err().unwrap();
        assert!(ended.to_string().contains("too long"), "{ended}");
    }

    #[tokio::test]
    async fn a_missing_program_is_told_from_one_that_fails() {
        let missing = check_version_of("kleya-no-such-program").await.unwrap();
        assert_eq!(missing, Err("jj is not installed".to_owned()));
        let other = check_version_of("git").await.unwrap().unwrap_err();
        assert!(other.contains("is not jj"), "{other}");
        // A directory cannot be run, which says nothing about whether the program is there.
        assert!(check_version_of("/").await.is_err());
    }

    #[test]
    fn jj_is_found_on_the_path_and_else_only_where_nobody_else_can_put_it() {
        let elsewhere = ["/opt/homebrew/bin/jj", "/usr/local/bin/jj"];
        if elsewhere.iter().any(|jj| Path::new(jj).exists()) {
            return;
        }
        let chmod = |at: &Path, mode| {
            std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let put = |dir: &Path, mode| {
            std::fs::create_dir_all(dir).unwrap();
            chmod(dir, 0o755);
            std::fs::write(dir.join("jj"), "").unwrap();
            chmod(&dir.join("jj"), mode);
        };
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        // Nextest runs each test in a process of its own.
        std::env::set_var("PATH", home.join("none"));
        let mountpoint = home.join("space");
        let find = || find_jj(Some(&home), &mountpoint);
        assert_eq!(find(), Err(NOT_INSTALLED.to_owned()));

        let (local, cargo) = (home.join(".local/bin"), home.join(".cargo/bin"));
        put(&local, 0o644);
        assert_eq!(find(), Err(NOT_INSTALLED.to_owned()), "it cannot be run");
        put(&local, 0o755);
        assert_eq!(find(), Ok(local.join("jj")));
        for (dir_mode, file_mode) in [(0o775, 0o755), (0o757, 0o755), (0o755, 0o775)] {
            chmod(&local, dir_mode);
            chmod(&local.join("jj"), file_mode);
            let reason = find().unwrap_err();
            assert!(reason.contains(".local/bin/jj is not used"), "{reason}");
        }
        // A link counts like the file that it leads to.
        std::fs::create_dir_all(&cargo).unwrap();
        chmod(&cargo, 0o755);
        std::os::unix::fs::symlink(local.join("jj"), cargo.join("jj")).unwrap();
        assert!(find().is_err());
        chmod(&local.join("jj"), 0o755);
        assert_eq!(find(), Ok(local.join("jj")));
        std::fs::remove_file(local.join("jj")).unwrap();
        put(&home.join("cellar"), 0o755);
        std::fs::remove_file(cargo.join("jj")).unwrap();
        std::os::unix::fs::symlink(home.join("cellar/jj"), cargo.join("jj")).unwrap();
        assert_eq!(find(), Ok(cargo.join("jj")));
        // Whoever can replace a link in between chooses the program.
        std::fs::remove_file(cargo.join("jj")).unwrap();
        std::fs::create_dir(home.join("between")).unwrap();
        std::os::unix::fs::symlink("../cellar/jj", home.join("between/jj")).unwrap();
        std::os::unix::fs::symlink("../../between/jj", cargo.join("jj")).unwrap();
        chmod(&home.join("between"), 0o755);
        assert_eq!(find(), Ok(cargo.join("jj")));
        chmod(&home.join("between"), 0o777);
        assert!(find().unwrap_err().contains(".cargo/bin/jj is not used"));

        // The owner of the daemon has chosen the `PATH`.
        put(&home.join("own"), 0o755);
        chmod(&home.join("own"), 0o775);
        std::env::set_var("PATH", home.join("own"));
        assert_eq!(find(), Ok(home.join("own/jj")));
        assert_eq!(find_jj(None, &mountpoint), Ok(home.join("own/jj")));
        // Not what a project in the Space has put there.
        let project = mountpoint.join("ws/agent-1/node_modules/.bin");
        put(&project, 0o755);
        let path = std::env::join_paths([project.clone(), home.join("own")]).unwrap();
        std::env::set_var("PATH", path);
        assert_eq!(find(), Ok(home.join("own/jj")));
        std::env::set_var("PATH", project);
        assert!(find().is_err());
        let tools = RepoTools::new(mountpoint, Duration::from_secs(1), Arc::default());
        assert_eq!(tools.jj_command().as_std().get_program(), NO_JJ);
    }

    #[tokio::test]
    async fn the_version_of_the_jj_that_was_found_is_checked() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::env::set_var("PATH", home.path().join("none"));
        let tools = RepoTools::new(home.path().join("space"), GIT_TIMEOUT, Arc::default());
        let tools = tools.with_home(Some(home.path().to_owned()));
        let (major, minor, patch) = JJ_VERSION_MIN;
        let recent = format!("jj {major}.{minor}.{patch}");
        for (printed, is_enough) in [("jj 0.1.0", false), (&*recent, true)] {
            let new = home.path().join("new");
            std::fs::write(&new, format!("#!/bin/sh\necho {printed}\n")).unwrap();
            for at in [&bin, &new] {
                std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::fs::rename(&new, bin.join("jj")).unwrap();
            let checked = tools.check_jj().await.unwrap();
            assert_eq!(checked.is_ok(), is_enough, "{checked:?}");
        }
    }

    #[test]
    fn a_chain_of_links_is_followed_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(dir.path(), mode(0o755)).unwrap();
        let at = |number: usize| dir.path().join(number.to_string());
        std::fs::write(at(0), "").unwrap();
        std::fs::set_permissions(at(0), mode(0o755)).unwrap();
        for number in 0..=JJ_LINKS_MAX {
            std::os::unix::fs::symlink(at(number), at(number + 1)).unwrap();
        }
        for (links, is_ours) in [
            (0, true),
            (JJ_LINKS_MAX - 1, true),
            (JJ_LINKS_MAX, true),
            (JJ_LINKS_MAX + 1, false),
        ] {
            assert_eq!(is_only_ours(&at(links)), is_ours, "{links}");
        }
        assert!(!is_only_ours(dir.path()) && !is_only_ours(&dir.path().join("none")));
    }

    #[test]
    fn only_the_user_root_and_on_a_mac_the_administrators_may_write() {
        let (own, other, admin, staff) = (501, 502, 80, 20);
        for (owner, group, mode, is_macos, expected) in [
            (own, staff, 0o755, false, true),
            (0, staff, 0o755, false, true),
            (other, staff, 0o755, false, false),
            (own, staff, 0o775, false, false),
            (own, staff, 0o775, true, false),
            // `/opt/homebrew/bin` as Homebrew makes it.
            (own, admin, 0o775, true, true),
            (own, admin, 0o775, false, false),
            (own, admin, 0o777, true, false),
            (other, admin, 0o775, true, false),
        ] {
            let trusted = may_be_trusted((owner, own), group, mode, is_macos);
            assert_eq!(trusted, expected, "{owner} {group} {mode:o} {is_macos}");
        }
    }

    #[tokio::test]
    async fn only_git_can_refuse_a_pack() {
        let dir = tempfile::tempdir().unwrap();
        let limit = Duration::from_secs(60);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        let feed = |stdin| write_input(stdin, b"PACK, or not");
        // Without a repository, nothing is known about the pack.
        let failure = tools.index_pack(feed).await.unwrap_err();
        assert!(
            failure.to_string().contains("a git repository"),
            "{failure}"
        );
        let mut made = std::process::Command::new("git");
        made.args(["init", "-q", "--bare"]);
        made.arg(dir.path().join("repo/.git"));
        assert!(made.status().unwrap().success());
        let refused = tools.index_pack(feed).await.unwrap().unwrap_err();
        assert!(refused.contains("pack"), "{refused}");
        let abandoned = |_| async { Err(failed("the rest was not found")) };
        let refused = tools.index_pack(abandoned).await;
        assert!(!matches!(refused, Ok(Ok(_))), "{refused:?}");
    }

    #[tokio::test]
    async fn only_refs_with_missing_commits_are_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let script = "git init -q --bare repo/.git; cd repo/.git; tree=$(git mktree < /dev/null)
            commit() { git commit-tree -m \"$@\" $tree; }
            for n in 1 2 3 4 5 6 7; do commit $n; done
            lost=$(commit lost); commit broken -p $lost; echo $lost
            rm objects/${lost:0:2}/${lost:2}
            mkdir -p refs/heads; echo $lost > refs/heads/damaged";
        let mut made = std::process::Command::new("bash");
        made.args(["-ec", script]).current_dir(dir.path());
        for role in ["AUTHOR", "COMMITTER"] {
            made.env(format!("GIT_{role}_NAME"), "Kleya");
            made.env(format!("GIT_{role}_EMAIL"), "k@example.com");
        }
        let made = made.output().unwrap();
        assert!(made.status.success(), "{made:?}");
        let printed = String::from_utf8(made.stdout).unwrap();
        let oids: Vec<Oid> = printed.lines().map(|oid| Oid::new(oid).unwrap()).collect();
        assert_eq!(oids.len(), 9);
        let limit = Duration::from_secs(60);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        let all: BTreeSet<Oid> = oids.iter().copied().collect();
        let complete = tools.complete_ones(all).await.unwrap();
        assert_eq!(complete, oids[..7].iter().copied().collect());
        assert!(tools
            .complete_ones(BTreeSet::new())
            .await
            .unwrap()
            .is_empty());
        std::fs::remove_file(dir.path().join("repo/.git/refs/heads/damaged")).unwrap();
        let all: BTreeSet<Oid> = oids.iter().copied().collect();
        assert_eq!(tools.complete_ones(all).await.unwrap(), complete);
        assert!(tools.are_complete(&oids[..7], true).await.unwrap());
        // Without a repository, nothing is known.
        std::fs::remove_file(dir.path().join("repo/.git/HEAD")).unwrap();
        assert!(tools.complete_ones([oids[0]].into()).await.is_err());
        for is_strict in [false, true] {
            assert!(tools.are_complete(&oids[..1], is_strict).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_tag_leads_to_what_it_names_if_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let script = "git init -q --bare repo/.git; cd repo/.git; tree=$(git mktree < /dev/null)
            tagged() { printf 'object %s\\ntype %s\\ntag t\\ntagger K <k@example.com> 0 +0000\\n\\nt\\n' \
                $1 $2 | git hash-object -t tag -w --stdin; }
            lost=$(echo lost | git hash-object -w --stdin); one=$(tagged $tree tree)
            echo $tree; echo $one; tagged $one tag; echo $lost; tagged $lost blob
            rm -f objects/${lost:0:2}/${lost:2}";
        let mut made = std::process::Command::new("bash");
        made.args(["-ec", script]).current_dir(dir.path());
        let made = made.output().unwrap();
        assert!(made.status.success(), "{made:?}");
        let oids = String::from_utf8(made.stdout).unwrap();
        let oids: Vec<Oid> = oids.lines().map(|oid| Oid::new(oid).unwrap()).collect();
        let limit = Duration::from_secs(60);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        let all: BTreeSet<Oid> = oids.iter().copied().collect();
        assert_eq!(all.len(), 5);
        let peeled = tools.peeled(&all).await.unwrap();
        let expected = oids[..3].iter().map(|oid| (*oid, oids[0]));
        assert_eq!(peeled, expected.collect());
        assert_eq!(
            tools.peeled(&[oids[3]].into()).await.unwrap(),
            BTreeMap::new()
        );
        assert_eq!(
            tools.peeled(&BTreeSet::new()).await.unwrap(),
            BTreeMap::new()
        );
        // Without a repository, nothing is known.
        std::fs::remove_file(dir.path().join("repo/.git/HEAD")).unwrap();
        assert!(tools.peeled(&all).await.is_err());
    }

    #[tokio::test]
    async fn an_object_is_missed_in_the_sample_and_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let mut init = plain_command("git");
        init.args(["init", "--quiet"]).arg(&repo);
        assert!(init.status().await.unwrap().success());
        let limit = Duration::from_secs(60);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        let mut paths = String::new();
        for number in 0..=SAMPLE_OBJECTS {
            let path = dir.path().join(number.to_string());
            std::fs::write(&path, number.to_string()).unwrap();
            paths += path.to_str().unwrap();
            paths.push('\n');
        }
        let mut add = tools.git();
        add.args(["hash-object", "-w", "--stdin-paths"]);
        let added = tools.run_with(add, paths.as_bytes()).await.unwrap();
        let held = parse_oids(&added.checked("git hash-object").unwrap()).unwrap();
        assert_eq!(held.len(), SAMPLE_OBJECTS + 1);
        assert!(tools.has_objects(&BTreeSet::new()).await.unwrap());
        assert!(tools.has_objects(&held).await.unwrap());
        for absent in ["0".repeat(39) + "1", "f".repeat(40)] {
            let absent = Oid::new(&absent).unwrap();
            let mut wanted = held.clone();
            assert!(wanted.insert(absent));
            assert!(!tools.has_objects(&wanted).await.unwrap(), "{absent}");
        }
    }

    #[tokio::test]
    async fn a_command_gets_its_input_and_its_failure_has_a_reason() {
        let config = b"[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://x/y\n";
        let entries = config_entries(config).await.unwrap();
        let expected = [("core.bare", "false"), ("remote.origin.url", "https://x/y")];
        let expected = expected.map(|(key, value)| (key.to_owned(), value.to_owned()));
        assert_eq!(entries, expected);
        let err = config_entries(b"[core").await.unwrap_err().to_string();
        assert!(err.contains("git config failed"), "{err}");
    }
}

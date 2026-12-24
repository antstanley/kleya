//! Runs Git and `jj` on the repository of the Space.
//!
//! Both read through the mount of this daemon. Whoever calls this holds no lock that an NFS call
//! needs, nor the state of the daemon. They run without the config of the user and without hooks,
//! and see nothing of the environment of the daemon.

use crate::limits::{GIT_TIMEOUT, JJ_VERSION_MIN};
use space_core::{
    limits::REPO_TOOL_OUTPUT_BYTES_MAX, model::WorkspaceName, shared::Oid, Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    process::{Child, ChildStdin, Command},
    sync::{OwnedRwLockReadGuard, RwLock},
};
use tokio_util::sync::CancellationToken;

/// What `jj` prints for its root commit.
const ROOT_COMMIT: &[u8] = &[b'0'; 40];
/// How many objects of a pack are looked for before the others.
const SAMPLE_OBJECTS: usize = 1_024;
/// Longest part of an error message of a tool that is passed on.
const STDERR_BYTES_MAX: u64 = 1_024;
/// Prints the name of a bookmark as a JSON string, and then its commits.
const BOOKMARKS: &str = "name.escape_json() ++ \" \" ++ \
     added_targets.map(|c| c.commit_id()).join(\",\") ++ \"\\n\"";

/// What a workspace of `jj` was at one operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JjState {
    /// Its working-copy commit, unless the operation does not know the workspace.
    pub head: Option<Oid>,
    /// Commits of each local bookmark. A conflicted one has several, and a deleted one none.
    pub bookmarks: BTreeMap<String, BTreeSet<Oid>>,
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
    /// How long one command may take.
    limit: Duration,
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

/// A command that does what its arguments say, whatever the environment and the user's config.
///
/// Its directory is never in the mount. This process waits until the new one has entered it, and
/// the thread that waits may be the one that has to answer the kernel.
fn plain_command(program: &str) -> Command {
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
    let mut output = Vec::new();
    let most = u64::try_from(REPO_TOOL_OUTPUT_BYTES_MAX + 1).unwrap_or(u64::MAX);
    let mut stdout = stdout.take(most);
    let (written, read, messages) = tokio::join!(
        feed(stdin),
        stdout.read_to_end(&mut output),
        read_messages(stderr)
    );
    read?;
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

/// Run `command` for at most `limit` and until `stop`, while `feed` writes to it. It has ended
/// when this returns.
async fn run<F: Future<Output = Result<()>>>(
    mut command: Command,
    limit: Duration,
    stop: &CancellationToken,
    feed: impl FnOnce(ChildStdin) -> F,
) -> Result<Finished> {
    let mut child = command.spawn()?;
    let finished = tokio::select! {
        () = stop.cancelled() => Err(failed("a command on the repository was stopped")),
        finished = tokio::time::timeout(limit, finish(&mut child, feed)) => finished
            .unwrap_or_else(|_| Err(failed("a command on the repository took too long"))),
    };
    if finished.is_err() {
        child.kill().await?;
    }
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
    run(command, GIT_TIMEOUT, &never, feed).await
}

/// Each of `oids` on a line of its own, after `prefix`.
fn lines_of(prefix: &str, oids: &BTreeSet<Oid>) -> String {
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

/// Whether the installed `jj` is recent enough, or why it cannot be used.
///
/// Older ones write absolute paths into a workspace.
pub async fn check_jj() -> std::result::Result<(), String> {
    let mut command = plain_command("jj");
    command.arg("--version");
    let Ok(finished) = run_elsewhere(command, b"").await else {
        return Err("jj is not installed".to_owned());
    };
    let printed = String::from_utf8_lossy(&finished.stdout).into_owned();
    if parse_jj_version(&printed).is_some_and(|version| version >= JJ_VERSION_MIN) {
        return Ok(());
    }
    let (major, minor, patch) = JJ_VERSION_MIN;
    let found = printed.trim();
    Err(format!(
        "'{found}' is not jj {major}.{minor}.{patch} or newer"
    ))
}

fn parse_jj_version(printed: &str) -> Option<(u32, u32, u32)> {
    let version = printed.trim().strip_prefix("jj ")?;
    let end = version.find(|c: char| !c.is_ascii_digit() && c != '.');
    let mut parts = version[..end.unwrap_or(version.len())].split('.');
    let mut number = || parts.next()?.parse().ok();
    Some((number()?, number()?, number()?))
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
            limit,
        }
    }

    /// Run a `command` in the mount with `input` as its standard input.
    async fn run_with(&self, command: Command, input: &[u8]) -> Result<Finished> {
        let (user, stop) = self.in_use.begin().await?;
        let feed = |stdin| write_input(stdin, input);
        let finished = run(command, self.limit, &stop, feed).await;
        drop(user);
        finished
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

    /// Whether everything that `tips` lead to is here, apart from what the refs of this
    /// repository lead to already.
    pub async fn are_complete(&self, tips: &BTreeSet<Oid>) -> Result<bool> {
        let mut command = self.git();
        command.args(["rev-list", "--objects", "--quiet", "--stdin"]);
        command.args(["--not", "--all"]);
        let input = lines_of("", tips);
        let finished = self.run_with(command, input.as_bytes()).await?;
        Ok(finished.status.success())
    }

    /// Whether `ancestor` is `descendant` or leads to it. `None` if Git cannot tell.
    pub async fn is_ancestor(&self, ancestor: &Oid, descendant: &Oid) -> Result<Option<bool>> {
        let mut command = self.git();
        command.args(["merge-base", "--is-ancestor"]);
        command.args([ancestor.to_string(), descendant.to_string()]);
        let finished = self.run_with(command, b"").await?;
        Ok(match finished.status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        })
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
    /// digits in its name.
    pub async fn index_pack<F: Future<Output = Result<()>>>(
        &self,
        feed: impl FnOnce(ChildStdin) -> F,
    ) -> Result<String> {
        let mut command = self.git();
        command.args(["index-pack", "--stdin"]);
        let (user, stop) = self.in_use.begin().await?;
        let finished = run(command, self.limit, &stop, feed).await;
        drop(user);
        let printed = finished?.checked("git index-pack")?;
        let id = printed.trim_ascii().strip_prefix(b"pack\t");
        let id = id.ok_or_else(|| failed("git index-pack has not named the pack"))?;
        Ok(parse_oid(id)?.to_string())
    }

    fn jj(&self, workspace: &WorkspaceName, operation: &str) -> Command {
        let dir = self.mountpoint.join("ws").join(workspace.as_str());
        let mut command = plain_command("jj");
        // Without these, `jj` would merge concurrent operations and write one of its own.
        command
            .arg("--repository")
            .arg(dir)
            .args(["--ignore-working-copy", "--at-operation", operation])
            .args(["--no-pager", "--color", "never", "--quiet"])
            .env("JJ_CONFIG", "/dev/null");
        command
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

    /// Whether the operation `descendant` is `ancestor` or was made after it.
    pub async fn jj_contains(
        &self,
        workspace: &WorkspaceName,
        descendant: &str,
        ancestor: &str,
    ) -> Result<bool> {
        let mut command = self.jj(workspace, descendant);
        command.args(["op", "log", "--no-graph", "-T", "id ++ \"\\n\""]);
        let listed = self.run_with(command, b"").await?.checked("jj op log")?;
        let mut lines = listed.split(|byte| *byte == b'\n');
        Ok(lines.any(|line| line == ancestor.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_bookmarks_are_read_as_jj_prints_them() {
        for (printed, version) in [
            ("jj 0.39.0-ab12cd\n", Some((0, 39, 0))),
            ("jj 0.48.0", Some((0, 48, 0))),
            ("jj 1.2.10+x", Some((1, 2, 10))),
            ("jj 0.39", None),
            ("jujutsu 0.39.0", None),
            ("", None),
        ] {
            assert_eq!(parse_jj_version(printed), version, "{printed}");
        }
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
            let ended = run(command, limit, &stop, feed).await;
            drop(user);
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
        // Git runs again, and finds no repository.
        assert_eq!(tools.is_ancestor(&oid, &oid).await.unwrap(), None);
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

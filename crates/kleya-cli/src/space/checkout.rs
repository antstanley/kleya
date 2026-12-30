//! How work begins in a workspace: what is said about one that is empty or has a repository of its
//! own, and the checkout of `kleya space ws attach --from`.
//!
//! The checkout runs the `git` and `jj` of the user, because only these have the user's settings.

use super::{ask_local_space, map_space_ipc_error, mounted_space_root};
use crate::{caller::Kleya, output};
use kleya_core::{util::shell_word, Error, Result};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use space_core::{
    limits::{
        EXEC_STOP_GRACE_SECONDS, IPC_VERSION_V1, JJ_CHECKOUT_VERSION, SHARED_READ_WAIT_SECONDS,
    },
    model::{
        CheckoutState, RepositoryContent, SpaceIpcRequest, SpaceIpcResponse, SpaceName, VcsMode,
        WorkspaceCheckout, WorkspaceName,
    },
    vcs::parse_jj_version,
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs, io,
    os::unix::ffi::OsStrExt as _,
    path::{Component, Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) const REQUEST: SpaceIpcRequest = SpaceIpcRequest::Checkouts {
    ipc_version: IPC_VERSION_V1,
};
const READ_WAIT: Duration = Duration::from_secs(SHARED_READ_WAIT_SECONDS);
const READ_POLL: Duration = Duration::from_millis(500);
const STOP_GRACE: Duration = Duration::from_secs(EXEC_STOP_GRACE_SECONDS);
/// Hexadecimal digits of a commit that are shown.
const SHOWN_DIGITS: usize = 12;
/// Variables with which Git would use another repository than that of its working directory. A
/// hook of Git has them.
const OTHER_REPOSITORY: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// What a daemon says about the checkouts of its host.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct Checkouts {
    #[serde(skip)]
    mountpoint: String,
    vcs: VcsMode,
    repository: RepositoryContent,
    branch: Option<String>,
    workspaces: Vec<WorkspaceCheckout>,
}

/// Where the workspace of a message is.
#[derive(Debug, Clone, Copy)]
pub(super) enum Host<'a> {
    Here,
    /// The handle of a Node.
    Node(&'a str),
}

impl Checkouts {
    /// `None` if the answer is another one, for example that of a daemon that is too old.
    pub(super) fn read(answer: SpaceIpcResponse) -> Option<Self> {
        let SpaceIpcResponse::Checkouts {
            mountpoint,
            vcs,
            repository,
            branch,
            workspaces,
        } = answer
        else {
            return None;
        };
        Some(Self {
            mountpoint,
            vcs,
            repository,
            // No branch has such a name, and in a command it would be an option.
            branch: branch.filter(|branch| !branch.starts_with('-')),
            workspaces,
        })
    }

    /// Ask the daemon of this host. That it does not answer is no reason to fail, because this
    /// only helps.
    pub(super) async fn here(space: &SpaceName, cancel: &CancellationToken) -> Option<Self> {
        let answer = ask_local_space(space, &REQUEST, cancel).await;
        answer.ok().and_then(Self::read)
    }

    fn state(&self, workspace: &WorkspaceName) -> Option<CheckoutState> {
        let mut all = self.workspaces.iter();
        let found = all.find(|found| found.workspace == *workspace);
        found.map(|found| found.state)
    }

    /// What helps in `workspace`, if it is empty.
    fn begin(
        &self,
        host: Host<'_>,
        space: &SpaceName,
        workspace: &WorkspaceName,
    ) -> Option<String> {
        if self.state(workspace) != Some(CheckoutState::Empty) {
            return None;
        }
        let (at, on_node) = match host {
            Host::Here => (String::new(), None),
            Host::Node(node) => {
                let run = format!("{Kleya} node exec {} --", shell_word(node));
                (format!("on node '{node}', "), Some(run))
            }
        };
        let empty = format!("{at}workspace '{workspace}' is empty");
        if self.repository == RepositoryContent::Empty {
            let commands = self.new_project(workspace);
            let run = on_node.map_or_else(
                || commands.clone(),
                |run| format!("{run} sh -c {}", shell_word(&commands)),
            );
            return Some(format!(
                "{empty}, and so is the repository of the Space. To begin a project there, run: \
                 {run}"
            ));
        }
        let branch = self.branch.as_deref();
        let what = branch.map_or_else(|| "a revision".into(), |branch| format!("'{branch}'"));
        let revision = branch.map_or_else(|| "<REVISION>".into(), shell_word);
        let kleya = on_node.as_ref().map_or_else(
            || Kleya.to_string(),
            // The options of this host mean nothing there.
            |run| format!("{run} kleya"),
        );
        let by_hand = if on_node.is_some() || self.repository == RepositoryContent::Unread {
            String::new()
        } else {
            format!(" (by hand: {})", self.by_hand(workspace, &revision))
        };
        Some(format!(
            "{empty}: git and jj find no repository in it yet. To check out {what} there, run: \
             {kleya} space ws attach {space} {workspace} --from {revision}{by_hand}"
        ))
    }

    fn repo(&self) -> String {
        shell_word(&format!("{}/repo", self.mountpoint))
    }

    /// The commands that `--from` runs. `revision` is quoted.
    fn by_hand(&self, workspace: &WorkspaceName, revision: &str) -> String {
        let repo = self.repo();
        match self.vcs {
            VcsMode::Git if revision == workspace.as_str() => {
                format!("cd {repo} && git worktree add ../ws/{workspace} {revision}")
            }
            VcsMode::Git => {
                format!("cd {repo} && git worktree add -b {workspace} ../ws/{workspace} {revision}")
            }
            VcsMode::Jj | VcsMode::Both => format!(
                "cd {repo} && git worktree add --detach ../ws/{workspace} {revision} && \
                 cd ../ws/{workspace} && jj git init --colocate"
            ),
        }
    }

    /// The commands for a Space without a commit.
    fn new_project(&self, workspace: &WorkspaceName) -> String {
        let add = format!(
            "cd {} && git worktree add --orphan -b main ../ws/{workspace}",
            self.repo()
        );
        if self.vcs == VcsMode::Git {
            return add;
        }
        format!("{add} && cd ../ws/{workspace} && jj git init --colocate")
    }

    /// Say how to begin in `workspace`, if it is empty.
    pub(super) fn hint_begin(&self, host: Host<'_>, space: &SpaceName, workspace: &WorkspaceName) {
        if let Some(begin) = self.begin(host, space, workspace) {
            output::hint(begin);
        }
    }

    /// Name each workspace whose commits stay unseen.
    pub(super) fn warn_of_own_repositories(&self) {
        let own = |found: &&WorkspaceCheckout| found.state == CheckoutState::OwnRepository;
        for WorkspaceCheckout { workspace, .. } in self.workspaces.iter().filter(own) {
            output::hint(format_args!(
                "workspace '{workspace}' has a repository of its own, which is not the one of the \
                 Space: other hosts do not see its commits. How to bring them over is in the \
                 troubleshooting guide"
            ));
        }
    }
}

fn refused(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

fn failed(reason: impl Into<String>) -> Error {
    Error::Io(io::Error::other(reason.into()))
}

/// Why Git or `jj` has failed, in one line. Progress and warnings come before the error, and
/// advice after it. An error of Git can go on in the next line.
fn reason(printed: &str) -> String {
    let lines: Vec<_> = printed.lines().map(str::trim).collect();
    let is_error = |line: &&str| {
        let mut starts = ["fatal:", "error:", "Error:"].iter();
        starts.any(|start| line.starts_with(start))
    };
    let is_advice = |line: &&str| line.starts_with("hint:") || line.starts_with("Hint:");
    let error = lines.iter().rposition(is_error);
    let first = error.unwrap_or_else(|| {
        let last = lines
            .iter()
            .rposition(|line| !line.is_empty() && !is_advice(line));
        last.unwrap_or(lines.len())
    });
    let told = lines[first..].iter().take_while(|line| !is_advice(line));
    let told: Vec<_> = told.copied().filter(|line| !line.is_empty()).collect();
    if told.is_empty() {
        return "it printed no reason".into();
    }
    told.join(" ")
}

/// A checkout that somebody has asked for.
pub(super) struct From<'a> {
    space: &'a SpaceName,
    workspace: &'a WorkspaceName,
    revision: &'a str,
    cancel: &'a CancellationToken,
    mount: PathBuf,
}

impl<'a> From<'a> {
    /// Refuse what could not be checked out in any workspace, before one is attached.
    pub(super) async fn new(
        (space, workspace): (&'a SpaceName, &'a WorkspaceName),
        revision: &'a str,
        cancel: &'a CancellationToken,
    ) -> Result<Self> {
        if revision.is_empty() || revision.starts_with('-') || revision.contains('\0') {
            return Err(refused(format!("--from: '{revision}' is not a revision")));
        }
        let mount = mounted_space_root(space.as_str(), cancel).await?;
        assert!(mount.is_absolute());
        Ok(Self {
            space,
            workspace,
            revision,
            cancel,
            mount,
        })
    }

    fn repo(&self) -> PathBuf {
        self.mount.join("repo")
    }

    fn dir(&self) -> PathBuf {
        self.mount.join("ws").join(self.workspace.as_str())
    }

    /// Check the revision out in the workspace, which is attached, or leave it empty.
    pub(super) async fn check_out(&self) -> Result<()> {
        let workspace = self.workspace;
        self.empty_workspace().await?;
        // A Git that cannot open the repository, because it is too old, finds no revision either.
        let open = ["rev-parse", "--git-dir"];
        self.run("git", &self.repo(), &open).await?;
        let commit = self.commit().await?;
        // That can have taken a minute.
        let found = self.empty_workspace().await?;
        let has_jj = found.vcs != VcsMode::Git;
        if has_jj {
            self.check_jj(&found).await?;
        }
        let mut add = vec!["worktree", "add", "--quiet"];
        let path = format!("../ws/{workspace}");
        let mut new_branch = None;
        if has_jj {
            add.extend(["--detach", &path, &commit]);
        } else if self.is_at_its_branch(&commit).await? {
            add.extend([path.as_str(), workspace.as_str()]);
        } else {
            new_branch = Some(workspace.as_str());
            add.extend([path.as_str(), workspace.as_str()]);
        }
        let before = self.worktrees()?;
        if let Some(branch) = new_branch {
            self.make_branch(branch, &commit).await?;
        }
        let made = async {
            self.run("git", &self.repo(), &add).await?;
            if has_jj {
                self.make_jj().await?;
            }
            Ok(())
        };
        if let Err(err) = made.await {
            self.remove(&before, &commit, new_branch).await;
            return Err(err);
        }
        let shown = &commit[..SHOWN_DIGITS.min(commit.len())];
        let what = new_branch.map_or_else(
            || format!("'{}'", self.revision),
            |branch| format!("the new branch '{branch}'"),
        );
        output::line(format_args!(
            "checked out {what} in workspace '{workspace}', at {shown}"
        ))
    }

    async fn empty_workspace(&self) -> Result<Checkouts> {
        let workspace = self.workspace;
        let answer = ask_local_space(self.space, &REQUEST, self.cancel).await?;
        if let SpaceIpcResponse::Error { code, reason } = answer {
            let (space, workspace) = (self.space.as_str(), Some(workspace.as_str()));
            return Err(map_space_ipc_error(code, space, workspace, reason));
        }
        let found = Checkouts::read(answer);
        let found = found.ok_or_else(|| failed("unexpected reply to checkouts"))?;
        if found.state(workspace) != Some(CheckoutState::Empty) {
            return Err(refused(format!(
                "workspace '{workspace}' is attached and has files, so nothing was checked out; \
                 --from needs an empty one"
            )));
        }
        Ok(found)
    }

    /// The commit that the revision names. What other hosts share can still be on its way.
    async fn commit(&self) -> Result<String> {
        let since = Instant::now();
        loop {
            // In this order, so that what has arrived is looked at.
            let has_read = self.has_read_shared().await?;
            if let Some(commit) = self.resolve(self.revision).await? {
                return Ok(commit);
            }
            if has_read {
                break;
            }
            if since.elapsed() >= READ_WAIT {
                return Err(failed(format!(
                    "'{}' is not in the repository of the Space on this host, and what other hosts \
                     share could not be read within {SHARED_READ_WAIT_SECONDS} seconds",
                    self.revision
                )));
            }
            tokio::select! {
                () = self.cancel.cancelled() => return Err(Error::UserAborted),
                () = tokio::time::sleep(READ_POLL) => {}
            }
        }
        let begin = Checkouts::here(self.space, self.cancel).await;
        let begin = begin.filter(|found| found.repository == RepositoryContent::Empty);
        let begin = begin.map_or_else(String::new, |found| {
            let commands = found.new_project(self.workspace);
            format!(". It has no commit yet. To begin a project there, run: {commands}")
        });
        Err(refused(format!(
            "the repository of the Space has no revision '{}'{begin}",
            self.revision
        )))
    }

    async fn has_read_shared(&self) -> Result<bool> {
        let request = SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        };
        let answer = ask_local_space(self.space, &request, self.cancel).await?;
        Ok(
            matches!(answer, SpaceIpcResponse::Status { durability: Some(it), .. }
            if it.shared.last_applied_at.is_some()),
        )
    }

    async fn resolve(&self, revision: &str) -> Result<Option<String>> {
        let commit = format!("{revision}^{{commit}}");
        let ask = ["rev-parse", "--verify", "--quiet", "--end-of-options"];
        let asked = [&ask[..], &[&commit]].concat();
        let output = self.output("git", &self.repo(), &asked).await?;
        let printed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let is_commit = output.status.success() && printed.bytes().all(|b| b.is_ascii_hexdigit());
        Ok(Some(printed).filter(|commit| is_commit && !commit.is_empty()))
    }

    /// Whether there is a branch with the name of the workspace, and it is at `commit`.
    async fn is_at_its_branch(&self, commit: &str) -> Result<bool> {
        let workspace = self.workspace;
        match self.resolve(&format!("refs/heads/{workspace}")).await? {
            None => Ok(false),
            Some(at) if at == commit => Ok(true),
            Some(_) => Err(refused(format!(
                "the checkout would get a branch '{workspace}', like the workspace, and that \
                 exists at another commit; to check that one out, use --from {workspace}"
            ))),
        }
    }

    /// Fail before anything is made if `jj` cannot be used.
    async fn check_jj(&self, found: &Checkouts) -> Result<()> {
        let printed = self.run("jj", Path::new("/"), &["--version"]).await;
        let reason = match printed {
            Ok(printed) => {
                if parse_jj_version(&printed).is_some_and(|found| found >= JJ_CHECKOUT_VERSION) {
                    return Ok(());
                }
                let (major, minor, patch) = JJ_CHECKOUT_VERSION;
                format!(
                    "'{}' is not jj {major}.{minor}.{patch} or newer",
                    printed.trim()
                )
            }
            Err(Error::UserAborted) => return Err(Error::UserAborted),
            Err(err) => err.to_string(),
        };
        let (repo, workspace) = (found.repo(), self.workspace);
        Err(failed(format!(
            "{reason}, and the Space was made for jj. With Git alone, run: cd {repo} && git \
             worktree add --detach ../ws/{workspace} {}",
            shell_word(self.revision)
        )))
    }

    async fn make_jj(&self) -> Result<()> {
        let dir = self.dir();
        self.run("jj", &dir, &["git", "init", "--colocate"]).await?;
        // The daemon does so too, but only at its next look.
        let keep = ["git.abandon-unreachable-commits", "false"];
        let keep = [&["config", "set", "--repo"][..], &keep].concat();
        self.run("jj", &dir, &keep).await.map(drop)
    }

    /// Run a program that has to succeed, and return what it printed.
    async fn run(&self, program: &str, dir: &Path, arguments: &[&str]) -> Result<String> {
        let output = self.output(program, dir, arguments).await?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let printed = String::from_utf8_lossy(&output.stderr);
        let reason = reason(&printed);
        let told = format!("{program} has failed: {reason}");
        // Git says so in both ways, depending on its version.
        let is_in_use = ["already used by worktree", "already checked out"];
        if program == "git" && is_in_use.iter().any(|it| reason.contains(it)) {
            return Err(refused(told));
        }
        Err(failed(told))
    }

    /// Run a program to its end, or end it with an interrupt of the user.
    async fn output(&self, program: &str, dir: &Path, arguments: &[&str]) -> Result<Output> {
        let mut command = Command::new(program);
        for name in OTHER_REPOSITORY {
            command.env_remove(name);
        }
        command
            .args(arguments)
            .current_dir(dir)
            .env("PWD", dir)
            // Its messages are read here.
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => failed(format!("{program} is not installed")),
            _ => Error::Io(err),
        })?;
        let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let mut ended = Box::pin(child.wait_with_output());
        tokio::select! {
            biased;
            ended = &mut ended => return Ok(ended?),
            () = self.cancel.cancelled() => {}
        }
        // Git removes what it has made if it can end by itself.
        if let Some(pid) = pid {
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        }
        let _ = tokio::time::timeout(STOP_GRACE, ended).await;
        Err(Error::UserAborted)
    }

    /// The names of the worktrees that Git knows here.
    fn worktrees(&self) -> Result<BTreeSet<PathBuf>> {
        match fs::read_dir(self.repo().join(".git/worktrees")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            entries => Ok(entries?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<_>>()?),
        }
    }

    /// Make the branch of the workspace, in a step of its own: one of the same name that arrives
    /// meanwhile makes it fail, and is not removed.
    async fn make_branch(&self, branch: &str, commit: &str) -> Result<()> {
        let arguments = ["branch", "--no-track", branch, commit];
        let made = self.run("git", &self.repo(), &arguments).await.map(drop);
        if matches!(made, Err(Error::UserAborted)) {
            let goes_on = CancellationToken::new();
            let undisturbed = self.undisturbed(&goes_on);
            let removed = undisturbed.remove_branch(branch, commit).await;
            self.name_problem(removed.err());
        }
        made
    }

    /// The same checkout after an interrupt, which has done its work and may not end this too.
    fn undisturbed<'b>(&self, goes_on: &'b CancellationToken) -> From<'b>
    where
        'a: 'b,
    {
        From {
            cancel: goes_on,
            mount: self.mount.clone(),
            ..*self
        }
    }

    /// Remove what a checkout has made that did not come to its end. `git worktree remove` would
    /// fail, because the directory of a workspace cannot be deleted.
    async fn remove(&self, before: &BTreeSet<PathBuf>, commit: &str, new_branch: Option<&str>) {
        let goes_on = CancellationToken::new();
        let undisturbed = self.undisturbed(&goes_on);
        let mut problem = undisturbed.remove_files(before, commit).await.err();
        if let Some(branch) = new_branch {
            let removed = undisturbed.remove_branch(branch, commit).await;
            problem = problem.or(removed.err());
        }
        self.name_problem(problem);
        let left = Checkouts::here(self.space, &goes_on).await;
        if left.is_some_and(|left| left.state(self.workspace) != Some(CheckoutState::Empty)) {
            output::hint(format_args!(
                "workspace '{}' has files that the checkout did not make, and they stay there",
                self.workspace
            ));
        }
    }

    fn name_problem(&self, problem: Option<Error>) {
        if let Some(problem) = problem {
            output::hint(format_args!(
                "parts of the unfinished checkout are left in workspace '{}': {problem}",
                self.workspace
            ));
        }
    }

    /// Remove the branch that was made at `commit`, unless somebody has moved it.
    async fn remove_branch(&self, branch: &str, commit: &str) -> Result<()> {
        let name = format!("refs/heads/{branch}");
        if self.resolve(&name).await?.as_deref() != Some(commit) {
            return Ok(());
        }
        let delete = ["update-ref", "-d", &name, commit];
        self.run("git", &self.repo(), &delete).await.map(drop)
    }

    /// Remove the worktree and its files, and nothing if Git has made none: whatever is in the
    /// workspace is then of somebody else.
    async fn remove_files(&self, before: &BTreeSet<PathBuf>, commit: &str) -> Result<()> {
        let mut made = self.worktrees()?;
        made.retain(|worktree| {
            // Another command can have made one for another workspace meanwhile.
            let gitdir = fs::read_to_string(worktree.join("gitdir")).unwrap_or_default();
            let is_here = Path::new(gitdir.trim()).ends_with(format!("ws/{}/.git", self.workspace));
            is_here && !before.contains(worktree)
        });
        if made.is_empty() {
            return Ok(());
        }
        let list = ["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit];
        let listed = self.output("git", &self.repo(), &list).await?;
        if !listed.status.success() {
            return Err(failed("git cannot list the files of the commit"));
        }
        let dir = self.dir();
        remove_listed(&dir, &listed.stdout)?;
        unless_gone(fs::remove_dir_all(dir.join(".jj")))?;
        unless_gone(fs::remove_file(dir.join(".git")))?;
        for worktree in made {
            fs::remove_dir_all(worktree)?;
        }
        Ok(())
    }
}

/// Also if somebody has put a file in the place of a directory above it.
fn unless_gone(removed: io::Result<()>) -> io::Result<()> {
    use io::ErrorKind::{NotADirectory, NotFound};
    match removed {
        Err(err) if matches!(err.kind(), NotFound | NotADirectory) => Ok(()),
        removed => removed,
    }
}

/// Remove the files below `dir` that `listed` names, each with a zero byte after it, and the
/// directories that are empty then. Other files stay.
fn remove_listed(dir: &Path, listed: &[u8]) -> io::Result<()> {
    assert!(dir.is_absolute());
    let names = listed.split(|byte| *byte == 0);
    let paths = names.map(|name| Path::new(OsStr::from_bytes(name)));
    let is_inside = |path: &&Path| {
        let mut parts = path.components();
        parts.all(|part| matches!(part, Component::Normal(_)))
    };
    let mut dirs = BTreeSet::new();
    for path in paths.filter(|path| !path.as_os_str().is_empty()) {
        // Git checks such a path out nowhere.
        if !is_inside(&path) {
            continue;
        }
        let parents = path.ancestors().skip(1);
        dirs.extend(parents.filter(|parent| !parent.as_os_str().is_empty()));
        let file = dir.join(path);
        // A submodule is an empty directory.
        if fs::symlink_metadata(&file).is_ok_and(|found| found.is_dir()) {
            dirs.insert(path);
        } else {
            unless_gone(fs::remove_file(file))?;
        }
    }
    // Those further down come first.
    for made in dirs.into_iter().rev() {
        match unless_gone(fs::remove_dir(dir.join(made))) {
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            removed => removed?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn found(vcs: VcsMode, repository: RepositoryContent, branch: Option<&str>) -> Checkouts {
        Checkouts::read(SpaceIpcResponse::Checkouts {
            mountpoint: "/home/dev/my space".into(),
            vcs,
            repository,
            branch: branch.map(str::to_owned),
            workspaces: vec![
                WorkspaceCheckout {
                    workspace: WorkspaceName::new("agent-1").unwrap(),
                    state: CheckoutState::Empty,
                },
                WorkspaceCheckout {
                    workspace: WorkspaceName::new("main").unwrap(),
                    state: CheckoutState::Empty,
                },
                WorkspaceCheckout {
                    workspace: WorkspaceName::new("own").unwrap(),
                    state: CheckoutState::OwnRepository,
                },
            ],
        })
        .unwrap()
    }

    fn begin(found: &Checkouts, host: Host<'_>, workspace: &str) -> Option<String> {
        let space = SpaceName::new("work").unwrap();
        found.begin(host, &space, &WorkspaceName::new(workspace).unwrap())
    }

    #[test]
    fn an_empty_workspace_is_named_with_the_commands_for_its_space() {
        use RepositoryContent::{Empty, Filled, Unread};
        let here = |found: &Checkouts, workspace| begin(found, Host::Here, workspace).unwrap();
        let both = found(VcsMode::Both, Filled, Some("main"));
        let run = "kleya space ws attach work agent-1 --from main";
        assert_eq!(
            here(&both, "agent-1"),
            format!(
                "workspace 'agent-1' is empty: git and jj find no repository in it yet. To check \
                 out 'main' there, run: {run} (by hand: cd '/home/dev/my space/repo' && git \
                 worktree add --detach ../ws/agent-1 main && cd ../ws/agent-1 && jj git init \
                 --colocate)"
            )
        );
        let git = found(VcsMode::Git, Filled, Some("main"));
        assert!(here(&git, "agent-1").ends_with("add -b agent-1 ../ws/agent-1 main)"));
        assert!(here(&git, "main").ends_with("git worktree add ../ws/main main)"));
        for unnamed in [None, Some("-f")] {
            let line = here(&found(VcsMode::Jj, Filled, unnamed), "agent-1");
            assert!(line.contains("out a revision there"), "{line}");
            assert!(line.contains("--from <REVISION> (by hand"), "{line}");
        }
        let unread = here(&found(VcsMode::Both, Unread, None), "agent-1");
        assert!(unread.ends_with("--from <REVISION>"), "{unread}");

        let new = here(&found(VcsMode::Both, Empty, None), "agent-1");
        let project = "cd '/home/dev/my space/repo' && git worktree add --orphan -b main \
                       ../ws/agent-1 && cd ../ws/agent-1 && jj git init --colocate";
        assert!(new.ends_with(&format!("run: {project}")), "{new}");
        let new = here(&found(VcsMode::Git, Empty, None), "agent-1");
        assert!(new.ends_with("-b main ../ws/agent-1"), "{new}");

        for quiet in ["own", "not-held"] {
            assert_eq!(begin(&both, Host::Here, quiet), None);
        }
    }

    #[test]
    fn the_reason_of_a_program_is_its_whole_error_without_advice() {
        for (printed, told) in [
            (
                "Preparing worktree\nfatal: 'x' is a missing but already registered worktree;\n\
                 use 'add -f' to override\n",
                "fatal: 'x' is a missing but already registered worktree; use 'add -f' to override",
            ),
            (
                "Warning: a\nError: The target repo already exists\nHint: b\n",
                "Error: The target repo already exists",
            ),
            ("one\nbad\n\nhint: c\nhint: d\n", "bad"),
            ("hint: c\n", "it printed no reason"),
            ("\n", "it printed no reason"),
            ("", "it printed no reason"),
        ] {
            assert_eq!(reason(printed), told, "{printed}");
        }
    }

    #[test]
    fn only_listed_files_and_directories_without_others_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("ws");
        for made in ["a/b", "kept", "module", "full"] {
            fs::create_dir_all(dir.join(made)).unwrap();
        }
        for file in [
            "a/b/c",
            "top",
            "kept/listed",
            "kept/mine",
            "full/mine",
            "../out",
        ] {
            fs::write(dir.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink("kept", dir.join("link")).unwrap();
        let out = dir.join("../out").display().to_string();
        let listed =
            format!("a/b/c\0top\0kept/listed\0module\0full\0link\0gone/x\0../out\0{out}\0");
        remove_listed(&dir, listed.as_bytes()).unwrap();
        let names = |dir: &Path| {
            let names = fs::read_dir(dir).unwrap();
            let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            names.collect::<BTreeSet<_>>()
        };
        assert_eq!(names(&dir), BTreeSet::from(["full".into(), "kept".into()]));
        for left in ["full", "kept"] {
            assert_eq!(names(&dir.join(left)), BTreeSet::from(["mine".into()]));
        }
        assert!(temp.path().join("out").exists());
        remove_listed(&dir, b"").unwrap();
        // Somebody has put a file in the place of a directory.
        fs::write(dir.join("file"), "").unwrap();
        remove_listed(&dir, b"file/below/x\0").unwrap();
        assert!(dir.join("file").exists());
        // Root may do everything.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let closed = dir.join("closed");
        fs::create_dir_all(closed.join("below")).unwrap();
        let mode = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        let removed = remove_listed(&dir, b"closed/below/gone\0");
        mode(0o700);
        assert!(removed.is_err());
    }

    #[test]
    fn a_node_is_named_with_a_command_that_runs_there() {
        let on = Host::Node("dev");
        let both = found(VcsMode::Both, RepositoryContent::Filled, Some("a'b"));
        let line = begin(&both, on, "agent-1").unwrap();
        assert!(line.starts_with("on node 'dev', workspace 'agent-1' is empty: "));
        let run = r"kleya node exec dev -- kleya space ws attach work agent-1 --from 'a'\''b'";
        assert!(line.ends_with(run), "{line}");
        let new = found(VcsMode::Both, RepositoryContent::Empty, None);
        let line = begin(&new, on, "agent-1").unwrap();
        let run = r"run: kleya node exec dev -- sh -c 'cd '\''/home/dev/my space/repo'\'' && git ";
        assert!(line.contains(run), "{line}");
        assert!(line.ends_with("jj git init --colocate'"), "{line}");
    }
}

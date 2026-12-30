//! `kleya library use`, and the part of `kleya library status` for this machine and its projects.
//!
//! Neither needs a Node, a daemon or a cloud account.

use super::{
    advice, home, load_from, locate, mounts,
    nodes::INTERRUPTED,
    project::{self, Done, Seen, Wanted},
    status::{At, Here, LibraryNodeStatus, State},
};
use crate::{caller::Kleya, clap_args::LibraryUseArgs, envelope, output};
use kleya_core::{Error, Result};
use library_store::{HomeLock, Locking, Options, Request, Runs, Surroundings, Used, UserSet};
use node_core::library::{
    limits::LIBRARY_LOCK_WAIT_SECONDS, HarnessId, Library, LibraryItemState, LibraryOutcome,
    LibraryServerName,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const LOCK_WAIT: Duration = Duration::from_secs(LIBRARY_LOCK_WAIT_SECONDS);
/// State of all sets, below the home directory.
const SETS: &str = ".config/kleya/in-use";

/// This machine as the store needs to know it.
pub(super) struct Machine {
    pub home: PathBuf,
    variables: BTreeMap<String, OsString>,
    pub spaces: Vec<PathBuf>,
    pub search_path: String,
}

impl Machine {
    pub fn new() -> Result<Self> {
        // Without a slash at its end or a `.` in it.
        let home: PathBuf = home()?.components().collect();
        let names = HarnessId::ALL.map(HarnessId::directory_variables);
        let variables = names.iter().flat_map(|names| names.iter());
        let variables =
            variables.filter_map(|name| Some(((*name).to_owned(), std::env::var_os(name)?)));
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        Ok(Self {
            home,
            variables: variables.collect(),
            spaces: mounts::of_spaces()?,
            search_path: search_path.to_string_lossy().into_owned(),
        })
    }

    /// The directory for all sets.
    pub fn sets(&self) -> PathBuf {
        self.home.join(SETS)
    }

    /// The directory that the variable `name` of a harness names, if it is absolute.
    pub fn directory_in(&self, name: &str) -> Option<PathBuf> {
        let directory = self.variables.get(name).map(PathBuf::from);
        directory.filter(|directory| directory.is_absolute())
    }

    /// Remove what `kleya library run` has left for a harness that has ended. The caller has the
    /// lock. Nobody depends on it, so a failure is only told.
    pub fn tidy_runs(&self) {
        let tidied = self.with_surroundings(|around| {
            Runs::open(&self.home, self.sets(), around).and_then(|runs| runs.tidy())
        });
        if let Err(error) = tidied {
            tracing::warn!(%error, "what an earlier kleya library run has left is not removed");
        }
    }

    /// The state of the set of the user.
    fn state(&self) -> PathBuf {
        self.sets().join("user")
    }

    /// Wait until nobody else changes a Library in this home directory.
    pub fn lock(&self, cancel: &CancellationToken) -> Result<HomeLock> {
        lock_directory(&self.home, "this home directory", cancel)
    }

    pub fn with_surroundings<T>(&self, work: impl FnOnce(&Surroundings<'_>) -> T) -> T {
        let is_in_space = |path: &Path| {
            let mut spaces = self.spaces.iter();
            spaces.any(|space| mounts::is_below(path, space))
        };
        work(&Surroundings {
            variables: &self.variables,
            is_in_space: &is_in_space,
            search_path: &self.search_path,
        })
    }

    /// Open the set of the user and work with it while nobody else changes a Library.
    fn with_set(
        &self,
        is_change: bool,
        cancel: &CancellationToken,
        work: impl FnOnce(&mut UserSet<'_>, &Surroundings<'_>) -> Result<Used>,
    ) -> Result<Used> {
        let _lock = self.lock(cancel)?;
        if is_change {
            self.tidy_runs();
        }
        let state = self.state();
        self.with_surroundings(|around| {
            let mut set = UserSet::open(&self.home, &state, around)?;
            work(&mut set, around)
        })
    }
}

/// Lock a directory in which a Library is changed. `what` says which one, for a person.
pub(super) fn lock_directory(
    directory: &Path,
    what: &str,
    cancel: &CancellationToken,
) -> Result<HomeLock> {
    let reason = match HomeLock::wait_unless(directory, LOCK_WAIT, &|| cancel.is_cancelled())? {
        Locking::Held(lock) => return Ok(lock),
        Locking::Taken if cancel.is_cancelled() => return Err(Error::UserAborted),
        Locking::Taken => {
            format!("another program is changing a Library in {what}; try again")
        }
        Locking::Unsupported => format!(
            "the file system of {what} has no locks, so two commands could change a Library at once"
        ),
    };
    Err(Error::Io(io::Error::other(reason)))
}

/// From the first write on, an interrupt has to wait until the change is complete.
pub(super) fn refuse_cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::UserAborted);
    }
    Ok(())
}

/// What `kleya library use` was asked for, for a thread of its own.
struct Asked {
    /// None for `--none`.
    library: Option<(Library, PathBuf)>,
    harnesses: Vec<HarnessId>,
    follow_links: bool,
    /// Where the project is, or none for the user.
    project: Option<PathBuf>,
    options: Options,
}

impl Asked {
    fn new(args: &LibraryUseArgs) -> Result<Self> {
        let read = |argument: &str| {
            let (path, expected) = locate(argument)?;
            let (library, _) = load_from(&path, expected.as_ref())?;
            Ok::<_, Error>((library, std::path::absolute(&path)?))
        };
        Ok(Self {
            library: args.library.as_deref().map(read).transpose()?,
            harnesses: args.harnesses.clone(),
            follow_links: args.follow_links,
            project: args.project.clone(),
            options: Options {
                dry_run: args.dry_run,
                force: args.force,
            },
        })
    }

    fn harnesses(&self) -> Option<&[HarnessId]> {
        Some(self.harnesses.as_slice()).filter(|names| !names.is_empty())
    }

    fn change(&self, machine: &Machine, cancel: &CancellationToken) -> Result<Done> {
        let Some(directory) = &self.project else {
            return self.change_user(machine, cancel).map(Done::for_user);
        };
        let Some((library, source)) = &self.library else {
            return project::remove(machine, directory, self.options, cancel);
        };
        let wanted = Wanted {
            library,
            source,
            harnesses: self.harnesses(),
        };
        project::install(machine, directory, &wanted, self.options, cancel)
    }

    fn change_user(&self, machine: &Machine, cancel: &CancellationToken) -> Result<Used> {
        let begin = || refuse_cancelled(cancel);
        machine.with_set(!self.options.dry_run, cancel, |set, around| {
            let Some((library, source)) = &self.library else {
                return set.remove(self.options, &begin);
            };
            let request = Request {
                library,
                source,
                harnesses: self.harnesses(),
                follow_links: self.follow_links,
                options: self.options,
            };
            set.install(request, around, &begin)
        })
    }
}

/// Do blocking work beside the runtime, which notices an interrupt meanwhile.
pub(super) async fn beside<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| Error::Io(io::Error::other(error)))
}

/// Run `kleya library use`.
pub(super) async fn change(args: &LibraryUseArgs, cancel: &CancellationToken) -> Result<i32> {
    let asked = Asked::new(args)?;
    let machine = Machine::new()?;
    let token = cancel.clone();
    let done = beside(move || {
        let done = asked.change(&machine, &token);
        (done, machine)
    });
    let (done, machine) = done.await?;
    let (result, done) = match done {
        Ok(done) => {
            let report = done.used.report.clone();
            let path = done.path.as_ref().unwrap_or(&machine.home);
            let at = at(args.project.is_some(), path);
            (LibraryNodeStatus::changed(at, report), Some(done))
        }
        // Nothing was written, or the operator has to correct the command.
        Err(error @ (Error::UserAborted | Error::ConfigInvalid { .. })) => return Err(error),
        Err(error) => {
            let path = match &args.project {
                Some(directory) => &project::name_of(directory, &machine)?,
                None => &machine.home,
            };
            let at = at(args.project.is_some(), path);
            (LibraryNodeStatus::failed(at, None, &error), None)
        }
    };
    if args.json {
        envelope::print_json_list(std::slice::from_ref(&result))?;
    } else {
        result.print_change()?;
    }
    result.warn_of_loose_files();
    match &done {
        Some(done) if done.path.is_some() => advice::on_project(done, args.none),
        Some(done) => advise(&done.used, &machine, args),
        None => {}
    }
    if cancel.is_cancelled() {
        return Ok(INTERRUPTED);
    }
    Ok(result.code_of_change())
}

fn at(is_project: bool, path: &Path) -> At<'_> {
    if is_project {
        At::Project(path)
    } else {
        At::Machine(path)
    }
}

/// Compare the set of the user and those of projects with their files and with `named`, or else
/// with the Library from which each was made. `is_every` asks for the sets of all projects, and not
/// only for that of the current directory.
pub(super) async fn status(
    named: Option<&Library>,
    is_every: bool,
    cancel: &CancellationToken,
) -> Result<Vec<LibraryNodeStatus>> {
    let machine = Arc::new(Machine::new()?);
    let (own, token) = (Arc::clone(&machine), cancel.clone());
    let answer = beside(move || {
        if !own.state().try_exists()? {
            // Neither a lock nor a daemon is needed to know that.
            return Ok(Used::none());
        }
        let look = |set: &mut UserSet<'_>, around: &Surroundings<'_>| set.status(around);
        own.with_set(false, &token, look)
    });
    let mut all = vec![compared(At::Machine(&machine.home), answer.await?, named)?];
    // A set that cannot be found must not hide the one of the user.
    let sets = machine.sets();
    match project::status(&machine, is_every, cancel).await {
        Ok(seen) => {
            for Seen { path, used } in seen {
                all.push(compared(At::Project(&path), used, named)?);
            }
        }
        Err(error) => all.push(compared(At::Project(&sets), Err(error), named)?),
    }
    Ok(all)
}

/// What `used` means for the operator.
fn compared(at: At<'_>, used: Result<Used>, named: Option<&Library>) -> Result<LibraryNodeStatus> {
    let used = match used {
        Ok(used) => used,
        Err(Error::UserAborted) => return Err(Error::UserAborted),
        Err(error) => {
            let state = Some(State::Unreachable);
            return Ok(LibraryNodeStatus::failed(at, state, &error));
        }
    };
    let source = used.source.as_deref().filter(|_| named.is_none());
    let source = source.and_then(|path| load_from(path, None).ok());
    let library = named.or(source.as_ref().map(|(library, _)| library));
    let here = library.map_or(Here::Unknown, |library| {
        Here::Is(&library.index().name, library.digest())
    });
    for moved in &used.moved {
        output::hint(format_args!(
            "{} of the set is at {}, and its harness now looks at {}; to move it, run \
             {Kleya} library use again",
            moved.place,
            moved.from.display(),
            moved.to.display()
        ));
    }
    tell_left_out(&used.left_out);
    Ok(LibraryNodeStatus::reported(at, used.report, here))
}

pub(super) fn tell_left_out(servers: &[LibraryServerName]) {
    for server in servers {
        output::hint(format_args!(
            "the server '{server}' is left out, because it needs a credential, which this version \
             of kleya cannot give to a server on this machine"
        ));
    }
}

/// The directory at or above `path` that is a repository.
fn repository_of(path: &Path) -> Option<&Path> {
    let is_repository = |path: &&Path| [".git", ".jj"].iter().any(|name| path.join(name).exists());
    path.ancestors().find(is_repository)
}

/// The repositories in which `files` appear. One above the home directory is not the operator's.
fn repositories_of<'a>(files: &'a [PathBuf], home: &Path) -> BTreeSet<&'a Path> {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let directories: BTreeSet<&Path> = files.iter().filter_map(|file| file.parent()).collect();
    let found = directories.into_iter().filter_map(|directory| {
        let repository = repository_of(directory)?;
        (repository.starts_with(&home) || !directory.starts_with(&home)).then_some(repository)
    });
    found.collect()
}

/// Say on stderr what the operator should know or do about the change.
fn advise(used: &Used, machine: &Machine, args: &LibraryUseArgs) {
    let outcome = used.report.outcome;
    let is_refused = outcome == LibraryOutcome::Refused;
    for (path, variable) in &used.led {
        match variable {
            Some(name) => output::hint(format_args!("{name} leads to {}", path.display())),
            // A refusal says more about each link below.
            None if is_refused => {}
            None => output::hint(format_args!("a symlink leads to {}", path.display())),
        }
    }
    if is_refused {
        advise_refused(used);
        return;
    }
    tell_left_out(&used.left_out);
    for path in &used.outdated {
        output::hint(format_args!(
            "{} was changed by another program since, so only the entries of Kleya were changed, \
             and its layout can differ from the one before",
            path.display()
        ));
    }
    if args.none {
        if outcome == LibraryOutcome::Changed {
            output::hint(
                "end every harness that still runs: it can write entries of the Library back",
            );
        }
        return;
    }
    for repository in repositories_of(&used.files, &machine.home) {
        output::hint(format_args!(
            "files of the Library appear in your repository {}",
            repository.display()
        ));
    }
    if outcome == LibraryOutcome::Changed {
        output::hint("harnesses that run already:");
        for harness in &used.harnesses {
            output::hint(format_args!("  {harness}: {}", notice_of(*harness)));
        }
        output::hint(format_args!(
            "end them before you run {Kleya} library use --none"
        ));
    }
}

fn advise_refused(used: &Used) {
    let has = |state| used.report.items.iter().any(|item| item.state == state);
    output::hint("nothing was changed on this machine");
    if has(LibraryItemState::Conflict) {
        output::hint(
            "  Kleya never replaces what it did not write: resolve each conflict, or name the \
             other harnesses with --harness",
        );
    }
    if has(LibraryItemState::Modified) || has(LibraryItemState::Missing) {
        output::hint("  --force gives up what was modified or is missing");
    }
    for link in &used.blocked_links {
        if !link.is_usable {
            output::hint(format_args!(
                "  {} is a symlink to {}, which Kleya cannot use: it belongs to another user, or \
                 you cannot write there",
                link.at.display(),
                link.to.display()
            ));
            continue;
        }
        output::hint(format_args!(
            "  {} is a symlink, and the files would go to {}: add --follow-links to allow that",
            link.at.display(),
            link.to.display()
        ));
    }
}

/// How a session that runs gets the new set.
const fn notice_of(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::Antigravity => "restart it for the skills; /mcp reads the servers again",
        HarnessId::ClaudeCode => "has the skills at once; /reload-plugins reads the servers again",
        HarnessId::Codex => "has the skills at once; restart it for the servers",
        HarnessId::Grok => "restart it for the skills; /mcps and then r reads the servers again",
        HarnessId::Kiro => "restart it for the skills; it reads the servers again by itself",
        HarnessId::Omp => "restart it for the skills; /mcp reload reads the servers again",
        HarnessId::Opencode => "restart it; for version 2, run opencode service restart",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_is_found_at_or_above_a_path() {
        let root = tempfile::tempdir().unwrap();
        let below = root.path().join("a/b/c");
        std::fs::create_dir_all(&below).unwrap();
        for name in [".git", ".jj"] {
            let marker = root.path().join("a").join(name);
            std::fs::create_dir(&marker).unwrap();
            for path in [&below, &below.join("absent"), &root.path().join("a")] {
                assert_eq!(repository_of(path), Some(root.path().join("a").as_path()));
            }
            std::fs::remove_dir(&marker).unwrap();
        }
    }

    #[test]
    fn the_repositories_of_the_operator_are_those_with_a_file() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        for name in [".git", "home/.claude/.git", "home/unused/.git", "dot/.jj"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let files = ["home/.claude/skills/a/b", "home/.codex/c", "dot/kiro.json"];
        let files = files.map(|file| root.join(file));
        let found = repositories_of(&files, &root.join("home"));
        let expected = [root.join("dot"), root.join("home/.claude")];
        assert!(found.into_iter().eq(expected.iter()), "{expected:?}");
        // The whole home directory.
        std::fs::create_dir(root.join("home/.git")).unwrap();
        assert_eq!(repositories_of(&files, &root.join("home")).len(), 3);
    }
}

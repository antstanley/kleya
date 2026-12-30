//! `kleya library use`, and the part of `kleya library status` for this machine.
//!
//! Neither needs a Node, a daemon or a cloud account.

use super::{
    home, load_from, locate, mounts,
    nodes::INTERRUPTED,
    status::{At, Here, LibraryNodeStatus, State},
};
use crate::{caller::Kleya, clap_args::LibraryUseArgs, envelope, output};
use kleya_core::{Error, Result};
use library_store::{HomeLock, Locking, Options, Request, Surroundings, Used, UserSet};
use node_core::library::{
    limits::LIBRARY_LOCK_WAIT_SECONDS, HarnessId, Library, LibraryItemState, LibraryOutcome,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const LOCK_WAIT: Duration = Duration::from_secs(LIBRARY_LOCK_WAIT_SECONDS);
/// State of the set of the user, below the home directory.
const STATE: &str = ".config/kleya/in-use/user";

/// This machine as the store needs to know it.
struct Machine {
    home: PathBuf,
    state: PathBuf,
    variables: BTreeMap<String, OsString>,
    spaces: Vec<PathBuf>,
    search_path: String,
}

impl Machine {
    fn new() -> Result<Self> {
        // Without a slash at its end or a `.` in it.
        let home: PathBuf = home()?.components().collect();
        let names = HarnessId::ALL.map(HarnessId::directory_variables);
        let variables = names.iter().flat_map(|names| names.iter());
        let variables =
            variables.filter_map(|name| Some(((*name).to_owned(), std::env::var_os(name)?)));
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        Ok(Self {
            state: home.join(STATE),
            home,
            variables: variables.collect(),
            spaces: mounts::of_spaces()?,
            search_path: search_path.to_string_lossy().into_owned(),
        })
    }

    fn name(&self) -> String {
        self.home.display().to_string()
    }

    /// Open the set and work with it while nobody else changes a Library in this home directory.
    fn with_set(
        &self,
        cancel: &CancellationToken,
        work: impl FnOnce(&mut UserSet<'_>, &Surroundings<'_>) -> Result<Used>,
    ) -> Result<Used> {
        let is_in_space = |path: &Path| {
            let mut spaces = self.spaces.iter();
            spaces.any(|space| mounts::is_below(path, space))
        };
        let around = Surroundings {
            variables: &self.variables,
            is_in_space: &is_in_space,
            search_path: &self.search_path,
        };
        let failure = |reason: &str| Err(Error::Io(io::Error::other(reason)));
        let locking = HomeLock::wait_unless(&self.home, LOCK_WAIT, &|| cancel.is_cancelled())?;
        let _lock =
            match locking {
                Locking::Held(lock) => lock,
                Locking::Taken if cancel.is_cancelled() => return Err(Error::UserAborted),
                Locking::Taken => {
                    return failure(
                        "another program is changing a Library in this home directory; try again",
                    )
                }
                Locking::Unsupported => return failure(
                    "the file system of the home directory has no locks, so two commands could \
                     change a Library at once",
                ),
            };
        let mut set = UserSet::open(&self.home, &self.state, &around)?;
        work(&mut set, &around)
    }
}

/// What `kleya library use` was asked for, for a thread of its own.
struct Asked {
    /// None for `--none`.
    library: Option<(Library, PathBuf)>,
    harnesses: Vec<HarnessId>,
    follow_links: bool,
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
            options: Options {
                dry_run: args.dry_run,
                force: args.force,
            },
        })
    }

    fn change(&self, machine: &Machine, cancel: &CancellationToken) -> Result<Used> {
        // From the first write on, an interrupt has to wait until the change is complete.
        let begin = || {
            if cancel.is_cancelled() {
                return Err(Error::UserAborted);
            }
            Ok(())
        };
        machine.with_set(cancel, |set, around| {
            let Some((library, source)) = &self.library else {
                return set.remove(self.options, &begin);
            };
            let harnesses = Some(self.harnesses.as_slice()).filter(|names| !names.is_empty());
            let request = Request {
                library,
                source,
                harnesses,
                follow_links: self.follow_links,
                options: self.options,
            };
            set.install(request, around, &begin)
        })
    }
}

/// Do blocking work beside the runtime, which notices an interrupt meanwhile.
async fn beside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| Error::Io(io::Error::other(error)))
}

/// Run `kleya library use`.
pub(super) async fn change(args: &LibraryUseArgs, cancel: &CancellationToken) -> Result<i32> {
    let asked = Asked::new(args)?;
    let machine = Machine::new()?;
    let name = machine.name();
    let token = cancel.clone();
    let done = beside(move || {
        let done = asked.change(&machine, &token);
        (done, machine)
    });
    let (done, machine) = done.await?;
    let (result, used) = match done {
        Ok(used) => {
            let report = used.report.clone();
            (
                LibraryNodeStatus::changed(At::Machine(&name), report),
                Some(used),
            )
        }
        // Nothing was written, or the operator has to correct the command.
        Err(error @ (Error::UserAborted | Error::ConfigInvalid { .. })) => return Err(error),
        Err(error) => (
            LibraryNodeStatus::failed(At::Machine(&name), None, &error),
            None,
        ),
    };
    if args.json {
        envelope::print_json_list(std::slice::from_ref(&result))?;
    } else {
        result.print_change()?;
    }
    result.warn_of_loose_files();
    if let Some(used) = &used {
        advise(used, &machine, args);
    }
    if cancel.is_cancelled() {
        return Ok(INTERRUPTED);
    }
    Ok(result.code_of_change())
}

/// Compare the set of the user with its files and with `named`, or else with the Library from which
/// it was made.
pub(super) async fn status(
    named: Option<&Library>,
    cancel: &CancellationToken,
) -> Result<LibraryNodeStatus> {
    let machine = Machine::new()?;
    let name = machine.name();
    let token = cancel.clone();
    let answer = beside(move || {
        if !machine.state.try_exists()? {
            // Neither a lock nor a daemon is needed to know that.
            return Ok(None);
        }
        let look = |set: &mut UserSet<'_>, around: &Surroundings<'_>| set.status(around);
        machine.with_set(&token, look).map(Some)
    });
    let at = At::Machine(&name);
    let used = match answer.await? {
        Ok(Some(used)) => used,
        Ok(None) => {
            return Ok(LibraryNodeStatus::reported(
                at,
                Used::none().report,
                Here::Unknown,
            ))
        }
        Err(Error::UserAborted) => return Err(Error::UserAborted),
        Err(error) => {
            return Ok(LibraryNodeStatus::failed(
                at,
                Some(State::Unreachable),
                &error,
            ))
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
    tell_left_out(&used);
    Ok(LibraryNodeStatus::reported(at, used.report, here))
}

fn tell_left_out(used: &Used) {
    for server in &used.left_out {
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
    tell_left_out(used);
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

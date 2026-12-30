//! The project that `kleya library use --project` and `status` work on.

use super::{
    here::{beside, lock_directory, refuse_cancelled, Machine},
    invalid, mounts,
    repository::{has, WorkingCopy, MARKERS},
};
use crate::node::random_digest;
use kleya_core::{Error, Result};
use library_store::{
    permissions_in, Grants, HomeLock, KnownProject, Options, Permissions, ProjectSet, Projects,
    Repository, Request, Used, SET_ID_DIGITS,
};
use node_core::library::{
    harness::{servers_that_omp_finds, Receivers},
    HarnessId, Library, LibraryServerName,
};
use std::{
    collections::BTreeSet,
    io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// The file that makes a directory a local copy of a Space.
const COPY_ID: &str = ".kleya/copy-id";
/// What to do where a project cannot have files.
const WITHOUT_FILES: &str = "To start a harness with a Library and without a file in the project, \
                             run kleya library run";

/// The root of a project, whose path has no links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Root(PathBuf);

/// A directory by its numbers, because it can have several names.
fn id_of(directory: &Path) -> Result<(u64, u64)> {
    let found = std::fs::metadata(directory)?;
    Ok((found.dev(), found.ino()))
}

impl Root {
    /// The project that `directory` is in.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if Kleya cannot have files there.
    pub fn of(directory: &Path, machine: &Machine) -> Result<Self> {
        let path = std::path::absolute(directory)?;
        // Before anything looks at it, because a Space whose daemon is gone never answers.
        refuse_space(&path, &machine.spaces)?;
        let path = path.canonicalize().map_err(|error| {
            let path = path.display();
            invalid(format!("the project {path} cannot be opened: {error}"))
        })?;
        refuse_space(&path, &machine.spaces)?;
        if !path.is_dir() {
            return Err(invalid(format!("{} is no directory", path.display())));
        }
        let home = machine.home.canonicalize()?;
        let root = Self::nearest(&path, &home)?.to_path_buf();
        Self::check(&root, &home)?;
        Ok(Self(root))
    }

    /// The nearest repository at or above `path` and below `home`, or else `path`.
    fn nearest<'a>(path: &'a Path, home: &Path) -> Result<&'a Path> {
        let home = id_of(home)?;
        let mut repository = None;
        for directory in path.ancestors() {
            if id_of(directory)? == home {
                break;
            }
            if repository.is_none() && MARKERS.iter().any(|name| has(directory, name)) {
                repository = Some(directory);
            }
        }
        Ok(repository.unwrap_or(path))
    }

    fn check(root: &Path, home: &Path) -> Result<()> {
        let (id, shown) = (id_of(root)?, root.display());
        for above in home.ancestors() {
            if id_of(above)? == id {
                return Err(invalid(format!(
                    "{shown} is your home directory or above it, and so no project. Name the \
                     project with --project=DIR"
                )));
            }
        }
        if root.to_str().is_none() {
            return Err(invalid(format!("the path {shown} is not UTF-8")));
        }
        if let Some(copy) = root.ancestors().find(|path| has(path, COPY_ID)) {
            return Err(invalid(format!(
                "the project is in the local copy {} of a Space. The files would reach other \
                 hosts, which do not have what they refer to. {WITHOUT_FILES}",
                copy.display()
            )));
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

fn refuse_space(path: &Path, spaces: &[PathBuf]) -> Result<()> {
    let space = spaces.iter().find(|space| mounts::is_below(path, space));
    space.map_or(Ok(()), |space| {
        Err(invalid(format!(
            "the project is in the Space that is mounted at {}. The files would reach other \
             hosts, which do not have what they refer to. {WITHOUT_FILES}",
            space.display()
        )))
    })
}

/// Refuse a directory on the way to one of `paths` that is a Space or a repository of its own, such
/// as a submodule. Nobody has searched its commits, and the locks of the project do not cover it.
fn refuse_foreign(root: &Path, paths: &BTreeSet<String>, spaces: &[PathBuf]) -> Result<()> {
    for path in paths {
        let path = root.join(path);
        // First, because a Space whose daemon is gone never answers.
        refuse_space(&path, spaces)?;
        let above = path.ancestors().skip(1);
        let above: Vec<_> = above.take_while(|above| *above != root).collect();
        for directory in above.into_iter().rev() {
            let found = directory.symlink_metadata();
            if !found.is_ok_and(|found| found.is_dir()) {
                // A link or a file is a conflict, and nothing is looked for behind it.
                break;
            }
            if MARKERS.iter().any(|name| has(directory, name)) {
                return Err(invalid(format!(
                    "{} is a repository of its own, such as a submodule, and Kleya puts no files \
                     there. Name the harnesses that do not use this directory with --harness",
                    directory.display()
                )));
            }
        }
    }
    Ok(())
}

/// The path of the project that `directory` is in, for a message.
pub(super) fn name_of(directory: &Path, machine: &Machine) -> Result<PathBuf> {
    let root = Root::of(directory, machine).map(|root| root.0);
    root.or_else(|_| Ok(std::path::absolute(directory)?))
}

/// What was done with a set, and where.
pub(super) struct Done {
    /// The root of the project, or none for the user.
    pub path: Option<PathBuf>,
    pub used: Used,
    /// The project is not there any more.
    pub is_gone: bool,
    /// The project is an additional working copy of Git.
    pub is_worktree: bool,
    /// Servers that OMP starts too, although the set does not have them for it.
    pub found_by_omp: BTreeSet<LibraryServerName>,
}

impl Done {
    pub fn for_user(used: Used) -> Self {
        Self {
            path: None,
            used,
            is_gone: false,
            is_worktree: false,
            found_by_omp: BTreeSet::new(),
        }
    }

    fn in_project(path: &Path, used: Used) -> Self {
        Self {
            path: Some(path.to_path_buf()),
            ..Self::for_user(used)
        }
    }
}

/// What `kleya library use --project` installs.
pub(super) struct Wanted<'a> {
    pub library: &'a Library,
    /// Absolute path from which it was read.
    pub source: &'a Path,
    /// The harnesses that get it, or none for all of the Library.
    pub harnesses: Option<&'a [HarnessId]>,
    /// The servers that may get secrets.
    pub grants: Option<&'a Grants>,
}

fn projects(machine: &Machine) -> Result<Projects<'_>> {
    machine.with_surroundings(|around| Projects::open(&machine.home, machine.sets(), around))
}

/// Lock a project, after the home directory.
fn lock(root: &Path, cancel: &CancellationToken) -> Result<HomeLock> {
    lock_directory(root, "this project", cancel)
}

/// What the set of the project that `directory` is in allows now. Needs no lock.
pub(super) fn permissions(machine: &Machine, directory: &Path) -> Result<Permissions> {
    let root = Root::of(directory, machine)?;
    let state = projects(machine)?.find(root.path())?;
    state.map_or_else(|| Ok(Permissions::new()), |state| permissions_in(&state))
}

/// Install a Library in the project that `directory` is in.
pub(super) fn install(
    machine: &Machine,
    directory: &Path,
    wanted: &Wanted<'_>,
    options: Options,
    cancel: &CancellationToken,
) -> Result<Done> {
    let root = Root::of(directory, machine)?;
    let paths = ProjectSet::paths_of(wanted.library, wanted.harnesses, wanted.grants)?;
    refuse_foreign(root.path(), &paths, &machine.spaces)?;
    let repository = WorkingCopy::around(root.path(), machine.search_path.as_ref())?;
    // It can take long, so nobody has to wait for a lock meanwhile.
    let ever_tracked = match &repository {
        Some(repository) => repository.ever_tracked(&paths, &|| cancel.is_cancelled())?,
        None => BTreeSet::new(),
    };
    let _home = machine.lock(cancel)?;
    let _root = lock(root.path(), cancel)?;
    let projects = projects(machine)?;
    if !options.dry_run {
        machine.tidy_runs();
        projects.tidy()?;
    }
    let state = match projects.find(root.path())? {
        Some(state) => state,
        None => projects.new_state(&new_id()?)?,
    };
    let is_worktree = repository.as_ref().is_some_and(WorkingCopy::is_worktree);
    let asked = repository.as_ref().map(|found| found as &dyn Repository);
    let mut set = ProjectSet::open(&machine.home, root.path(), &state, asked)?;
    let request = Request {
        library: wanted.library,
        source: wanted.source,
        harnesses: wanted.harnesses,
        follow_links: false,
        grants: wanted.grants,
        options,
    };
    let used = machine.with_surroundings(|around| {
        set.install(request, &ever_tracked, around, &|| refuse_cancelled(cancel))
    })?;
    let receivers = Receivers {
        started: used.allowed.iter().map(|one| one.server.clone()).collect(),
        ..Receivers::default()
    };
    let found_by_omp = servers_that_omp_finds(wanted.library, &used.harnesses, &receivers);
    Ok(Done {
        is_worktree,
        found_by_omp,
        ..Done::in_project(root.path(), used)
    })
}

pub(super) fn new_id() -> Result<String> {
    let digits = random_digest()?
        .as_str()
        .chars()
        .take(SET_ID_DIGITS)
        .collect();
    Ok(digits)
}

/// The path that `directory` has or had, with the links in the part that is still there resolved.
fn former_path(directory: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(directory)?;
    for above in path.ancestors() {
        if let Ok(real) = above.canonicalize() {
            let below = path.strip_prefix(above).unwrap_or(Path::new(""));
            // Without a slash at its end if nothing is below.
            return Ok(real.join(below).components().collect());
        }
    }
    Ok(path)
}

/// Remove the set of the project that `directory` is in, or was.
pub(super) fn remove(
    machine: &Machine,
    directory: &Path,
    options: Options,
    cancel: &CancellationToken,
) -> Result<Done> {
    refuse_space(&std::path::absolute(directory)?, &machine.spaces)?;
    let is_there = directory.try_exists()?;
    let path = if is_there {
        Root::of(directory, machine)?.0
    } else {
        former_path(directory)?
    };
    if !machine.sets().try_exists()? {
        return Ok(Done::in_project(&path, Used::nothing_to_remove(options)));
    }
    let _home = machine.lock(cancel)?;
    let projects = projects(machine)?;
    if !options.dry_run {
        machine.tidy_runs();
        projects.tidy()?;
    }
    if is_there {
        let _root = lock(&path, cancel)?;
        if let Some(state) = projects.find(&path)? {
            let used = with_set(machine, &path, &state, |set| {
                set.remove(options, &|| refuse_cancelled(cancel))
            })?;
            return Ok(Done::in_project(&path, used));
        }
    }
    let gone = projects.gone(&path)?;
    if gone.is_empty() {
        return Ok(Done::in_project(&path, Used::nothing_to_remove(options)));
    }
    refuse_cancelled(cancel)?;
    if !options.dry_run {
        gone.iter().try_for_each(|state| projects.forget(state))?;
    }
    Ok(Done {
        is_gone: true,
        ..Done::in_project(&path, Used::forgotten(options))
    })
}

fn with_set<T>(
    machine: &Machine,
    root: &Path,
    state: &Path,
    work: impl FnOnce(&ProjectSet<'_>) -> Result<T>,
) -> Result<T> {
    let repository = WorkingCopy::around(root, machine.search_path.as_ref())?;
    let asked = repository.as_ref().map(|found| found as &dyn Repository);
    work(&ProjectSet::open(&machine.home, root, state, asked)?)
}

/// The set of a project as `kleya library status` shows it.
pub(super) struct Seen {
    /// The root of the project, or the state directory if nobody can tell which one it is.
    pub path: PathBuf,
    pub used: Result<Used>,
}

/// Look at the project of the current directory, or at every project that has a set.
pub(super) async fn status(
    machine: &Arc<Machine>,
    is_every: bool,
    cancel: &CancellationToken,
) -> Result<Vec<Seen>> {
    let (machine, cancel) = (Arc::clone(machine), cancel.clone());
    beside(move || look(&machine, is_every, &cancel)).await?
}

fn look(machine: &Machine, is_every: bool, cancel: &CancellationToken) -> Result<Vec<Seen>> {
    if !projects(machine)?.is_begun()? {
        return Ok(Vec::new());
    }
    let mut seen = Vec::new();
    // First, because a project that was moved gets its new path in the record.
    let current = std::env::current_dir().map_err(Error::from);
    let current = current.and_then(|directory| Root::of(&directory, machine));
    // A directory that cannot be a project has no set.
    if let Ok(Root(path)) = current {
        if let Some(state) = projects(machine)?.find(&path)? {
            seen.push((state.clone(), look_at(machine, path, &state, cancel)?));
        }
    }
    if is_every {
        for KnownProject { state, path } in projects(machine)?.list()? {
            if seen.iter().any(|(known, _)| *known == state) {
                continue;
            }
            let one = match path {
                Some(path) => look_at(machine, path, &state, cancel)?,
                None => Some(Seen {
                    path: state.clone(),
                    used: Err(Error::Io(io::Error::other("the set is damaged"))),
                }),
            };
            seen.push((state, one));
        }
    }
    let mut seen: Vec<Seen> = seen.into_iter().filter_map(|(_, seen)| seen).collect();
    seen.sort_by(|one, two| one.path.cmp(&two.path));
    Ok(seen)
}

/// Compare one set, or return none if there is no set any more.
fn look_at(
    machine: &Machine,
    path: PathBuf,
    state: &Path,
    cancel: &CancellationToken,
) -> Result<Option<Seen>> {
    match compare(machine, &path, state, cancel) {
        Err(Error::UserAborted) => Err(Error::UserAborted),
        Ok(used) if used.report.digest.is_none() => Ok(None),
        used => Ok(Some(Seen { path, used })),
    }
}

fn compare(
    machine: &Machine,
    path: &Path,
    state: &Path,
    cancel: &CancellationToken,
) -> Result<Used> {
    refuse_space(path, &machine.spaces)?;
    let gone = || {
        Error::Io(io::Error::other(
            "the project is gone, or another one is there",
        ))
    };
    if !path.is_dir() {
        return Err(gone());
    }
    let _home = machine.lock(cancel)?;
    let _root = lock(path, cancel)?;
    if projects(machine)?.find(path)?.as_deref() != Some(state) {
        return Err(gone());
    }
    machine.with_surroundings(|around| with_set(machine, path, state, |set| set.status(around)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_is_the_nearest_repository_below_the_home_directory() {
        let above = tempfile::tempdir().unwrap();
        let above = above.path().canonicalize().unwrap();
        let home = above.join("home");
        let paths = [
            ".git",
            "home/.git",
            "home/a/.jj",
            "home/a/b/c",
            "home/d/e",
            "x/y",
        ];
        for path in paths {
            std::fs::create_dir_all(above.join(path)).unwrap();
        }
        for (path, root) in [
            ("home/a", "home/a"),
            ("home/a/b/c", "home/a"),
            // The repository of the whole home directory is no project.
            ("home/d/e", "home/d/e"),
            ("home", "home"),
            ("x/y", ""),
        ] {
            let path = above.join(path);
            let found = Root::nearest(&path, &home).unwrap();
            assert_eq!(found, above.join(root).components().collect::<PathBuf>());
        }
        for refused in [&home, &above, Path::new("/")] {
            let error = Root::check(refused, &home).unwrap_err();
            assert_eq!(crate::exit_code::code_for(&error), 2);
        }
        Root::check(&home.join("a"), &home).unwrap();
        std::fs::create_dir(home.join("a/.kleya")).unwrap();
        Root::check(&home.join("a/b"), &home).unwrap();
        std::fs::write(home.join("a/.kleya/copy-id"), "").unwrap();
        for path in ["a", "a/b/c"] {
            let error = Root::check(&home.join(path), &home).unwrap_err();
            assert!(error.to_string().contains("local copy"), "{error}");
            assert!(error.to_string().contains("kleya library run"), "{error}");
        }
    }

    #[test]
    fn a_space_is_refused_before_anything_looks_at_it() {
        let spaces = [PathBuf::from("/home/a/work")];
        for path in ["/home/a/work", "/home/a/work/ws/x"] {
            let error = refuse_space(Path::new(path), &spaces).unwrap_err();
            assert!(error.to_string().contains("mounted at /home/a/work"));
            assert!(error.to_string().contains("kleya library run"));
        }
        // A Space in a project does not get the files.
        for path in ["/home/a", "/home/a/works"] {
            refuse_space(Path::new(path), &spaces).unwrap();
        }
    }

    #[test]
    fn a_directory_of_somebody_else_in_a_project_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let paths = BTreeSet::from([".a/skills/s".to_owned(), ".b/c".to_owned()]);
        let refused = |spaces: &[PathBuf]| {
            let refused = refuse_foreign(&root, &paths, spaces);
            refused.map_err(|error| error.to_string())
        };
        // The project itself is the repository that is searched.
        std::fs::create_dir(root.join(".git")).unwrap();
        refused(&[root.join(".c"), root.join(".b/other")]).unwrap();
        for space in [".b", ".b/c", ".a/skills"] {
            let error = refused(&[root.join(space)]).unwrap_err();
            assert!(error.contains("is in the Space"), "{error}");
        }
        for (directory, marker) in [(".a", ".git"), (".a/skills", ".jj")] {
            let marker = root.join(directory).join(marker);
            std::fs::create_dir_all(&marker).unwrap();
            let error = refused(&[]).unwrap_err();
            let shown = format!("{} is a repository", root.join(directory).display());
            assert!(error.contains(&shown), "{error}");
            std::fs::remove_dir(&marker).unwrap();
        }
        // What is in the place of a skill is a conflict, which says more.
        std::fs::create_dir_all(root.join(".a/skills/s/.git")).unwrap();
        // Nothing is looked for behind a link.
        std::os::unix::fs::symlink(".a/skills/s", root.join(".b")).unwrap();
        refused(&[]).unwrap();
    }

    #[test]
    fn a_path_that_is_gone_is_the_one_that_was_recorded() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().canonicalize().unwrap();
        std::fs::create_dir(real.join("a")).unwrap();
        std::os::unix::fs::symlink("a", real.join("link")).unwrap();
        for (path, former) in [("link/x/y", "a/x/y"), ("link", "a"), ("x/", "x")] {
            assert_eq!(former_path(&real.join(path)).unwrap(), real.join(former));
        }
    }

    #[test]
    fn the_name_of_a_set_is_random() {
        let (one, two) = (new_id().unwrap(), new_id().unwrap());
        assert_eq!((one.len(), two.len()), (SET_ID_DIGITS, SET_ID_DIGITS));
        assert_ne!(one, two);
    }
}

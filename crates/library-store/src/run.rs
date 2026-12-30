//! What `kleya library run` gives to one process of a harness: `~/.config/kleya/in-use/run/<id>/`.
//!
//! A process that ends cannot always clean up behind itself. So each run has a lock that the
//! harness and what it starts inherit, and whoever comes later removes a run whose lock is free.

use crate::{
    change::write_new_record,
    commands,
    contents::{mode, Contents},
    failure, invalid,
    lock::{HomeLock, Locking, SharedLock},
    permissions::{needed, Allowed, Grants, NeededSecret, RUNS},
    places::Places,
    plan,
    record::{Record, VERSION},
    state::State,
    tree::{Found, Tree},
    user::refuse_state_in_space,
    Surroundings,
};
use kleya_core::Result;
use node_core::library::{
    harness::{render_run, NodePaths, RenderedRun},
    HarnessId, Library, LibraryServerName,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// All runs of a home directory. The caller holds its lock.
pub struct Runs<'a> {
    home: &'a Path,
    /// The directory for all sets, also those that `kleya library use` installs.
    all: PathBuf,
}

/// A Library for one process, of which nothing is written yet.
#[derive(Debug)]
pub struct PlannedRun<'a> {
    library: &'a Library,
    harness: HarnessId,
    state: PathBuf,
    allowed: Allowed,
    /// Servers for which the harness itself has the credentials.
    in_environment: BTreeSet<LibraryServerName>,
    /// What the harness needs.
    pub rendered: RenderedRun,
}

/// A Library for one process. It stays while anybody has its lock.
#[derive(Debug)]
pub struct Run {
    lock: SharedLock,
    /// Servers whose program is not there.
    pub missing_commands: Vec<LibraryServerName>,
}

impl<'a> Runs<'a> {
    /// The runs below `all`, which is the directory for all sets of the operator with this home.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if they would be in a mounted Space.
    pub fn open(home: &'a Path, all: PathBuf, around: &Surroundings<'_>) -> Result<Self> {
        refuse_state_in_space(home, &home.canonicalize()?, &all, around)?;
        Ok(Self { home, all })
    }

    fn directory(&self) -> PathBuf {
        self.all.join(RUNS)
    }

    fn state<'s>(&'s self, own: &'s Path) -> State<'s> {
        State {
            home: self.home,
            all: self.all.clone(),
            own,
        }
    }

    /// Remove every run that no process uses any more. One that cannot be removed stays for the
    /// next time and is in nobody's way.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory with the runs cannot be read or removed.
    pub fn tidy(&self) -> Result<()> {
        let directory = self.directory();
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        for entry in entries.into_iter().flatten() {
            let state = entry?.path();
            let removed = match HomeLock::attempt(&state) {
                Ok(Locking::Held(_lock)) => self.state(&state).forget(),
                Ok(Locking::Taken | Locking::Unsupported) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = removed {
                tracing::warn!(%error, "what an earlier run has left is not removed");
            }
        }
        // One that ended early has left only a directory for others.
        self.state(&directory).remove()
    }

    /// Plan a run with the random name `id`. Writes nothing.
    ///
    /// `grants` names the servers that `kleya` starts with a secret, and `in_environment` those
    /// with a URL for which the harness gets the credentials in its environment.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `harness` cannot get this Library.
    pub fn plan<'l>(
        &self,
        id: &str,
        library: &'l Library,
        (harness, with_skills): (HarnessId, bool),
        grants: Option<&Grants>,
        in_environment: BTreeSet<LibraryServerName>,
    ) -> Result<PlannedRun<'l>> {
        debug_assert!(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let state = self.directory().join(id);
        let (Some(home), Some(own)) = (self.home.to_str(), state.to_str()) else {
            return Err(invalid("a path is not UTF-8"));
        };
        let paths = NodePaths::new(home, own)?;
        let allowed = Allowed::new(grants, (library, &[harness]), None, false)?;
        let mut receivers = allowed.receivers(&state);
        receivers.in_environment.clone_from(&in_environment);
        Ok(PlannedRun {
            rendered: render_run(library, &paths, harness, with_skills, &receivers)?,
            library,
            harness,
            state,
            allowed,
            in_environment,
        })
    }

    /// Write what the harness reads, and lock it.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if something cannot be written or locked. Nothing is left then.
    pub fn create(&self, planned: &PlannedRun<'_>, search_path: &str) -> Result<Run> {
        let state = self.state(&planned.state);
        let created = state
            .create()
            .and_then(|()| Self::fill(planned, search_path));
        if created.is_err() {
            if let Err(error) = state.forget() {
                tracing::warn!(%error, "what was written for the harness is not removed");
            }
        }
        created
    }

    fn fill(planned: &PlannedRun<'_>, search_path: &str) -> Result<Run> {
        let (library, state) = (planned.library, planned.state.as_path());
        // First, so that the next command leaves it alone as soon as this one ends its lock.
        let lock = SharedLock::take(state)?;
        let tree = Tree::open(state)?;
        let contents = Contents { tree: &tree, state };
        let has_secrets = !planned.allowed.permissions.is_empty();
        if has_secrets || !library.index().plugins.is_empty() {
            // Servers of a plugin start in its directory, and what gets a secret is read there.
            contents.install(library)?;
        }
        if has_secrets {
            contents.create_start_directory()?;
            write_new_record(&tree, &planned.record())?;
        }
        for (path, file) in &planned.rendered.files {
            let (bytes, _) = plan::contents_of(library, path, file)?;
            let new = (bytes, mode(file.executable));
            if !tree.write(path, new, (&Found::Absent, 0))? {
                return Err(failure(
                    "another program writes into the state directory of Kleya",
                ));
            }
        }
        let harnesses = [planned.harness];
        let missing = commands::missing(library, &contents.path(library.digest()), search_path);
        let missing = commands::missing_here(&missing, library, &harnesses, &planned.allowed);
        Ok(Run {
            lock,
            missing_commands: missing,
        })
    }
}

impl PlannedRun<'_> {
    /// Credentials of the servers that the harness does not get.
    #[must_use]
    pub fn left_out(&self) -> Vec<NeededSecret> {
        let is_missing = |name: &LibraryServerName| {
            !self.allowed.has(name) && !self.in_environment.contains(name)
        };
        needed(self.library, &[self.harness], is_missing)
    }

    /// What `kleya library start-server` reads. The run has no item in a file of a harness.
    fn record(&self) -> Record {
        let index = self.library.index();
        Record {
            version: VERSION,
            name: index.name.clone(),
            digest: self.library.digest().clone(),
            previous: None,
            plugins: index.plugins.clone(),
            files: BTreeMap::new(),
            configs: BTreeMap::new(),
            directories: BTreeSet::new(),
            set: Some(
                self.allowed
                    .set(String::new(), &[self.harness], Places::default()),
            ),
        }
    }
}

impl Run {
    /// Let every program that this process starts from now on keep the run in use, until the last
    /// of them has ended.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the system refuses that.
    pub fn share(&self) -> Result<()> {
        self.lock.share()
    }
}

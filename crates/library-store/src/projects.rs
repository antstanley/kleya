//! The sets of all projects on this machine, and which of them belongs to a directory.
//!
//! The set of a project has a random name, and `project.json` in it says which directory it is for.
//! That file is there before anything is written into the project.

use crate::{
    failure, invalid,
    plan::is_ignore_file,
    record::{parse, Record},
    state::State,
    tree::{Found, Tree, TEMPORARY},
    user::refuse_state_in_space,
    Home, LibraryStore, Surroundings, FILE_MODE,
};
use kleya_core::Result;
use node_core::library::limits::{
    LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CONFIG_BYTES_MAX, LIBRARY_PROJECTS_MAX,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

const PROJECT: &str = "project.json";
const VERSION: u8 = 1;

/// A directory, by more than its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRecord {
    version: u8,
    /// Its path without links.
    pub path: PathBuf,
    device: u64,
    inode: u64,
    /// When it was created, in nanoseconds, if the file system says so. A number of a file is used
    /// again as soon as the file is gone.
    created: Option<u64>,
}

impl ProjectRecord {
    /// Describe the directory `root`, whose path has no links.
    pub fn of(root: &Path) -> Result<Self> {
        let found = fs::metadata(root)?;
        let created = found.created().ok();
        let created = created.and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        Ok(Self {
            version: VERSION,
            path: root.to_path_buf(),
            device: found.dev(),
            inode: found.ino(),
            created: created.and_then(|at| u64::try_from(at.as_nanos()).ok()),
        })
    }

    /// Whether both are one directory, wherever it is now. The number of a device can change when
    /// the machine starts, so it counts only without a time.
    fn is_same_directory(&self, other: &Self) -> bool {
        let is_same_file = match (self.created, other.created) {
            (Some(one), Some(two)) => one == two,
            _ => self.device == other.device,
        };
        self.inode == other.inode && is_same_file
    }
}

/// A set of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownProject {
    /// Its state directory.
    pub state: PathBuf,
    /// The root of the project when `kleya` last found it, or none if that cannot be read.
    pub path: Option<PathBuf>,
}

/// How much of a set is in a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Presence {
    Nothing,
    Something,
    Everything,
}

/// All sets of projects of a home directory. Only what changes something needs its lock.
pub struct Projects<'a> {
    home: &'a Path,
    /// The directory for all sets, also that of the user.
    all: PathBuf,
}

impl<'a> Projects<'a> {
    /// The sets below `all`, which is the directory for all sets of the operator with this home.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if they would be in a mounted Space.
    pub fn open(home: &'a Path, all: PathBuf, around: &Surroundings<'_>) -> Result<Self> {
        refuse_state_in_space(home, &home.canonicalize()?, &all, around)?;
        Ok(Self::new(home, all))
    }

    pub(crate) fn new(home: &'a Path, all: PathBuf) -> Self {
        Self { home, all }
    }

    /// Whether there can be a set. If not, nobody needs a lock to know that.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory with the sets cannot be read.
    pub fn is_begun(&self) -> Result<bool> {
        Ok(self.directory().try_exists()?)
    }

    fn directory(&self) -> PathBuf {
        self.all.join("projects")
    }

    /// Every directory for a set, with what it says about its project.
    fn directories(&self) -> Result<Vec<(PathBuf, Result<Option<ProjectRecord>>)>> {
        let mut found = Vec::new();
        let entries = match fs::read_dir(self.directory()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(found),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let state = entry?.path();
            let record = read_record(&state);
            found.push((state, record));
        }
        Ok(found)
    }

    /// Every set, by the path of its project.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the directory with the sets cannot be read.
    pub fn list(&self) -> Result<Vec<KnownProject>> {
        let mut found = Vec::new();
        for (state, record) in self.directories()? {
            // Another process can have begun it just now, or have removed it.
            if !state.try_exists()? || (matches!(record, Ok(None)) && is_unused(&state)) {
                continue;
            }
            let path = record.ok().flatten().map(|record| record.path);
            found.push(KnownProject { state, path });
        }
        found.sort_by(|one, two| (&one.path, &one.state).cmp(&(&two.path, &two.state)));
        Ok(found)
    }

    /// Remove what a process has only begun that ended before it wrote anything into a project.
    /// The caller holds the lock of the home directory.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if something cannot be read or removed.
    pub fn tidy(&self) -> Result<()> {
        for (state, record) in self.directories()? {
            if matches!(record, Ok(None)) && is_unused(&state) {
                self.forget(&state)?;
            }
        }
        // One that ended even earlier has left only the directory for all sets.
        self.state(&self.directory()).remove()
    }

    /// Whether the set in `state` with this `record` is for the project as it is `now`.
    fn is_for(&self, state: &Path, record: &ProjectRecord, now: &ProjectRecord) -> bool {
        // A backup that was put back is another directory with the same files.
        record.path == now.path
            && (record.is_same_directory(now)
                || self.presence(state, &now.path) > Presence::Nothing)
    }

    /// The state directory of the set that belongs to the project at `root`, whose path has no
    /// links. A project that was moved keeps its set, and one that took its place has none.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be read.
    pub fn find(&self, root: &Path) -> Result<Option<PathBuf>> {
        let now = ProjectRecord::of(root)?;
        let mut moved = None;
        for (state, record) in self.directories()? {
            let Some(record) = record.ok().flatten() else {
                continue;
            };
            if self.is_for(&state, &record, &now) {
                return Ok(Some(state));
            }
            if record.path != root
                && record.is_same_directory(&now)
                && !record.path.try_exists().unwrap_or(true)
                && self.presence(&state, root) == Presence::Everything
            {
                moved = Some(state);
            }
        }
        Ok(moved)
    }

    /// The state directories of sets whose project was at `path` and is not there any more.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be read.
    pub fn gone(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let found = if path.try_exists()? {
            self.find(path)?
        } else {
            None
        };
        let all = self.list()?.into_iter();
        let gone = all.filter(|known| {
            known.path.as_deref() == Some(path) && found.as_ref() != Some(&known.state)
        });
        Ok(gone.map(|known| known.state).collect())
    }

    /// Remove the state of a set whose project is gone.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if something cannot be removed.
    pub fn forget(&self, state: &Path) -> Result<()> {
        self.state(state).forget()
    }

    /// The state directory for a new set with the random name `id`.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if there are too many sets.
    pub fn new_state(&self, id: &str) -> Result<PathBuf> {
        debug_assert!(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if self.list()?.len() >= LIBRARY_PROJECTS_MAX {
            return Err(invalid(&format!(
                "{LIBRARY_PROJECTS_MAX} projects have a Library. Remove one that you do not need \
                 any more: kleya library status --here lists them"
            )));
        }
        Ok(self.directory().join(id))
    }

    pub(crate) fn state<'s>(&'s self, own: &'s Path) -> State<'s> {
        State {
            home: self.home,
            all: self.all.clone(),
            own,
        }
    }

    /// How much of the set is at `root`, as Kleya wrote it. What cannot be read is not there.
    fn presence(&self, state: &Path, root: &Path) -> Presence {
        let look = || -> Result<Presence> {
            let store = LibraryStore {
                home_path: self.home,
                state_path: state,
                home: Home::new(Tree::open(root)?, true),
                state: Tree::open(state)?,
                nursery: None,
            };
            let disk = store.disk();
            let next = disk.journal()?.and_then(|journal| journal.next);
            let records: Vec<Record> = disk.record()?.into_iter().chain(next).collect();
            let mut presence = Presence::Nothing;
            for record in &records {
                presence = presence.max(presence_of(record, &store.home)?);
            }
            Ok(presence)
        };
        look().unwrap_or(Presence::Nothing)
    }
}

fn presence_of(record: &Record, home: &Home) -> Result<Presence> {
    // An ignore file is the same for every Library.
    let files = record
        .files
        .iter()
        .filter(|(path, _)| !is_ignore_file(path));
    let (mut there, mut all) = (0_usize, 0_usize);
    for (path, file) in files {
        all += 1;
        there += usize::from(file.is_at(&home.read(path, LIBRARY_BUNDLE_BYTES_MAX)?));
    }
    Ok(match there {
        0 => Presence::Nothing,
        _ if there == all => Presence::Everything,
        _ => Presence::Something,
    })
}

/// Whether nothing complete is in a state directory. What cannot be read is not known to be.
fn is_unused(state: &Path) -> bool {
    let names = Tree::open(state).and_then(|tree| tree.names(""));
    names.is_ok_and(|names| names.iter().all(|name| name == TEMPORARY))
}

/// Which project a state directory is for, or none if it is a new one.
pub fn read_record(state: &Path) -> Result<Option<ProjectRecord>> {
    match Tree::open(state)?.read(PROJECT, LIBRARY_CONFIG_BYTES_MAX)? {
        Found::Absent => Ok(None),
        Found::File { bytes, .. } => {
            let record: ProjectRecord = parse(&bytes)?;
            if record.version != VERSION {
                return Err(failure("the set belongs to another version of Kleya"));
            }
            Ok(Some(record))
        }
        Found::Large { .. } | Found::Refused(_) => Err(failure("the set is damaged")),
    }
}

/// Say that the set in `state` is for the project at `root`, unless it says so already.
pub fn write_record(state: &Tree, root: &Path) -> Result<()> {
    let now = ProjectRecord::of(root)?;
    let before = state.read(PROJECT, LIBRARY_CONFIG_BYTES_MAX)?;
    let bytes = serde_json::to_vec(&now).map_err(|_| invalid("the project path is not UTF-8"))?;
    if matches!(&before, Found::File { bytes: known, .. } if *known == bytes) {
        return Ok(());
    }
    let before = (&before, LIBRARY_CONFIG_BYTES_MAX);
    if !state.write(PROJECT, (&bytes, FILE_MODE), before)? {
        return Err(failure(
            "another program writes into the state directory of Kleya",
        ));
    }
    state.sync()
}

/// Remove the file that says which project a state directory was for. It goes last, because without
/// it nobody finds the rest again.
pub fn remove_record(state: &Tree) -> Result<()> {
    let left = state.names("")?;
    if left.iter().any(|name| name != PROJECT && name != TEMPORARY) {
        return Err(failure("something in the state directory is not removed"));
    }
    state.remove_leftover(PROJECT)?;
    let before = state.read(PROJECT, LIBRARY_CONFIG_BYTES_MAX)?;
    if before != Found::Absent {
        state.remove(PROJECT, (&before, LIBRARY_CONFIG_BYTES_MAX))?;
    }
    state.sync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir;

    #[test]
    fn a_set_that_was_only_begun_is_not_listed_and_goes() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let projects = Projects::new(&home, home.join("in-use"));
        assert!(!projects.is_begun().unwrap());
        assert_eq!(projects.list().unwrap(), []);
        projects.tidy().unwrap();
        for (id, file) in [
            ("a", None),
            ("b", Some(TEMPORARY)),
            ("c", Some("library.json")),
        ] {
            let state = home.join("in-use/projects").join(id);
            for directory in [&home.join("in-use"), &home.join("in-use/projects"), &state] {
                private_dir(directory).unwrap();
            }
            if let Some(file) = file {
                fs::write(state.join(file), "x").unwrap();
            }
        }
        assert!(projects.is_begun().unwrap());
        // One with a file of a set is damaged, and not for Kleya to throw away.
        // Nothing else is there.
        let other = home.join("other");
        private_dir(&other).unwrap();
        fs::write(other.join(TEMPORARY), "*").unwrap();
        Projects::new(&home, other.clone()).tidy().unwrap();
        assert!(!other.exists());
        let known = KnownProject {
            state: home.join("in-use/projects/c"),
            path: None,
        };
        assert_eq!(projects.list().unwrap(), std::slice::from_ref(&known));
        projects.tidy().unwrap();
        for (id, is_there) in [("a", false), ("b", false), ("c", true)] {
            assert_eq!(home.join("in-use/projects").join(id).exists(), is_there);
        }
        let state = Tree::open(&known.state).unwrap();
        write_record(&state, &home).unwrap();
        assert_eq!(projects.list().unwrap()[0].path.as_deref(), Some(&*home));
        // What says whose it is goes last.
        assert!(remove_record(&state).is_err());
        fs::remove_file(known.state.join("library.json")).unwrap();
        remove_record(&state).unwrap();
        assert_eq!(fs::read_dir(&known.state).unwrap().count(), 0);
    }

    #[test]
    fn a_list_that_cannot_be_read_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("projects"), "").unwrap();
        let projects = Projects::new(home.path(), home.path().to_path_buf());
        assert!(projects.list().is_err());
    }

    #[test]
    fn a_directory_is_known_by_its_number_and_its_time() {
        let record = |device, inode, created| ProjectRecord {
            version: VERSION,
            path: format!("/{device}").into(),
            device,
            inode,
            created,
        };
        let known = record(1, 2, Some(3));
        for (other, is_same) in [
            (record(1, 2, Some(3)), true),
            // The number of the device is another one after a restart.
            (record(9, 2, Some(3)), true),
            // The number of a file that is gone was used again.
            (record(1, 2, Some(4)), false),
            (record(1, 9, Some(3)), false),
            // Without a time on one side, the device has to say it.
            (record(1, 2, None), true),
            (record(9, 2, None), false),
            (record(1, 9, None), false),
        ] {
            assert_eq!(known.is_same_directory(&other), is_same, "{other:?}");
            assert_eq!(other.is_same_directory(&known), is_same, "{other:?}");
        }
    }
}

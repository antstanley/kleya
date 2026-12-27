//! Files that tools keep on the disk of the host, outside the mount.
//!
//! Each workspace has a directory `kleya/workspaces/<space_id>/<ws>/` below the directory for
//! caches. `09-host-files.md` specifies it. Nothing here is encrypted, so everything is deleted
//! when the workspace leaves the host.
//!
//! A directory that is to be deleted is noted at once, which waits for nothing, and renamed before
//! any other work on the directories of the Space. So a program never gets one that is about to go.
//! Everything else can wait for a disk and runs on threads of its own.

use crate::{
    limits::{HOST_FILES_DELETE_ROUNDS_MAX, HOST_FILES_TURNS_MAX},
    local_store::StoreDir,
};
use nix::fcntl::renameat;
use space_core::{
    crypto::random_bytes,
    model::{HostFilesStatus, HostFilesTool, SpaceId, WorkspaceName},
};
use space_nfs::crash_point;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString},
    fmt::Write as _,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
};
use tokio::sync::Semaphore;
use tracing::warn;

mod config;
mod place;
mod tree;

use place::SpaceDir;

/// Where the directories of all Spaces are in the one for caches.
const BELOW_CACHES: &str = "kleya/workspaces";

/// Whether `dir`, a path without links, is in what some Space keeps outside its mount. The daemon
/// of that Space deletes everything there, and knows only its own store. It can have been started
/// with another directory for caches, so only the end of the path counts.
pub(crate) fn is_among_host_files(dir: &Path) -> bool {
    dir.ancestors().any(|dir| {
        let is_space = |name: &str| SpaceId::from_hex(name).is_ok();
        let name = dir.file_name().and_then(|name| name.to_str());
        name.is_some_and(is_space) && dir.parent().is_some_and(|dir| dir.ends_with(BELOW_CACHES))
    })
}

/// Begin of the name of a directory that is being deleted. No workspace can have such a name.
const DELETED: &str = ".deleted-";
const RANDOM_BYTES: usize = 8;
/// Stands for the workspace of an entry that Kleya has not made.
const NO_WORKSPACE: &str = "unknown";

/// Which directories of a Space are to be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Doomed {
    All,
    Workspaces(BTreeSet<WorkspaceName>),
}

impl Doomed {
    fn has(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Workspaces(names) => names.iter().any(|doomed| doomed.as_str() == name),
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Workspaces(mut names), Self::Workspaces(more)) => {
                names.extend(more);
                Self::Workspaces(names)
            }
            _ => Self::All,
        }
    }
}

/// The host files of one Space.
pub(crate) struct HostFiles {
    /// Directory for caches of this user.
    cache_home: Option<PathBuf>,
    store_dir: StoreDir,
    /// What is to be deleted, for each Space that this daemon has had under its name.
    doomed: Mutex<BTreeMap<SpaceId, Doomed>>,
    /// Spaces whose old files this daemon has noted already.
    known: Mutex<BTreeSet<SpaceId>>,
    /// The directories that programs of this host may use. Locked for every change of names in
    /// them, and before `doomed`.
    held: Mutex<Held>,
    /// Held for a whole deletion. Comes before `held`.
    deleting: Mutex<()>,
    /// Whether a thread waits for its turn to delete what is noted.
    is_queued: AtomicBool,
    /// One for each thread that may wait for the disk with a request. If the disk hangs, further
    /// requests start no more of them.
    pub(crate) turns: Arc<Semaphore>,
    /// What the last deletion could not remove.
    left: Mutex<BTreeMap<SpaceId, Left>>,
}

/// The locked directories of Spaces.
#[derive(Default)]
struct Held {
    dirs: BTreeMap<SpaceId, SpaceDir>,
    /// Whether they are for the next daemon. This one then locks them only to change names.
    is_released: bool,
}

impl Held {
    fn keep(&mut self, space: SpaceId, dir: SpaceDir) {
        if !self.is_released {
            self.dirs.insert(space, dir);
        }
    }
}

/// What a deletion could not remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Left {
    /// The directory of the Space.
    pub(crate) dir: PathBuf,
    /// Names in it.
    names: BTreeSet<String>,
    /// Why, for the first of them.
    pub(crate) why: String,
    /// Whether another daemon of the Space uses the directory, so that it is not for this one to
    /// delete.
    pub(crate) is_in_use: bool,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A name for a directory of `workspace` that is to be deleted.
fn deleted_name(workspace: &str) -> io::Result<CString> {
    let random = random_bytes::<RANDOM_BYTES>().map_err(io::Error::other)?;
    let mut name = format!("{DELETED}{workspace}-");
    for byte in random {
        let _ = write!(name, "{byte:02x}");
    }
    Ok(CString::new(name)?)
}

/// The workspace to which an entry in the directory of a Space belongs, also if it is being
/// deleted.
fn workspace_of(name: &str) -> Option<WorkspaceName> {
    let own = name.strip_prefix(DELETED).map_or(name, |deleted| {
        deleted.rsplit_once('-').map_or(deleted, |(own, _)| own)
    });
    WorkspaceName::new(own).ok()
}

fn is_deleted(name: &CStr) -> bool {
    name.to_bytes().starts_with(DELETED.as_bytes())
}

/// Give what is to be deleted a new name, so that the old one can be used again. `None` if
/// everything was renamed, and otherwise what could not be.
fn set_aside(space: &SpaceDir, doomed: &Doomed) -> io::Result<Option<(String, io::Error)>> {
    let mut failed = None;
    for name in tree::names(space.dir())? {
        let shown = name.to_string_lossy();
        if is_deleted(&name) || !doomed.has(&shown) {
            continue;
        }
        let workspace = workspace_of(&shown);
        let workspace = workspace
            .as_ref()
            .map_or(NO_WORKSPACE, WorkspaceName::as_str);
        let new = deleted_name(workspace)?;
        let renamed = renameat(space.dir(), name.as_c_str(), space.dir(), new.as_c_str());
        match renamed {
            Ok(()) | Err(nix::errno::Errno::ENOENT) => crash_point(),
            Err(errno) => failed = failed.or_else(|| Some((shown.into_owned(), errno.into()))),
        }
    }
    Ok(failed)
}

impl HostFiles {
    /// Host files below `cache_home` for the Space whose local store `store_dir` describes.
    pub(crate) fn new(cache_home: Option<PathBuf>, store_dir: StoreDir) -> Self {
        Self {
            cache_home: cache_home.filter(|home| home.is_absolute()),
            store_dir,
            doomed: Mutex::default(),
            known: Mutex::default(),
            held: Mutex::default(),
            deleting: Mutex::default(),
            is_queued: AtomicBool::new(false),
            turns: Arc::new(Semaphore::new(HOST_FILES_TURNS_MAX)),
            left: Mutex::default(),
        }
    }

    /// Note that everything of `space` is to be deleted, or only what is of `workspace`. It takes
    /// place with the next [`Self::delete`] or [`Self::create`].
    pub(crate) fn doom(&self, space: SpaceId, workspace: Option<&WorkspaceName>) {
        locked(&self.known).insert(space);
        let more = workspace.map_or(Doomed::All, |name| {
            Doomed::Workspaces([name.clone()].into())
        });
        self.note(space, more);
    }

    fn note(&self, space: SpaceId, more: Doomed) {
        let mut doomed = locked(&self.doomed);
        let more = match doomed.remove(&space) {
            Some(before) => before.and(more),
            None => more,
        };
        doomed.insert(space, more);
    }

    /// Do the same, and begin to delete it in the background. Needs a Tokio runtime.
    pub(crate) fn give_up(self: &Arc<Self>, space: SpaceId, workspace: Option<&WorkspaceName>) {
        self.doom(space, workspace);
        if self.is_queued.swap(true, Ordering::SeqCst) {
            // The thread that waits finds it.
            return;
        }
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.delete());
    }

    /// Note that everything of the Spaces that this daemon knows of is to be deleted. It reads
    /// nothing.
    pub(crate) fn doom_known(&self) {
        let spaces = locked(&self.known).clone();
        for space in spaces {
            self.doom(space, None);
        }
    }

    /// Note that what an earlier daemon has left is to be deleted, for each Space that the state
    /// of this host names. One that this daemon has already begun to use is left alone.
    pub(crate) fn doom_earlier(&self) {
        for space in self.store_dir.known_spaces() {
            let mut known = locked(&self.known);
            if known.insert(space) {
                locked(&self.doomed).insert(space, Doomed::All);
            }
        }
    }

    /// The same, with the Spaces that the state of this host names.
    pub(crate) fn doom_all(&self) {
        // Read before the lock, for which the end of a lease waits.
        let named = self.store_dir.known_spaces();
        locked(&self.known).extend(named);
        self.doom_known();
    }

    /// Open the directory of `space`, or take the one that this daemon has open. Fails if the
    /// local store is in it, which can have been moved there since.
    fn open(&self, held: &mut Held, space: SpaceId, create: bool) -> io::Result<Option<SpaceDir>> {
        let own = held.dirs.remove(&space).filter(SpaceDir::is_current);
        let opened = match own {
            Some(own) => Some(own),
            None => self.open_path(space, create)?,
        };
        let Some(dir) = opened else { return Ok(None) };
        if self.store_dir.is_below(dir.path()) {
            // Stays locked, so that no other daemon deletes the store.
            held.keep(space, dir);
            let why = "the local store of the Space is in the directory for its host files";
            return Err(io::Error::other(why));
        }
        Ok(Some(dir))
    }

    fn open_path(&self, space: SpaceId, create: bool) -> io::Result<Option<SpaceDir>> {
        let Some(home) = &self.cache_home else {
            if create {
                let why = "neither XDG_CACHE_HOME nor HOME of kleya-spaced is an absolute path";
                return Err(io::Error::other(why));
            }
            return Ok(None);
        };
        SpaceDir::open(home, &space.to_hex(), create)
    }

    /// Rename what is to be deleted. What cannot be renamed stays noted.
    fn set_doomed_aside(
        &self,
        space: SpaceId,
        dir: &SpaceDir,
    ) -> io::Result<Option<(String, io::Error)>> {
        // Taken out first, so that what is noted meanwhile is not taken for done.
        let Some(doomed) = locked(&self.doomed).remove(&space) else {
            return Ok(None);
        };
        let set = set_aside(dir, &doomed);
        if !matches!(set, Ok(None)) {
            self.note(space, doomed);
        }
        set
    }

    /// Create the directory of `workspace`, or find it. Says whether it is new.
    pub(crate) fn create(
        &self,
        space: SpaceId,
        workspace: &WorkspaceName,
    ) -> io::Result<(PathBuf, bool)> {
        locked(&self.known).insert(space);
        let mut held = locked(&self.held);
        if held.is_released {
            return Err(io::Error::other("the kleya-spaced of this Space ends"));
        }
        let Some(dir) = self.open(&mut held, space, true)? else {
            return Err(io::Error::other(
                "the directory for host files is gone again",
            ));
        };
        let failed = self.set_doomed_aside(space, &dir);
        let made = match failed {
            Ok(None) => dir.make(workspace.as_str()),
            Ok(Some((_, err))) | Err(err) => Err(err),
        };
        held.keep(space, dir);
        made
    }

    /// Delete what is noted for each Space, and what earlier deletions have left. Returns what is
    /// left now.
    pub(crate) fn delete(&self) -> Vec<Left> {
        let _alone = locked(&self.deleting);
        self.is_queued.store(false, Ordering::SeqCst);
        let spaces = locked(&self.known).clone();
        for space in spaces {
            let left = match self.delete_of(space) {
                Ok(left) => left,
                Err(err) => self.not_deleted(space, &err),
            };
            if let Some(left) = &left {
                let dir = left.dir.display();
                warn!(%dir, error = %left.why, "host files are left that could not be deleted");
            }
            let mut all = locked(&self.left);
            match left {
                Some(left) => all.insert(space, left),
                None => all.remove(&space),
            };
        }
        locked(&self.left).values().cloned().collect()
    }

    fn not_deleted(&self, space: SpaceId, err: &io::Error) -> Option<Left> {
        let home = self.cache_home.as_ref()?;
        Some(Left {
            dir: home.join(BELOW_CACHES).join(space.to_hex()),
            names: BTreeSet::new(),
            why: err.to_string(),
            is_in_use: err.kind() == io::ErrorKind::WouldBlock,
        })
    }

    fn delete_of(&self, space: SpaceId) -> io::Result<Option<Left>> {
        let mut held = locked(&self.held);
        let Some(dir) = self.open(&mut held, space, false)? else {
            locked(&self.doomed).remove(&space);
            return Ok(None);
        };
        let path = dir.path().to_path_buf();
        // A descriptor without the lock, which others may take while this goes on.
        let top = tree::open_dir(dir.dir(), c".");
        let not_renamed = self.set_doomed_aside(space, &dir);
        held.keep(space, dir);
        drop(held);
        let mut failed = delete_renamed(&top?)?;
        if let Some((name, err)) = not_renamed? {
            failed.entry(name).or_insert_with(|| err.to_string());
        }
        self.leave_if_unused(space);
        let why = failed.values().next().cloned();
        Ok(why.map(|why| Left {
            dir: path,
            names: failed.into_keys().collect(),
            why,
            is_in_use: false,
        }))
    }

    /// Give up the directory of the Space if no workspace has one in it.
    fn leave_if_unused(&self, space: SpaceId) {
        let mut held = locked(&self.held);
        // Another daemon may have it by now.
        let Ok(Some(dir)) = self.open(&mut held, space, false) else {
            return;
        };
        let names = tree::names(dir.dir());
        if names.map_or(true, |names| names.iter().any(|name| !is_deleted(name))) {
            held.keep(space, dir);
        } else {
            dir.leave();
        }
    }

    /// Rename what is to be deleted, and let the next daemon use the directory of the Space.
    /// Later deletions keep no lock either.
    pub(crate) fn release(&self) {
        let mut held = locked(&self.held);
        held.is_released = true;
        let spaces = locked(&self.known).clone();
        for space in spaces {
            let renamed = self.open(&mut held, space, false).and_then(|dir| {
                let Some(dir) = dir else { return Ok(None) };
                self.set_doomed_aside(space, &dir)
            });
            if let Err(err) | Ok(Some((_, err))) = renamed {
                warn!(error = %err, "host files are left for the next start");
            }
        }
        held.dirs.clear();
    }

    /// What each workspace of `space` takes, and what could not be deleted. `go_on` says whether
    /// there is time left to count.
    pub(crate) fn status(
        &self,
        space: SpaceId,
        go_on: &mut dyn FnMut() -> bool,
    ) -> io::Result<Vec<HostFilesStatus>> {
        let mut shown = Vec::new();
        let left = locked(&self.left).get(&space).cloned();
        if let Some(Left { dir, names, .. }) = left {
            for name in names {
                let workspace = workspace_of(&name).map_or_else(unknown_workspace, Ok)?;
                shown.push(HostFilesStatus {
                    workspace,
                    path: dir.join(name).display().to_string(),
                    left: true,
                    bytes: BTreeMap::new(),
                    complete: false,
                });
            }
        }
        let (top, path) = {
            let held = locked(&self.held);
            let Some(dir) = held.dirs.get(&space) else {
                return Ok(shown);
            };
            (tree::open_dir(dir.dir(), c".")?, dir.path().to_path_buf())
        };
        let doomed = locked(&self.doomed).get(&space).cloned();
        for name in tree::names(&top)? {
            let text = name.to_string_lossy().into_owned();
            let is_doomed = doomed.as_ref().is_some_and(|doomed| doomed.has(&text));
            let Ok(workspace) = WorkspaceName::new(&*text) else {
                continue;
            };
            if is_doomed {
                continue;
            }
            let Some((bytes, complete)) = measure_tools(&top, &name, go_on)? else {
                continue;
            };
            shown.push(HostFilesStatus {
                workspace,
                path: path.join(text).display().to_string(),
                left: false,
                bytes,
                complete,
            });
        }
        shown.sort_by(|a, b| (&a.workspace, &a.path).cmp(&(&b.workspace, &b.path)));
        Ok(shown)
    }
}

fn unknown_workspace() -> io::Result<WorkspaceName> {
    WorkspaceName::new(NO_WORKSPACE).map_err(io::Error::other)
}

/// Delete every entry of `top` that has the name of a deleted one. Returns what is left, with the
/// reason.
fn delete_renamed(top: &File) -> io::Result<BTreeMap<String, String>> {
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    for _ in 0..HOST_FILES_DELETE_ROUNDS_MAX {
        let mut found = tree::names(top)?;
        found.retain(|name| {
            is_deleted(name) && !failed.contains_key(name.to_string_lossy().as_ref())
        });
        if found.is_empty() {
            return Ok(failed);
        }
        for name in found {
            crash_point();
            let shown = name.to_string_lossy().into_owned();
            let workspace = workspace_of(&shown);
            let workspace = workspace
                .as_ref()
                .map_or(NO_WORKSPACE, WorkspaceName::as_str);
            let aside = || deleted_name(workspace);
            if let Err(err) = tree::remove(top, &name, &aside) {
                failed.insert(shown, err.to_string());
            }
        }
    }
    let why = "its directories lie too deep in one another";
    failed.insert(format!("{DELETED}{NO_WORKSPACE}"), why.into());
    Ok(failed)
}

/// Sizes for each tool, and whether everything was counted.
type Sizes = (BTreeMap<HostFilesTool, u64>, bool);

/// What each tool takes in the directory `name`. `None` if it is gone or no directory.
fn measure_tools(
    top: &File,
    name: &CStr,
    go_on: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Sizes>> {
    let Ok(dir) = tree::open_dir(top, name) else {
        return Ok(None);
    };
    let (mut bytes, mut complete) = (BTreeMap::new(), true);
    for tool in HostFilesTool::ALL {
        let name = CString::new(tool.as_str())?;
        let found = tree::look(&dir, &name)?;
        if !found.as_ref().is_some_and(tree::is_dir) {
            continue;
        }
        let measured = tree::open_dir(&dir, &name).and_then(|dir| tree::measure(dir, go_on));
        let (counted, is_all) = measured.map_or((0, false), |size| (size.bytes, size.complete));
        bytes.insert(tool, counted);
        complete &= is_all;
    }
    Ok(Some((bytes, complete)))
}

#[cfg(test)]
mod tests;

//! From the store to the disk: a whole tree, or nothing of it.
//!
//! A tree is written in `.kleya/new/`, where no program looks for it. When all of it is there and
//! noted, one rename brings it to its path. Until then nothing of it counts: a missing file says
//! nothing, and after a crash the tree is written again.

use super::{
    disk::{at, set_mode, set_time, Disk, Seen, OWN_DIR},
    end::delete_all,
    listing::other_worktree,
    pass::Stop,
    reading::Clock,
    settle::write_back,
};
use space_core::{
    limits::{COPY_ERROR_CHARS_MAX, COPY_FETCHES_MAX, COPY_FETCH_RETRY_MS, COPY_FILES_MAX},
    local_copy::{DiskKind, Noted, TreeState},
    model::{Blake3Digest, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{
    crash_point, proto::FType3, DiskTree, SpaceVfs, StoredFile, VolumeSpace, WrittenFile,
};
use std::{
    collections::{BTreeSet, VecDeque},
    io::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, PoisonError,
    },
    time::Duration,
};
use tokio::runtime::Handle;

/// Mode of `repo/` and `ws/`, in which nobody but the daemon creates names.
const CLOSED_DIR_MODE: u32 = 0o555;
/// The same for the root of the copy, which is for its owner only.
const CLOSED_ROOT_MODE: u32 = 0o500;
/// What a directory gets in addition while the daemon creates names in it.
const OWNER_WRITES: u32 = 0o200;

/// How much of a copy is on the disk.
#[derive(Debug, Default)]
pub struct Progress {
    /// Names so far.
    pub files: AtomicU64,
    /// Bytes of their content.
    pub bytes: AtomicU64,
    /// Names in all.
    pub files_total: AtomicU64,
    /// Bytes in all.
    pub bytes_total: AtomicU64,
    /// Why a file is not there yet, while the bucket does not give it.
    waits_for: Mutex<Option<String>>,
}

impl Progress {
    /// Begin to count anew, for `plans`.
    pub fn begin(&self, plans: &[TreePlan]) {
        let files = plans.iter().map(TreePlan::count).sum();
        let bytes = plans.iter().map(TreePlan::bytes);
        let bytes = bytes.fold(0_u64, u64::saturating_add);
        self.files.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.files_total.store(files, Ordering::Relaxed);
        self.bytes_total.store(bytes, Ordering::Relaxed);
        self.set_waits_for(None);
    }

    fn set_waits_for(&self, why: Option<String>) {
        let mut waits_for = self
            .waits_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *waits_for = why;
    }

    /// Why a file is not there yet, while the bucket does not give it.
    pub fn waits_for(&self) -> Option<String> {
        let waits_for = self
            .waits_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waits_for.clone()
    }
}

/// What has to be written for one tree.
pub struct TreePlan {
    /// The tree.
    pub tree: DiskTree,
    files: Vec<StoredFile>,
    bytes: u64,
}

impl TreePlan {
    /// List what the store has of `tree`. `held` are the workspaces of the copy: the repository
    /// also has worktrees of others, which stay in the store.
    pub fn new(vfs: &SpaceVfs, tree: DiskTree, held: &BTreeSet<WorkspaceName>) -> Result<Self> {
        let mut files = vfs.files_for_disk(&tree)?;
        if tree == DiskTree::Repository {
            files.retain(|file| other_worktree(held, &file.path).is_none());
        }
        let sizes = files.iter().filter(|file| file.inode.ftype == FType3::Reg);
        let bytes = sizes.fold(0_u64, |sum, file| sum.saturating_add(file.inode.size));
        Ok(Self { tree, files, bytes })
    }

    /// List the worktree of a further workspace, for a repository that is on the disk already.
    /// `None` if the store has none.
    pub fn of_worktree(vfs: &SpaceVfs, workspace: &WorkspaceName) -> Result<Option<Self>> {
        let tree = DiskTree::Repository;
        let worktree = worktree_path(workspace);
        let mut files = vfs.files_for_disk(&tree)?;
        files.retain(|file| {
            let rest = file.path.strip_prefix(&worktree);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        let sizes = files.iter().filter(|file| file.inode.ftype == FType3::Reg);
        let bytes = sizes.fold(0_u64, |sum, file| sum.saturating_add(file.inode.size));
        let plan = Self { tree, files, bytes };
        Ok((!plan.files.is_empty()).then_some(plan))
    }

    /// Number of names.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.files.len() as u64
    }

    /// Bytes of their content.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether the tree has the file `path`.
    #[must_use]
    pub fn has(&self, path: &str) -> bool {
        self.files.iter().any(|file| file.path == path)
    }
}

fn check_count(files: u64) -> Result<()> {
    if files > COPY_FILES_MAX {
        return Err(SpaceError::Validation {
            reason: format!(
                "the Space has {files} files and Git objects for this host, and a local copy can \
                 begin with at most {COPY_FILES_MAX}"
            ),
        });
    }
    Ok(())
}

/// Refuse to copy more than fits. The volume keeps the reserve of the local store, which is on it
/// as well.
pub fn check_room(plans: &[TreePlan], space: &VolumeSpace) -> Result<()> {
    let files: u64 = plans.iter().map(TreePlan::count).sum();
    check_count(files)?;
    let bytes = plans
        .iter()
        .fold(0_u64, |sum, plan| sum.saturating_add(plan.bytes));
    let room = space.available_bytes.saturating_sub(space.cache_reserve());
    if bytes > room {
        return Err(SpaceError::Validation {
            reason: format!(
                "a local copy needs {bytes} bytes, and the disk has room for {room} beside its \
                 reserve"
            ),
        });
    }
    if space.total_files > 0 && files > space.available_files {
        return Err(SpaceError::Validation {
            reason: format!(
                "a local copy needs {files} files, and the disk can hold {} more",
                space.available_files
            ),
        });
    }
    Ok(())
}

/// Writes trees of the store to the disk.
pub struct Placing<'a> {
    /// The store.
    pub vfs: &'a SpaceVfs,
    /// The copy.
    pub disk: &'a Disk,
    /// The tasks that fetch chunks.
    pub tasks: &'a Handle,
    /// Counts what is written.
    pub progress: &'a Progress,
    /// When to end.
    pub stop: &'a Stop,
    /// The clock of its deadline.
    pub clock: &'a Clock,
}

/// Path of the worktree of a workspace in the repository.
pub(super) fn worktree_path(workspace: &WorkspaceName) -> String {
    format!(".git/worktrees/{workspace}")
}

/// Where the tree is while it is written.
fn new_place(tree: &DiskTree) -> String {
    format!("{OWN_DIR}/new/{}", tree.path())
}

fn kind_of(file: &StoredFile) -> DiskKind {
    match file.inode.ftype {
        FType3::Dir => DiskKind::Dir,
        FType3::Lnk => DiskKind::Symlink,
        FType3::Reg => DiskKind::File,
    }
}

impl Placing<'_> {
    /// Write the tree, and show it at its path once it is whole.
    ///
    /// If this fails, nothing is at the path, and the tree has no state. The caller has checked
    /// that there is room.
    pub fn place(&self, plan: &TreePlan) -> Result<()> {
        let tree = &plan.tree;
        self.check_free(tree)?;
        self.vfs.set_disk_tree(tree, Some(TreeState::New))?;
        crash_point();
        let written = self.write(plan).and_then(|()| self.show(tree));
        if written.is_err() {
            // The error of the writing says more than one of the cleaning up.
            if self.clear_new().is_ok() {
                self.vfs.set_disk_tree(tree, None)?;
            }
            return written;
        }
        self.vfs.set_disk_tree(tree, Some(TreeState::Placed))?;
        crash_point();
        Ok(())
    }

    /// Fail if anything is at the path of the tree, or is left of one that has ended.
    fn check_free(&self, tree: &DiskTree) -> Result<()> {
        for place in [tree.path(), super::end::ended_place(tree)] {
            if self.look_at(&place)?.is_some() {
                return Err(SpaceError::Validation {
                    reason: format!("the local copy already has '{place}'"),
                });
            }
        }
        Ok(())
    }

    fn clear_new(&self) -> Result<()> {
        delete_all(self.disk, &format!("{OWN_DIR}/new"))
    }

    /// Write the worktree of a further workspace, in the repository that programs use. Its files
    /// are there at once, like a tree. If the daemon ends before they are noted, the next pass
    /// finds them with the content that the store has.
    pub fn place_worktree(&self, plan: &TreePlan, workspace: &WorkspaceName) -> Result<()> {
        debug_assert_eq!(plan.tree, DiskTree::Repository);
        let worktree = worktree_path(workspace);
        let to = format!("{}/{worktree}", plan.tree.path());
        if self.look_at(&to)?.is_some() {
            return Err(SpaceError::Validation {
                reason: format!("the local copy already has '{to}'"),
            });
        }
        self.clear_new()?;
        let place = new_place(&plan.tree);
        // The directories above it are there only to keep the paths as they are.
        self.create_dirs(&format!("{place}/{worktree}"))?;
        let written = self.write_files(plan, &place).and_then(|notes| {
            let from = format!("{place}/{worktree}");
            let worktrees = format!("{}/.git/worktrees", plan.tree.path());
            let there = self.disk.ensure_dir(&worktrees);
            let moved = there.and_then(|()| self.disk.rename(&from, &to));
            moved.map_err(|err| at("show", &to, &err))?;
            crash_point();
            self.vfs.note_written(&plan.tree, &notes)
        });
        let cleared = self.clear_new();
        written.and(cleared)
    }

    fn look_at(&self, path: &str) -> Result<Option<Seen>> {
        let seen = self.disk.state(path);
        seen.map_err(|err| at("look at", path, &err))
    }

    /// Create the directories that lead to `path`, which is in `.kleya/`.
    fn create_dirs(&self, path: &str) -> Result<()> {
        for (end, _) in path.match_indices('/').skip(1) {
            let dir = &path[..end];
            let made = self.disk.ensure_dir(dir);
            made.map_err(|err| at("create", dir, &err))?;
        }
        Ok(())
    }

    fn write(&self, plan: &TreePlan) -> Result<()> {
        self.clear_new()?;
        let place = new_place(&plan.tree);
        self.create_dirs(&place)?;
        let made = self.disk.create_dir(&place);
        made.map_err(|err| at("create", &place, &err))?;
        let notes = self.write_files(plan, &place)?;
        self.vfs.note_written(&plan.tree, &notes)
    }

    /// Write all files of `plan` below `place`. Returns what to note of them.
    fn write_files(&self, plan: &TreePlan, place: &str) -> Result<Vec<WrittenFile>> {
        let mut ahead = Ahead::new(plan);
        for (number, file) in plan.files.iter().enumerate() {
            self.stop.check((self.clock)())?;
            {
                let _tasks = self.tasks.enter();
                ahead.fetch(self.vfs, number);
            }
            self.write_one(&format!("{place}/{}", file.path), file)?;
            self.progress.files.fetch_add(1, Ordering::Relaxed);
        }
        // Those further down first, because a directory can be closed to its owner.
        let dirs = plan.files.iter().rev();
        for file in dirs.filter(|file| file.inode.ftype == FType3::Dir) {
            let path = format!("{place}/{}", file.path);
            let finish = || {
                let dir = self.disk.dir(&path)?;
                set_time(&dir, file.inode.mtime_ns)?;
                set_mode(&dir, file.inode.mode)
            };
            finish().map_err(|err| at("finish", &path, &err))?;
        }
        crash_point();
        self.notes(plan, place)
    }

    fn write_one(&self, path: &str, file: &StoredFile) -> Result<()> {
        let fail = |err: &std::io::Error| at("write", path, err);
        match kind_of(file) {
            DiskKind::Dir => self.disk.create_dir(path).map_err(|err| fail(&err)),
            DiskKind::Symlink => {
                let target = file.inode.symlink_target.as_deref().unwrap_or_default();
                let made = self.disk.create_link(path, target);
                let made = made.and_then(|()| self.disk.set_link_time(path, file.inode.mtime_ns));
                made.map_err(|err| fail(&err))
            }
            DiskKind::File | DiskKind::Special => {
                let mut to = self.disk.create_file(path).map_err(|err| fail(&err))?;
                let mut written = 0;
                while written < file.inode.size {
                    let part = self.read(file, written)?;
                    to.write_all(&part).map_err(|err| fail(&err))?;
                    written += part.len() as u64;
                    let bytes = part.len() as u64;
                    self.progress.bytes.fetch_add(bytes, Ordering::Relaxed);
                }
                assert_eq!(written, file.inode.size);
                let finished = set_time(&to, file.inode.mtime_ns)
                    .and_then(|()| set_mode(&to, file.inode.mode));
                finished.map_err(|err| fail(&err))
            }
        }
    }

    /// Read a part of a stored file. A bucket that does not answer is asked again until the copy
    /// is not wanted any more.
    fn read(&self, file: &StoredFile, offset: u64) -> Result<Vec<u8>> {
        let mut has_failed = false;
        let read = loop {
            match self.tasks.block_on(self.vfs.read_for_disk(file, offset)) {
                Err(err @ SpaceError::Storage { .. }) => {
                    if !has_failed {
                        tracing::warn!(error = %err, path = %file.path, "not copied in yet");
                    }
                    has_failed = true;
                    let why = err.to_string().chars().take(COPY_ERROR_CHARS_MAX).collect();
                    self.progress.set_waits_for(Some(why));
                    self.stop.check((self.clock)())?;
                    std::thread::sleep(Duration::from_millis(COPY_FETCH_RETRY_MS));
                    self.stop.check((self.clock)())?;
                }
                read => break read,
            }
        };
        if has_failed {
            self.progress.set_waits_for(None);
        }
        read
    }

    /// Note every file as it is on the disk. The kernel has written all of them back after that,
    /// and the clock has moved on, so they are settled: only the daemon has written to them.
    fn notes(&self, plan: &TreePlan, place: &str) -> Result<Vec<WrittenFile>> {
        let mut written = Vec::with_capacity(plan.files.len());
        for file in &plan.files {
            let path = format!("{place}/{}", file.path);
            let seen = self.look_at(&path)?;
            let seen = seen.filter(|seen| seen.state.kind == kind_of(file));
            let seen = seen.ok_or_else(|| SpaceError::Conflict {
                reason: format!("'{path}' was changed while the local copy was written"),
            })?;
            written.push(WrittenFile {
                path: file.path.clone(),
                ino: file.inode.ino,
                content_ns: file.inode.content_ns,
                noted: Noted {
                    state: seen.state,
                    is_settled: false,
                },
            });
        }
        let times: Vec<_> = written.iter().map(|file| file.noted.state.ctime).collect();
        let is_settled = write_back(self.disk, &times)?;
        for file in &mut written {
            file.noted.is_settled = is_settled;
        }
        Ok(written)
    }

    /// Bring the finished tree to its path.
    fn show(&self, tree: &DiskTree) -> Result<()> {
        let (from, to) = (new_place(tree), tree.path());
        let dir = to.rsplit_once('/').map_or("", |(dir, _)| dir);
        let moved = with_open_dir(self.disk, dir, || {
            crash_point();
            self.disk.rename(&from, &to)
        });
        moved.map_err(|err| at("show", &to, &err))?;
        crash_point();
        if *tree == DiskTree::Repository {
            // A directory without write permission cannot be moved, because `..` changes.
            let closed = self.disk.set_dir_mode(&to, CLOSED_DIR_MODE);
            closed.map_err(|err| at("close", &to, &err))?;
        }
        // The rename survives a power failure before the store says that the tree is there.
        self.disk.sync().map_err(|err| at("sync", &to, &err))
    }
}

/// Do `work` while the daemon may create and delete names in `dir`, which is `""` for the root.
pub fn with_open_dir<T>(
    disk: &Disk,
    dir: &str,
    work: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mode = if dir.is_empty() {
        CLOSED_ROOT_MODE
    } else {
        CLOSED_DIR_MODE
    };
    disk.set_dir_mode(dir, mode | OWNER_WRITES)?;
    let done = work();
    let closed = disk.set_dir_mode(dir, mode);
    let done = done?;
    closed.map(|()| done)
}

/// Asks for the chunks of the next files, so that neighbours share a request.
struct Ahead<'p> {
    files: &'p [StoredFile],
    /// First file whose chunks were not asked for.
    next: usize,
    /// Number of the file, and how many of its chunks were asked for.
    asked: VecDeque<(usize, usize)>,
}

impl<'p> Ahead<'p> {
    fn new(plan: &'p TreePlan) -> Self {
        Self {
            files: &plan.files,
            next: 0,
            asked: VecDeque::new(),
        }
    }

    /// Ask for chunks until as many wait as may, when file `number` is about to be written.
    fn fetch(&mut self, vfs: &SpaceVfs, number: usize) {
        while self.asked.front().is_some_and(|(file, _)| *file < number) {
            self.asked.pop_front();
        }
        self.next = self.next.max(number);
        let mut waiting: usize = self.asked.iter().map(|(_, chunks)| chunks).sum();
        let mut wanted: Vec<Blake3Digest> = Vec::new();
        while waiting < COPY_FETCHES_MAX && self.next < self.files.len() {
            let mut chunks = self.files[self.next].chunks();
            // The rest of a large file is fetched as it is written.
            chunks.truncate(COPY_FETCHES_MAX - waiting);
            waiting += chunks.len();
            if !chunks.is_empty() {
                self.asked.push_back((self.next, chunks.len()));
            }
            wanted.extend(chunks);
            self.next += 1;
        }
        assert!(waiting <= COPY_FETCHES_MAX);
        let store = vfs.store();
        wanted.retain(|chunk| !store.has_cached_chunk(chunk));
        if !wanted.is_empty() {
            vfs.flights().prefetch(&wanted);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_copy_begins_with_at_most_a_million_files() {
        for (files, is_allowed) in [
            (COPY_FILES_MAX - 1, true),
            (COPY_FILES_MAX, true),
            (COPY_FILES_MAX + 1, false),
        ] {
            let checked = check_count(files);
            assert_eq!(checked.is_ok(), is_allowed, "{files}");
            if let Err(err) = checked {
                assert!(matches!(err, SpaceError::Validation { .. }));
                assert!(err.to_string().contains("1000001 files"), "{err}");
            }
        }
    }
}

//! From the store to the disk: a whole tree, or nothing of it.
//!
//! A tree is written in `.kleya/new/`, where no program looks for it. When all of it is there and
//! noted, one rename brings it to its path. Until then nothing of it counts: a missing file says
//! nothing, and after a crash the tree is written again.

use super::{
    disk::{at, set_mode, set_time, state_of, Disk, Seen, OWN_DIR},
    end::{delete_all, end_worktree},
    listing::other_worktree,
    pass::Stop,
    reading::Clock,
    refs::{is_own_ref, RoomForRefs},
    settle::write_back,
};
use space_core::{
    limits::{COPY_ERROR_CHARS_MAX, COPY_FETCHES_MAX, COPY_FETCH_RETRY_MS, COPY_FILES_MAX},
    local_copy::{DiskKind, Noted, TreeState},
    model::{Blake3Digest, WorkspaceName},
    shared::Folding,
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
pub(super) const CLOSED_DIR_MODE: u32 = 0o555;
/// The same for the root of the copy, which is for its owner only.
pub(super) const CLOSED_ROOT_MODE: u32 = 0o500;
/// What a directory gets in addition while the daemon creates names in it.
const OWNER_WRITES: u32 = 0o200;
/// What a directory needs to be moved, because `..` changes, and to be emptied.
const OWNER_ALL: u32 = 0o700;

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
    pub fn begin(&self, plans: &[&TreePlan]) {
        let files = plans.iter().map(|plan| plan.count()).sum();
        let bytes = plans.iter().map(|plan| plan.bytes());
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
    pub(super) files: Vec<StoredFile>,
    bytes: u64,
}

impl TreePlan {
    /// List what the store has of `tree`. The repository comes without any worktree: that of a
    /// workspace comes [with it](Self::of_worktree), and those of others stay in the store.
    pub fn new(vfs: &SpaceVfs, tree: DiskTree) -> Result<Self> {
        let mut files = vfs.files_for_disk(&tree)?;
        if tree == DiskTree::Repository {
            files.retain(|file| other_worktree(&BTreeSet::new(), &file.path).is_none());
        }
        Ok(Self::of_files(tree, files))
    }

    /// Leave out refs of the daemon that the disk takes for others of them. They stay in the
    /// store, and are shown once there is room.
    pub fn leave_out_refs(&mut self, folding: Folding) {
        if folding.is_exact() {
            return;
        }
        let own_ref = |file: &StoredFile| {
            let name = file.path.strip_prefix(".git/")?;
            is_own_ref(name).then(|| name.to_owned())
        };
        let mut files = std::mem::take(&mut self.files);
        let names: Vec<String> = files.iter().filter_map(own_ref).collect();
        let mut room = RoomForRefs::new(folding, names.iter().map(String::as_str));
        files.retain(|file| own_ref(file).is_none_or(|name| room.take(&name)));
        *self = Self::of_files(self.tree.clone(), files);
    }

    /// The plan to write `files` of `tree`.
    pub(super) fn of_files(tree: DiskTree, files: Vec<StoredFile>) -> Self {
        let sizes = files.iter().filter(|file| file.inode.ftype == FType3::Reg);
        let bytes = sizes.fold(0_u64, |sum, file| sum.saturating_add(file.inode.size));
        Self { tree, files, bytes }
    }

    /// List the worktree of a workspace, for a repository that is on the disk already.
    /// `None` if the store has none.
    pub fn of_worktree(vfs: &SpaceVfs, workspace: &WorkspaceName) -> Result<Option<Self>> {
        let tree = DiskTree::Repository;
        let worktree = worktree_path(workspace);
        let mut files = vfs.files_for_disk(&tree)?;
        files.retain(|file| {
            let rest = file.path.strip_prefix(&worktree);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        let plan = Self::of_files(tree, files);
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

/// Refuse to copy more than fits. The volume of the copy keeps the reserve of a local store, which
/// can be on it as well.
pub fn check_room(plans: &[&TreePlan], space: &VolumeSpace) -> Result<()> {
    let files: u64 = plans.iter().map(|plan| plan.count()).sum();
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
pub(super) fn new_place(tree: &DiskTree) -> String {
    format!("{OWN_DIR}/new/{}", tree.path())
}

pub(super) fn kind_of(file: &StoredFile) -> DiskKind {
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
        if self.vfs.disk_trees()?.get(tree) == Some(&TreeState::New) {
            // An earlier try has ended before its files could be deleted.
            self.clear_new()?;
            self.vfs.set_disk_tree(tree, None)?;
        }
        self.vfs.set_disk_tree(tree, Some(TreeState::New))?;
        crash_point();
        let written = self.write(plan);
        let shown = written.and_then(|()| {
            let noted = self.show(tree);
            noted.and_then(|()| self.vfs.set_disk_tree(tree, Some(TreeState::Placed)))
        });
        if shown.is_err() {
            // The error of the writing says more than one of the cleaning up.
            if let Err(err) = self.take_back(tree) {
                tracing::warn!(error = %err, "a tree that was not copied in was not deleted");
            }
            return shown;
        }
        crash_point();
        Ok(())
    }

    /// Delete what there is of a tree that is not to be there after all. It can be at its path
    /// already. If it stayed, programs would write to files that no pass reads.
    fn take_back(&self, tree: &DiskTree) -> Result<()> {
        let (new, path) = (new_place(tree), tree.path());
        if self.look_at(&new)?.is_none() && self.look_at(&path)?.is_some() {
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            let moved = with_open_dir(self.disk, dir, || {
                self.disk.set_dir_mode(&path, OWNER_ALL)?;
                self.disk.rename(&path, &new)
            });
            moved.map_err(|err| at("take back", &path, &err))?;
        }
        self.clear_new()?;
        self.vfs.set_disk_tree(tree, None)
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

    /// Delete what an earlier try, or this one, has left before it got its name.
    pub fn clear_new(&self) -> Result<()> {
        delete_all(self.disk, &format!("{OWN_DIR}/new"))
    }

    /// Have the worktree of a workspace in the repository on the disk, as `plan` says. An earlier
    /// try can have ended after it was there and before its workspace was. It stays if it is what
    /// the store has. If not, it is written again, unless the disk has something of it that the
    /// store lacks.
    pub fn bring_worktree(&self, plan: &TreePlan, workspace: &WorkspaceName) -> Result<()> {
        let place = format!("{}/{}", plan.tree.path(), worktree_path(workspace));
        if self.look_at(&place)?.is_some() {
            if self.is_there(plan)? {
                return Ok(());
            }
            let kept = end_worktree(self.vfs, self.disk, &plan.tree.path(), workspace)?;
            if let Some(kept) = kept.first() {
                return Err(SpaceError::Validation {
                    reason: format!("the local copy already has '{}'", kept.path),
                });
            }
        }
        self.place_worktree(plan, workspace)
    }

    /// Whether every file of `plan` is on the disk with the content that the store has.
    fn is_there(&self, plan: &TreePlan) -> Result<bool> {
        for file in &plan.files {
            let path = format!("{}/{}", plan.tree.path(), file.path);
            let seen = self.look_at(&path)?;
            if seen.is_none() && self.stays_in_store(plan, file)? {
                continue;
            }
            let Some(seen) = seen.filter(|seen| seen.state.kind == kind_of(file)) else {
                return Ok(false);
            };
            let is_same = match seen.state.kind {
                DiskKind::Dir => true,
                DiskKind::File => {
                    let opened = self.disk.open_file(&path);
                    let compared = opened.map(|mut opened| {
                        let size = seen.state.size;
                        self.vfs
                            .has_content(&plan.tree, &file.path, size, &mut opened)
                    });
                    compared.map_err(|err| at("read", &path, &err))??
                }
                // The one for `jj` is in every worktree. One that cannot be read is another.
                DiskKind::Symlink => {
                    let target = file.inode.symlink_target.as_ref();
                    let read = self.disk.read_link(&path);
                    read.is_ok_and(|read| Some(&read) == target)
                }
                DiskKind::Special => false,
            };
            if !is_same {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Write the worktree of a workspace, in the repository that programs use. Its files
    /// are there at once, like a tree. If the daemon ends before they are noted, the next pass
    /// finds them with the content that the store has.
    fn place_worktree(&self, plan: &TreePlan, workspace: &WorkspaceName) -> Result<()> {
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
            let noted = self.vfs.note_written(&plan.tree, &notes);
            noted.inspect_err(|_| {
                // Left there, it would be in the way of the next try.
                if let Err(err) = self.disk.rename(&to, &from) {
                    tracing::warn!(error = %err, "a worktree that was not copied in stays");
                }
            })
        });
        let cleared = self.clear_new();
        written.and(cleared)
    }

    pub(super) fn look_at(&self, path: &str) -> Result<Option<Seen>> {
        let seen = self.disk.state(path);
        seen.map_err(|err| at("look at", path, &err))
    }

    /// Create the directories that lead to `path`, which is in `.kleya/`.
    pub(super) fn create_dirs(&self, path: &str) -> Result<()> {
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

    /// Whether a file has no place on the disk, because of what is in it.
    fn stays_in_store(&self, plan: &TreePlan, file: &StoredFile) -> Result<bool> {
        if !file.is_decided_by_content(&plan.tree) {
            return Ok(false);
        }
        Ok(file.stays_in_store(&plan.tree, &self.read(file, 0)?))
    }

    /// Write all files of `plan` below `place`. Returns what to note of them.
    fn write_files(&self, plan: &TreePlan, place: &str) -> Result<Vec<WrittenFile>> {
        let mut ahead = Ahead::new(plan);
        let mut left_out = BTreeSet::new();
        for (number, file) in plan.files.iter().enumerate() {
            self.stop.check((self.clock)())?;
            if self.stays_in_store(plan, file)? {
                left_out.insert(file.path.as_str());
                let bytes = file.inode.size;
                self.progress.bytes.fetch_add(bytes, Ordering::Relaxed);
            } else {
                let path = format!("{place}/{}", file.path);
                self.write_one(&path, (number, file), &mut ahead)?;
            }
            self.progress.files.fetch_add(1, Ordering::Relaxed);
        }
        crash_point();
        self.finish(plan, place, &left_out)
    }

    pub(super) fn write_one(
        &self,
        path: &str,
        (number, file): (usize, &StoredFile),
        ahead: &mut Ahead<'_>,
    ) -> Result<()> {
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
                    self.stop.check((self.clock)())?;
                    {
                        let _tasks = self.tasks.enter();
                        ahead.fetch(self.vfs, (number, written));
                    }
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

    /// Give the directories their modes and times, and note every file as it is on the disk. The
    /// kernel has written all of them back after that, and the clock has moved on, so they are
    /// settled: only the daemon has written to them.
    ///
    /// The files in `left_out` were not written.
    fn finish(
        &self,
        plan: &TreePlan,
        place: &str,
        left_out: &BTreeSet<&str>,
    ) -> Result<Vec<WrittenFile>> {
        let mut written = Vec::with_capacity(plan.files.len());
        let files = plan.files.iter().rev();
        // What is in a directory comes before it, because its mode can close it to its owner.
        for file in files.filter(|file| !left_out.contains(file.path.as_str())) {
            let path = format!("{place}/{}", file.path);
            let seen = if file.inode.ftype == FType3::Dir {
                let finished = self.finish_dir(&path, file);
                Some(finished.map_err(|err| at("finish", &path, &err))?)
            } else {
                self.look_at(&path)?
            };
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
        assert_eq!(written.len() + left_out.len(), plan.files.len());
        let times: Vec<_> = written.iter().map(|file| file.noted.state.ctime).collect();
        let is_settled = write_back(self.disk, &times)?;
        for file in &mut written {
            file.noted.is_settled = is_settled;
        }
        Ok(written)
    }

    fn finish_dir(&self, path: &str, file: &StoredFile) -> std::io::Result<Seen> {
        let dir = self.disk.dir(path)?;
        set_time(&dir, file.inode.mtime_ns)?;
        set_mode(&dir, file.inode.mode)?;
        state_of(&dir)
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

/// Asks for the chunks that are written next, so that neighbours share a request.
pub(super) struct Ahead<'p> {
    files: &'p [StoredFile],
    /// First file whose chunks were not looked at.
    next: usize,
    /// Chunks of the files before that, which were not asked for: the number of the file, where
    /// the chunk begins in it, and the chunk.
    waiting: VecDeque<(usize, u64, Blake3Digest)>,
    /// Where the chunks begin that were asked for and are not written yet.
    asked: VecDeque<(usize, u64)>,
}

impl<'p> Ahead<'p> {
    pub(super) fn new(plan: &'p TreePlan) -> Self {
        Self {
            files: &plan.files,
            next: 0,
            waiting: VecDeque::new(),
            asked: VecDeque::new(),
        }
    }

    /// The chunks to ask for when the part at `at` is about to be written, which is the number of a
    /// file and an offset. Afterwards as many are on their way as may be, or all that are left.
    fn wanted(&mut self, at: (usize, u64)) -> Vec<Blake3Digest> {
        while self.asked.front().is_some_and(|asked| *asked < at) {
            self.asked.pop_front();
        }
        let mut wanted = Vec::new();
        while self.asked.len() < COPY_FETCHES_MAX {
            if let Some((file, begin, chunk)) = self.waiting.pop_front() {
                self.asked.push_back((file, begin));
                wanted.push(chunk);
            } else if let Some(file) = self.files.get(self.next) {
                let number = self.next;
                let chunks = file.chunks().into_iter();
                self.waiting
                    .extend(chunks.map(|(begin, chunk)| (number, begin, chunk)));
                self.next += 1;
            } else {
                break;
            }
        }
        assert!(self.asked.len() <= COPY_FETCHES_MAX);
        wanted
    }

    fn fetch(&mut self, vfs: &SpaceVfs, at: (usize, u64)) {
        let mut wanted = self.wanted(at);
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
    use crate::local_copy::reading::process_clock;
    use space_core::{limits::CHUNK_MAX_BYTES, model::SpaceName};
    use space_nfs::{ColdReadPolicy, EncryptedLocalStore, OfflineChunkHydrator};
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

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

    fn open_store(dir: &std::path::Path) -> SpaceVfs {
        let store = EncryptedLocalStore::open(&dir.join("store"), [7; 32], 1 << 20).unwrap();
        SpaceVfs::new(
            SpaceName::new("work").unwrap(),
            Arc::new(store),
            Arc::new(OfflineChunkHydrator),
            ColdReadPolicy::default(),
        )
        .unwrap()
    }

    /// The store has them all, for example since the Space was mounted.
    #[test]
    fn refs_of_the_daemon_for_which_the_disk_has_no_room_are_not_copied_in() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open_store(dir.path());
        let refs = [
            "heads/Foo",
            "heads/foo",
            "space/agent-1/Foo",
            "space/agent-1/foo/x",
            "space/agent-1/head",
        ];
        for name in refs {
            let entry = space_core::merkle::build_file_entry("x", 0o644, 5, b"x").unwrap();
            let path = format!("repo/.git/refs/{name}");
            vfs.seed_remote_file(&path, 0o644, 1, entry.entry.payload, None, false)
                .unwrap();
        }
        let planned = |folding| {
            let mut plan = TreePlan::new(&vfs, DiskTree::Repository).unwrap();
            plan.leave_out_refs(folding);
            let files = plan.files.iter();
            let refs = files.filter_map(|file| file.path.strip_prefix(".git/refs/space/"));
            let refs: BTreeSet<_> = refs.map(str::to_owned).collect();
            (
                refs,
                plan.has(".git/refs/heads/Foo") && plan.has(".git/refs/heads/foo"),
            )
        };
        let expected = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        let foo = ["agent-1/foo", "agent-1/foo/x"];
        let always = ["agent-1", "agent-1/Foo", "agent-1/head"];
        let all = [&always[..], &foo].concat();
        assert_eq!(planned(Folding::default()), (expected(&all), true));
        let ignores_case = Folding {
            ignores_case: true,
            ignores_form: false,
        };
        // Those of this host stay in the plan. Without one, a pass would take it for deleted.
        assert_eq!(planned(ignores_case), (expected(&always), true));
    }

    /// The last steps of copying in can fail when the tree is at its path already.
    #[test]
    #[cfg_attr(not(target_os = "linux"), ignore = "there are no local copies here")]
    fn a_tree_that_is_not_to_be_there_after_all_leaves_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open_store(dir.path());
        let root = dir.path().join("copy");
        fs::create_dir_all(root.join(".kleya/new/ws")).unwrap();
        for tree in ["ws/dev/d", "repo/.git"] {
            fs::create_dir_all(root.join(tree)).unwrap();
            fs::write(root.join(tree).join("x"), "x").unwrap();
        }
        for (path, mode) in [("ws/dev/d", 0o500), ("repo", 0o555), ("ws", 0o555)] {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode)).unwrap();
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let placing = Placing {
            vfs: &vfs,
            disk: &Disk::open_root(&root).unwrap(),
            tasks: runtime.handle(),
            progress: &Progress::default(),
            stop: &Stop::default(),
            clock: &process_clock(),
        };
        let dev = DiskTree::Workspace(WorkspaceName::new("dev").unwrap());
        for tree in [dev, DiskTree::Repository] {
            vfs.set_disk_tree(&tree, Some(TreeState::New)).unwrap();
            placing.take_back(&tree).unwrap();
            assert!(!root.join(tree.path()).exists());
            assert!(!root.join(".kleya/new").exists());
            placing.create_dirs(&new_place(&tree)).unwrap();
        }
        assert!(vfs.disk_trees().unwrap().is_empty());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn as_many_chunks_as_may_be_are_on_their_way_also_in_a_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open_store(dir.path());
        let mut noise = vec![0; CHUNK_MAX_BYTES * COPY_FETCHES_MAX];
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"noise").finalize_xof().fill(&mut noise);
        for (name, len) in [("a", 5_000), ("b", noise.len()), ("c", 5_000)] {
            let built = space_core::merkle::build_file_entry(name, 0o644, 5, &noise[..len]);
            let built = built.unwrap();
            let manifest = built.manifest.map(|(_, chunks)| chunks);
            let (path, size) = (format!("ws/dev/{name}"), len as u64);
            vfs.seed_remote_file(&path, 0o644, size, built.entry.payload, manifest, false)
                .unwrap();
        }
        let tree = DiskTree::Workspace(WorkspaceName::new("dev").unwrap());
        let plan = TreePlan::new(&vfs, tree).unwrap();
        let mut parts = Vec::new();
        for (number, file) in plan.files.iter().enumerate() {
            parts.extend(file.chunks().into_iter().map(|(at, it)| (number, at, it)));
        }
        assert!(parts.len() > 2 * COPY_FETCHES_MAX);
        let (mut ahead, mut asked) = (Ahead::new(&plan), Vec::new());
        for (written, (number, at, _)) in parts.iter().enumerate() {
            asked.extend(ahead.wanted((*number, *at)));
            assert_eq!(asked.len(), parts.len().min(written + COPY_FETCHES_MAX));
        }
        let all: Vec<_> = parts.into_iter().map(|(_, _, chunk)| chunk).collect();
        assert_eq!(asked, all);
    }
}

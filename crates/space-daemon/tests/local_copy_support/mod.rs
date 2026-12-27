//! A copy with a real local store, on real files.

use space_core::{
    limits::COPY_FILES_MAX,
    local_copy::{CopyProblemReason, FlushGate, PassOrder, PassPurpose, TreeState},
    model::{Blake3Digest, SpaceName, WorkspaceName},
    Result,
};
use space_daemon::local_copy::{
    disk::Disk,
    end::{end_tree, end_worktree},
    pass::{self, PassContext, Report, Stop},
    place::{Placing, Progress, TreePlan},
    reading::{process_clock, Clock, Paces},
    record::{create_root, LocalCopyRecord},
};
use space_nfs::{
    proto::FType3, ColdReadPolicy, DiskTree, EncryptedLocalStore, OfflineChunkHydrator, SpaceVfs,
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::runtime::Runtime;

pub const KEY: [u8; 32] = [7; 32];

pub fn dev() -> DiskTree {
    workspace("dev")
}

pub fn workspace(name: &str) -> DiskTree {
    DiskTree::Workspace(WorkspaceName::new(name).unwrap())
}

/// Deletes itself, also with directories in it that nobody may write to, as those of a copy.
pub struct DiskDir(tempfile::TempDir);

impl DiskDir {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for DiskDir {
    fn drop(&mut self) {
        let chmod = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.path())
            .status();
        // A test may have failed already, so nothing here may panic.
        drop(chmod);
    }
}

/// A directory on a disk, because `/tmp` can be in memory, where no copy is made.
/// `KLEYA_COPY_TEST_DIR` names one on another file system.
pub fn disk_dir() -> DiskDir {
    let other = std::env::var_os("KLEYA_COPY_TEST_DIR").map(PathBuf::from);
    let dir = other.unwrap_or_else(|| env!("CARGO_TARGET_TMPDIR").into());
    DiskDir(tempfile::tempdir_in(dir).unwrap())
}

pub struct Copy {
    pub vfs: SpaceVfs,
    pub record: LocalCopyRecord,
    pub trees: BTreeMap<DiskTree, String>,
    pub paces: Paces,
    pub clock: Clock,
    pub runtime: Runtime,
    pub gate: FlushGate,
    pub stop: Stop,
}

pub fn open_store(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(&dir.join("store"), KEY, 1 << 30).unwrap();
    let space = SpaceName::new("work").unwrap();
    let source = Arc::new(OfflineChunkHydrator);
    SpaceVfs::new(space, Arc::new(store), source, ColdReadPolicy::default()).unwrap()
}

fn space_id() -> space_core::model::SpaceId {
    let id = Blake3Digest::hash(b"a Space").to_hex();
    serde_json::from_value(serde_json::json!(id)).unwrap()
}

impl Copy {
    /// Open the store in `dir`, and make an empty copy in `dir/copy`.
    pub fn new(dir: &Path) -> Self {
        let record = LocalCopyRecord::new(space_id(), dir.join("copy")).unwrap();
        record.write(dir).unwrap();
        create_root(&record).unwrap();
        Self::open(dir, &[])
    }

    /// Go on with the copy in `dir`, which has these trees.
    pub fn open(dir: &Path, trees: &[DiskTree]) -> Self {
        let record = LocalCopyRecord::read(dir).unwrap().unwrap();
        let vfs = open_store(dir);
        vfs.set_mount_root(Some(record.path.display().to_string()));
        let clock = process_clock();
        let mut copy = Self {
            vfs,
            record,
            trees: BTreeMap::new(),
            paces: Paces::new(Arc::clone(&clock)),
            clock,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap(),
            gate: FlushGate::default(),
            stop: Stop::default(),
        };
        for tree in trees {
            copy.lease(tree);
            copy.trees.insert(tree.clone(), tree.path());
        }
        copy
    }

    /// A copy of an empty repository with one commit, and a worktree for `dev`.
    pub fn with_repository(dir: &Path) -> Self {
        let mut copy = Self::new(dir);
        copy.place(&DiskTree::Repository).unwrap();
        copy.place(&dev()).unwrap();
        copy.git("repo", &["init", "-q", "-b", "main"]);
        copy.git("repo", &["config", "gc.auto", "0"]);
        copy.git("repo", &["commit", "-q", "--allow-empty", "-m", "first"]);
        copy.git("repo", &["worktree", "add", "-q", "../ws/dev", "-b", "dev"]);
        copy.settled_pass();
        copy
    }

    fn lease(&self, tree: &DiskTree) {
        if let DiskTree::Workspace(workspace) = tree {
            self.vfs.activate_workspace_lease(workspace).unwrap();
        }
    }

    pub fn disk(&self) -> Disk {
        Disk::open(&self.record.path, &self.record.copy_id).unwrap()
    }

    pub fn place(&mut self, tree: &DiskTree) -> Result<()> {
        self.place_for(tree, &[])
    }

    /// Place `tree` in a copy that also gets `others`.
    pub fn place_for(&mut self, tree: &DiskTree, others: &[DiskTree]) -> Result<()> {
        self.lease(tree);
        let mut trees = self.trees.clone();
        trees.insert(tree.clone(), tree.path());
        let mut held = pass::held(&trees);
        held.extend(others.iter().filter_map(|tree| match tree {
            DiskTree::Workspace(workspace) => Some(workspace.clone()),
            DiskTree::Repository => None,
        }));
        let plan = TreePlan::new(&self.vfs, tree.clone(), &held)?;
        assert!(plan.count() < COPY_FILES_MAX);
        let (disk, progress) = (self.disk(), Progress::default());
        let placing = Placing {
            vfs: &self.vfs,
            disk: &disk,
            tasks: self.runtime.handle(),
            progress: &progress,
            stop: &self.stop,
            clock: &self.clock,
        };
        if let (DiskTree::Workspace(workspace), true) =
            (tree, self.trees.contains_key(&DiskTree::Repository))
        {
            let is_there = self
                .at(&format!("repo/.git/worktrees/{workspace}"))
                .exists();
            let worktree = TreePlan::of_worktree(&self.vfs, workspace)?;
            if let Some(worktree) = worktree.filter(|_| !is_there) {
                placing.place_worktree(&worktree, workspace)?;
            }
        }
        placing.place(&plan)?;
        self.trees = trees;
        Ok(())
    }

    pub fn try_pass(&mut self, purpose: PassPurpose) -> Result<(Report, PassOrder)> {
        self.gate.begin();
        let context = PassContext {
            vfs: &self.vfs,
            root: &self.record.path,
            copy_id: &self.record.copy_id,
            trees: &self.trees,
            purpose,
            stop: &self.stop,
        };
        let (report, order) = pass::run(&context, &mut self.paces)?;
        self.gate.complete(&order);
        assert!(self.gate.may_flush());
        Ok((report, order))
    }

    /// Read unsettled files after a write-back. Returns how many are settled now.
    pub fn settle(&mut self) -> u64 {
        let context = PassContext {
            vfs: &self.vfs,
            root: &self.record.path,
            copy_id: &self.record.copy_id,
            trees: &self.trees,
            purpose: PassPurpose::Awaited,
            stop: &self.stop,
        };
        pass::settle(&context, &mut self.paces).unwrap().0
    }

    /// A pass that somebody waits for.
    pub fn pass(&mut self) -> Report {
        self.try_pass(PassPurpose::Awaited).unwrap().0
    }

    /// A pass of its own.
    pub fn background(&mut self) -> Report {
        self.try_pass(PassPurpose::Background).unwrap().0
    }

    /// From now on no reading takes time, so a pass that nobody waits for reads a file again
    /// whenever it has changed. By the real clock it does not after a slow reading.
    pub fn read_without_pause(&mut self) {
        self.paces = Paces::new(set_clock().0);
    }

    /// A pass that leaves nothing out.
    pub fn settled_pass(&mut self) -> Report {
        let report = self.pass();
        assert_eq!(report.problems.named(), [], "nothing is left out");
        assert!(report.has_git_state);
        report
    }

    pub fn end(&mut self, tree: &DiskTree) -> Vec<String> {
        self.runtime.block_on(self.vfs.store().synced()).unwrap();
        let place = self.trees.remove(tree).unwrap();
        let mut kept = end_tree(&self.vfs, &self.disk(), tree, &place).unwrap();
        if let (DiskTree::Workspace(workspace), true) =
            (tree, self.trees.contains_key(&DiskTree::Repository))
        {
            kept.extend(end_worktree(&self.vfs, &self.disk(), "repo", workspace).unwrap());
        }
        kept.into_iter().map(|problem| problem.path).collect()
    }

    pub fn state(&self, tree: &DiskTree) -> Option<TreeState> {
        self.vfs.disk_trees().unwrap().get(tree).copied()
    }

    pub fn at(&self, path: &str) -> PathBuf {
        self.record.path.join(path)
    }

    pub fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.at(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    /// Run Git in a directory of the copy.
    pub fn git(&self, dir: &str, args: &[&str]) -> String {
        let output = git_in(&self.at(dir), args);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// What the store has of a tree, by path.
    pub fn stored(&self, tree: &DiskTree) -> BTreeMap<String, Stored> {
        let read = async {
            let mut stored = BTreeMap::new();
            for file in self.vfs.files_for_disk(tree).unwrap() {
                let mut data = Vec::new();
                while file.inode.ftype == FType3::Reg && (data.len() as u64) < file.inode.size {
                    let part = self.vfs.read_for_disk(&file, data.len() as u64).await;
                    data.extend(part.unwrap());
                }
                let what = match file.inode.ftype {
                    FType3::Dir => Stored::Dir,
                    FType3::Lnk => Stored::Link(file.inode.symlink_target.clone().unwrap()),
                    FType3::Reg => Stored::File(data),
                };
                stored.insert(file.path, what);
            }
            stored
        };
        self.runtime.block_on(read)
    }

    /// What the disk has of a tree.
    pub fn on_disk(&self, tree: &DiskTree) -> BTreeMap<String, Stored> {
        let root = self.at(&tree.path());
        let mut found = BTreeMap::new();
        let mut waiting = vec![String::new()];
        while let Some(dir) = waiting.pop() {
            for entry in fs::read_dir(root.join(&dir)).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                let path = if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                };
                let kind = entry.file_type().unwrap();
                let what = if kind.is_dir() {
                    waiting.push(path.clone());
                    Stored::Dir
                } else if kind.is_symlink() {
                    let target = fs::read_link(entry.path()).unwrap();
                    Stored::Link(target.into_os_string().into_string().unwrap())
                } else {
                    Stored::File(fs::read(entry.path()).unwrap())
                };
                found.insert(path, what);
            }
        }
        found
    }

    /// The store has exactly what the disk has. The links between a worktree and the repository
    /// are the exception: they do not name this host in the store.
    pub fn assert_same(&self) {
        for tree in self.trees.keys() {
            // Files that Git can make again are not stored.
            let is_link = |path: &str| {
                let is_derived = path.starts_with(".git/objects/info/commit-graph");
                path == ".git" || path.ends_with("/gitdir") || is_derived
            };
            let (mut stored, mut on_disk) = (self.stored(tree), self.on_disk(tree));
            stored.retain(|path, _| !is_link(path));
            on_disk.retain(|path, _| !is_link(path));
            let only_in = |one: &BTreeMap<String, Stored>, other: &BTreeMap<String, Stored>| {
                let paths = one.keys().filter(|path| !other.contains_key(*path));
                paths.cloned().collect::<Vec<_>>()
            };
            let only = (only_in(&stored, &on_disk), only_in(&on_disk, &stored));
            let what = "only in the store, and only on the disk";
            assert_eq!(only, (vec![], vec![]), "{}: {what}", tree.path());
            for (path, file) in &on_disk {
                assert!(stored[path] == *file, "{}/{path}", tree.path());
            }
        }
    }

    /// Write the repository of the store to `to`, and have Git check that its refs, `HEAD` and
    /// index have their objects.
    pub fn check_stored_repository(&self, to: &Path) {
        for (path, file) in self.stored(&DiskTree::Repository) {
            let path = to.join(path);
            match file {
                Stored::Dir => fs::create_dir_all(path).unwrap(),
                Stored::Link(target) => std::os::unix::fs::symlink(target, path).unwrap(),
                Stored::File(data) => {
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, data).unwrap();
                }
            }
        }
        // A reflog can name an object that Git has made after the pass had listed the objects.
        // The worktrees of the store lead to a directory that is not here, so only their refs and
        // indexes are checked.
        let output = git_in(
            to,
            &[
                "fsck",
                "--connectivity-only",
                "--no-dangling",
                "--no-reflogs",
            ],
        );
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{said}");
        assert!(!said.contains("missing"), "{said}");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Dir,
    File(Vec<u8>),
    Link(String),
}

impl Stored {
    pub fn text(text: &str) -> Self {
        Self::File(text.as_bytes().to_vec())
    }
}

/// Git without the configuration of whoever runs the test.
pub fn git_in(dir: &Path, args: &[&str]) -> Output {
    let identity = [
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(identity)
        .output()
        .unwrap()
}

/// The reasons and paths of all problems.
pub fn problems(report: &Report) -> Vec<(CopyProblemReason, &str)> {
    let named = report.problems.named().iter();
    named.map(|p| (p.reason, p.path.as_str())).collect()
}

/// A clock that a test sets.
pub fn set_clock() -> (Clock, Arc<std::sync::Mutex<Duration>>) {
    let now = Arc::new(std::sync::Mutex::new(Duration::ZERO));
    let read = Arc::clone(&now);
    (Arc::new(move || *read.lock().unwrap()), now)
}

/// A clock by which every look takes a second, so that reading a file takes long.
pub fn slow_clock() -> Clock {
    let looks = AtomicU64::new(0);
    Arc::new(move || Duration::from_secs(looks.fetch_add(1, Ordering::SeqCst)))
}

/// A program that adds a line to the file at `path` at every look at `clock`, until the flag is
/// set. A pass looks before each piece that it reads, so the file changes during every reading,
/// however fast that is and whatever else the machine does.
pub fn writes_at_every_look(path: &Path, clock: Clock) -> (Clock, Arc<AtomicBool>) {
    let log = fs::OpenOptions::new().append(true).open(path).unwrap();
    let is_done = Arc::new(AtomicBool::new(false));
    let ends = Arc::clone(&is_done);
    let clock: Clock = Arc::new(move || {
        if !ends.load(Ordering::SeqCst) {
            (&log).write_all(b"line\n").unwrap();
        }
        clock()
    });
    (clock, is_done)
}

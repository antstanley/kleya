//! A local copy on a real disk that is quiet while a pass goes on.
//!
//! The daemon has to open every path name by name, and to look at each file before and after it
//! has read it. Nothing changes here meanwhile, so this only lists, reads and compares.

use super::{dev, open, Op};
use space_core::{
    local_copy::{
        compare, git_state_change, Change, Comparison, DiskKind, DiskState, DiskTime, Found,
        Listing, Noted, NotedFiles, Part, PassPurpose, Proof, TreeRules, TreeState,
    },
    slices::SpaceIgnore,
    vcs::{WORKTREE_EXCLUDE, WORKTREE_EXCLUDE_TARGET},
};
use space_nfs::{DiskFile, DiskTree, OnDiskAs, SpaceVfs, TakeOver};
use std::{
    fs::{self, File, Permissions},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

/// Directories that are there from the beginning.
pub const DIRS: [&str; 5] = [
    "repo/.git/objects",
    "repo/.git/refs",
    "repo/.git/refs/heads",
    "repo/.git/worktrees/dev",
    "repo/.git/info",
];

/// What makes a repository of the directories.
pub fn head() -> Op {
    Op::Write {
        path: "repo/.git/HEAD".into(),
        data: b"ref: refs/heads/main\n".to_vec(),
    }
}

pub const fn time_ns(number: usize) -> u64 {
    (1_000 + number as u64) * 1_000_000_000 + 7
}

pub struct Copy {
    vfs: Arc<SpaceVfs>,
    store: tempfile::TempDir,
    disk: tempfile::TempDir,
    /// Transactions with files that need not go together.
    pub transactions: usize,
}

fn state(path: &Path) -> DiskState {
    let meta = path.symlink_metadata().unwrap();
    let ftype = meta.file_type();
    let kind = if ftype.is_dir() {
        DiskKind::Dir
    } else if ftype.is_symlink() {
        DiskKind::Symlink
    } else {
        assert!(!ftype.is_socket() && !ftype.is_fifo());
        DiskKind::File
    };
    let time = |seconds, nanos| DiskTime {
        seconds,
        nanos: u32::try_from(nanos).unwrap(),
    };
    DiskState {
        ino: meta.ino(),
        kind,
        mode: meta.mode() & 0o7777,
        size: meta.size(),
        mtime: time(meta.mtime(), meta.mtime_nsec()),
        ctime: time(meta.ctime(), meta.ctime_nsec()),
    }
}

impl Copy {
    pub fn new() -> Self {
        let (store, disk) = (super::private_dir(), super::private_dir());
        let vfs = Arc::new(open(store.path()));
        for path in DIRS.iter().chain(&["ws/dev"]) {
            fs::create_dir_all(disk.path().join(path)).unwrap();
        }
        // The server makes this link with the worktree. A local copy begins with the files of the
        // store, so it has the link too.
        let exclude = disk
            .path()
            .join("repo/.git/worktrees/dev")
            .join(WORKTREE_EXCLUDE);
        fs::create_dir(exclude.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(WORKTREE_EXCLUDE_TARGET, exclude).unwrap();
        for tree in [dev(), DiskTree::Repository] {
            for state in [TreeState::New, TreeState::Placed] {
                vfs.set_disk_tree(&tree, Some(state)).unwrap();
            }
        }
        let mut copy = Self {
            vfs,
            store,
            disk,
            transactions: 0,
        };
        assert!(copy.apply(&head(), 0));
        let first = copy.pass(PassPurpose::Awaited);
        assert!(first.contains(&"repo/.git/HEAD".to_owned()), "{first:?}");
        // The daemon notes the files that it places in a copy. Here a pass has taken the link of
        // the worktree over, which is an edit of the workspace that no history has made.
        super::confirm(copy.vfs());
        copy
    }

    pub fn vfs(&self) -> &SpaceVfs {
        &self.vfs
    }

    /// The daemon ends and another one goes on.
    pub fn with_new_daemon(self) -> Self {
        let Self {
            vfs,
            store,
            disk,
            transactions,
        } = self;
        drop(vfs);
        Self {
            vfs: Arc::new(open(store.path())),
            store,
            disk,
            transactions,
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.disk.path().join(path)
    }

    fn touch(&self, path: &Path, number: usize) {
        let time = UNIX_EPOCH + Duration::from_nanos(time_ns(number));
        assert!(path.starts_with(self.disk.path()));
        File::options()
            .read(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    /// Do it, and return whether that was possible.
    pub fn apply(&self, op: &Op, number: usize) -> bool {
        let set_mode = |path: &Path, mode| fs::set_permissions(path, Permissions::from_mode(mode));
        match op {
            Op::Write { path, data } => {
                let path = self.at(path);
                if path.is_symlink() || fs::write(&path, data).is_err() {
                    return false;
                }
                set_mode(&path, 0o644).unwrap();
                self.touch(&path, number);
                true
            }
            Op::Mkdir(path) => {
                let path = self.at(path);
                fs::create_dir(&path).is_ok() && set_mode(&path, 0o755).is_ok()
            }
            Op::Symlink { path, target } => {
                let path = self.at(path);
                let is_made = std::os::unix::fs::symlink(target, &path).is_ok();
                if is_made {
                    let time = format!("@{}.000000007", time_ns(number) / 1_000_000_000);
                    let mut touch = std::process::Command::new("touch");
                    let touched = touch.args(["-h", "-d", &time]).arg(path).status();
                    assert!(touched.unwrap().success());
                }
                is_made
            }
            Op::Link { from, to } => fs::hard_link(self.at(from), self.at(to)).is_ok(),
            Op::Rename { from, to } => fs::rename(self.at(from), self.at(to)).is_ok(),
            Op::Remove(path) => fs::remove_file(self.at(path)).is_ok(),
            Op::Rmdir(path) => fs::remove_dir(self.at(path)).is_ok(),
            Op::Chmod { path, mode } => {
                let path = self.at(path);
                !path.is_symlink() && set_mode(&path, *mode).is_ok()
            }
            Op::Touch(path) => {
                let path = self.at(path);
                let is_there = !path.is_symlink() && path.exists();
                if is_there {
                    self.touch(&path, number);
                }
                is_there
            }
        }
    }

    fn list(&self, tree: &DiskTree, rules: TreeRules<'_>) -> Listing {
        let root = self.at(&tree.path());
        let mut listing = Listing::new();
        let mut waiting = vec![root.clone()];
        while let Some(dir) = waiting.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(&root).unwrap().to_str().unwrap();
                if rules.part(name) == Part::Skipped {
                    continue;
                }
                let state = state(&path);
                listing.insert(name.to_owned(), Found::Seen(state));
                if state.kind.is_dir() {
                    waiting.push(path);
                }
            }
        }
        listing
    }

    fn read<'v>(&self, vfs: &'v SpaceVfs, tree: &DiskTree, change: &Change) -> DiskFile<'v> {
        let path = self.at(&tree.path()).join(&change.path);
        let is = match change.state.kind {
            DiskKind::Dir => OnDiskAs::Dir,
            DiskKind::Symlink => {
                let target = fs::read_link(&path).unwrap();
                OnDiskAs::Symlink(target.into_os_string().into_string().unwrap())
            }
            _ => {
                let mut file = File::open(&path).unwrap();
                let read = vfs.read_from_disk(tree, &change.path, &change.state, &mut file);
                OnDiskAs::File(read.unwrap())
            }
        };
        assert_eq!(state(&path), change.state, "the disk is not quiet");
        DiskFile {
            path: change.path.clone(),
            noted: Noted {
                state: change.state,
                is_settled: false,
            },
            is,
        }
    }

    fn take(&mut self, change: TakeOver<'_>, vfs: &SpaceVfs, root: &str) -> Vec<String> {
        if change.is_empty() {
            return Vec::new();
        }
        self.transactions += 1;
        let done = vfs.take_over(change).unwrap();
        assert_eq!(done.left_out, [""; 0]);
        let edited = done.edited.into_iter();
        edited.map(|path| format!("{root}/{path}")).collect()
    }

    /// Take over changes that need not go together.
    fn take_all(&mut self, vfs: &SpaceVfs, tree: &DiskTree, all: &[Change]) -> Vec<String> {
        let mut edited = Vec::new();
        let mut batch = TakeOver::new(tree.clone());
        for change in all {
            if batch.is_full() {
                let full = std::mem::replace(&mut batch, TakeOver::new(tree.clone()));
                edited.extend(self.take(full, vfs, &tree.path()));
            }
            batch.store(self.read(vfs, tree, change));
        }
        edited.extend(self.take(batch, vfs, &tree.path()));
        edited
    }

    /// One pass over both trees. Returns the paths of what was an edit.
    pub fn pass(&mut self, purpose: PassPurpose) -> Vec<String> {
        let vfs = Arc::clone(&self.vfs);
        self.pass_into(&vfs, purpose)
    }

    fn pass_into(&mut self, vfs: &SpaceVfs, purpose: PassPurpose) -> Vec<String> {
        let ignore = SpaceIgnore::with_defaults();
        let trees = [
            (dev(), TreeRules::Workspace(&ignore)),
            (DiskTree::Repository, TreeRules::Repository),
        ];
        let listed = trees.clone().map(|(tree, rules)| self.list(&tree, rules));
        let look = |vfs: &SpaceVfs| -> [(NotedFiles, Comparison); 2] {
            std::array::from_fn(|at| {
                let noted = vfs.noted_files(&trees[at].0).unwrap();
                let compared = compare(trees[at].1, &noted, &listed[at], purpose).unwrap();
                (noted, compared)
            })
        };
        let mut edited = Vec::new();
        let first = look(vfs);
        for ((tree, _), (_, compared)) in trees.iter().zip(&first) {
            edited.extend(self.take_all(vfs, tree, &compared.changed));
            edited.extend(self.take_all(vfs, tree, &compared.unsettled));
        }
        edited.extend(self.store_git_state(vfs, &listed[1], purpose));
        let second = look(vfs).map(|(_, compared)| compared);
        for (at, (tree, _)) in trees.iter().enumerate() {
            let noted = [0, 1].map(|at| vfs.noted_files(&trees[at].0).unwrap());
            let proofs = proofs(&trees, &noted, &first, &second);
            let proof = Proof {
                others: &proofs[1 - at..2 - at],
                ..proofs[at]
            };
            edited.extend(self.take_all(vfs, tree, &proof.confirm_changes().store));
            let dirs = proof.confirm_dirs();
            assert!(dirs.deferred.is_empty(), "{dirs:?}");
            for dir in &dirs.into_dirs {
                let mut change = TakeOver::new(tree.clone());
                change.store(self.read(vfs, tree, dir));
                edited.extend(self.take(change, vfs, &tree.path()));
            }
            edited.extend(self.take_all(vfs, tree, &dirs.below));
        }
        let noted = [0, 1].map(|at| vfs.noted_files(&trees[at].0).unwrap());
        let proofs = proofs(&trees, &noted, &first, &second);
        for (at, (tree, _)) in trees.iter().enumerate() {
            let proof = Proof {
                others: &proofs[1 - at..2 - at],
                ..proofs[at]
            };
            let last = proof.confirm_removals(true);
            assert!(last.deferred.is_empty(), "{last:?}");
            for exchange in &last.into_files {
                let mut change = TakeOver::new(tree.clone());
                for path in &exchange.removed {
                    change.remove(path);
                }
                change.store(self.read(vfs, tree, &exchange.change));
                edited.extend(self.take(change, vfs, &tree.path()));
            }
            let mut change = TakeOver::new(tree.clone());
            for path in &last.remove {
                change.remove(path);
            }
            edited.extend(self.take(change, vfs, &tree.path()));
        }
        edited
    }

    fn store_git_state(
        &mut self,
        vfs: &SpaceVfs,
        listing: &Listing,
        purpose: PassPurpose,
    ) -> Vec<String> {
        let tree = DiskTree::Repository;
        let noted = vfs.noted_files(&tree).unwrap();
        let state = git_state_change(&noted, listing, purpose).unwrap();
        assert!(state.problems.is_empty(), "{:?}", state.problems);
        let mut change = TakeOver::new(tree.clone());
        for path in &state.remove {
            change.remove(path);
        }
        for file in &state.store {
            change.store(self.read(vfs, &tree, file));
        }
        self.take(change, vfs, "repo")
    }
}

fn proofs<'a>(
    trees: &'a [(DiskTree, TreeRules<'a>); 2],
    noted: &'a [NotedFiles; 2],
    first: &'a [(NotedFiles, Comparison); 2],
    second: &'a [Comparison; 2],
) -> [Proof<'a>; 2] {
    std::array::from_fn(|at| Proof {
        rules: trees[at].1,
        noted: &noted[at],
        first: &first[at].1,
        second: &second[at],
        unstored: &[],
        others: &[],
    })
}

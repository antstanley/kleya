//! Notices a build that waits for ever: a build script has started another Cargo, and that one
//! waits for the lock of the first, which waits for the script.
//!
//! The kernel says who holds a lock and who waits for it, and the parents of a process say who has
//! started it. A Cargo that waits for one above it can never go on. Only Linux has these files. On
//! macOS nothing is noticed.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

const LOCKS: &str = "/proc/locks";
/// Largest list of locks that is read (1 MiB). A line has less than 100 bytes.
const LOCKS_BYTES_MAX: u64 = 1_048_576;
/// Parents that are looked at for one process.
const PARENTS_MAX: usize = 64;

/// Processes that wait for each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stuck {
    /// Holds the lock.
    outer: u32,
    /// Waits for it, and was started below the other one.
    inner: u32,
    /// Number of the locked file on its disk.
    inode: u64,
}

/// What a list of the kernel says about locks.
#[derive(Debug, Default, PartialEq, Eq)]
struct Locks<'a> {
    /// Who holds a lock of a file.
    holders: BTreeMap<&'a str, BTreeSet<u32>>,
    /// Who waits for one.
    waiting: Vec<(&'a str, u32)>,
}

/// Looks for such a build below one program.
#[derive(Debug)]
pub(super) struct Watch {
    /// Where Cargo has its build files.
    builds: PathBuf,
    program: u32,
    /// What the last look has found. A short wait looks the same as one that never ends.
    before: Option<Stuck>,
    is_told: bool,
}

impl<'a> Locks<'a> {
    fn of(list: &'a str) -> Self {
        let mut locks = Self::default();
        for line in list.lines() {
            // `3: FLOCK ADVISORY WRITE 100 103:01:17445839 0 EOF`, with `->` after the number for
            // one that waits. The last part of the file is its inode.
            let mut words = line.split_whitespace().skip(1).peekable();
            let is_waiting = words.next_if_eq(&"->").is_some();
            let (Some("FLOCK"), Some(process), Some(file)) =
                (words.next(), words.nth(2), words.next())
            else {
                continue;
            };
            // One in another container has no number here.
            let Ok(process) = process.parse() else {
                continue;
            };
            if is_waiting {
                locks.waiting.push((file, process));
            } else {
                locks.holders.entry(file).or_default().insert(process);
            }
        }
        locks
    }

    /// Each process that waits for one that has started it, itself or through others, if `program`
    /// has started both.
    fn nested<'b>(
        &'b self,
        program: u32,
        parent: impl Fn(u32) -> Option<u32> + 'b,
    ) -> impl Iterator<Item = Stuck> + 'b {
        self.waiting.iter().filter_map(move |(file, inner)| {
            let holders = self.holders.get(file)?;
            let parents = std::iter::successors(parent(*inner), |process| parent(*process));
            let above: Vec<u32> = parents.take(PARENTS_MAX).collect();
            let last = above.iter().position(|process| *process == program)?;
            let outer = above[..=last].iter().find(|one| holders.contains(one))?;
            Some(Stuck {
                outer: *outer,
                inner: *inner,
                inode: file.rsplit(':').next()?.parse().ok()?,
            })
        })
    }
}

fn parent(process: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{process}/status")).ok()?;
    let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
    parent.trim().parse().ok()
}

/// Whether `process` has the file `inode` open, and below `dir`. The directory for caches may be a
/// link, and the kernel names what it leads to. Cargo has locks elsewhere too, as in its home.
///
/// The number of the disk is not compared: some file systems give another one to programs.
fn uses(process: u32, dir: &Path, inode: u64) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    let files = fs::read_dir(format!("/proc/{process}/fd"));
    let mut files = files.into_iter().flatten().flatten();
    files.any(|file| {
        let file = file.path();
        fs::read_link(&file).is_ok_and(|path| path.starts_with(&dir))
            && fs::metadata(&file).is_ok_and(|meta| meta.ino() == inode)
    })
}

impl Watch {
    /// Watch the builds of `program`, whose build files are below `builds`.
    pub(super) fn new(builds: PathBuf, program: u32) -> Self {
        assert!(
            builds.is_absolute(),
            "the kernel names files by whole paths"
        );
        Self {
            builds,
            program,
            before: None,
            is_told: false,
        }
    }

    /// What to say about a build that was stuck at the last look too. It is said once.
    pub(super) fn look(&mut self) -> Option<String> {
        if self.is_told {
            return None;
        }
        let mut locks = String::new();
        let file = File::open(LOCKS).ok()?;
        file.take(LOCKS_BYTES_MAX).read_to_string(&mut locks).ok()?;
        let locks = Locks::of(&locks);
        let mut found = locks.nested(self.program, parent);
        let found = found.find(|stuck| uses(stuck.inner, &self.builds, stuck.inode));
        self.confirm(found)
    }

    fn confirm(&mut self, found: Option<Stuck>) -> Option<String> {
        let is_same = found.is_some() && found == self.before;
        self.before = found;
        let Stuck { outer, inner, .. } = found.filter(|_| is_same)?;
        self.is_told = true;
        Some(format!(
            "a build waits for ever: Cargo (process {outer}) has started another Cargo (process \
             {inner}), most likely by a build script, and both use the build directory outside the \
             mount; stop the build and run it with `env -u CARGO_BUILD_BUILD_DIR`, or remove that \
             variable from the environment of the inner Cargo in the build script"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINES: &str = "\
1: POSIX  ADVISORY  WRITE 7 00:1c:985 0 EOF
2: FLOCK  ADVISORY  WRITE 100 103:01:55 0 EOF
2: -> FLOCK  ADVISORY  WRITE 120 103:01:55 0 EOF
2:    -> FLOCK  ADVISORY  READ 130 103:01:55 0 EOF
3: FLOCK  ADVISORY  WRITE 200 103:01:56 0 EOF
4: OFDLCK ADVISORY  WRITE -1 103:01:57 0 EOF
5: -> POSIX  ADVISORY  WRITE 8 00:1c:985 0 EOF
6: -> FLOCK  ADVISORY  WRITE 9 103:01:99 0 EOF
broken
7: FLOCK
";

    #[test]
    fn who_waits_for_whom_is_read_from_the_list_of_the_kernel() {
        let locks = Locks::of(LINES);
        let holders = [("103:01:55", [100].into()), ("103:01:56", [200].into())];
        assert_eq!(locks.holders, holders.into());
        let waiting = [("103:01:55", 120), ("103:01:55", 130), ("103:01:99", 9)];
        assert_eq!(locks.waiting, waiting);
        assert_eq!(Locks::of(""), Locks::default());
        // A lock that several share.
        let shared = "1: FLOCK ADVISORY READ 1 a:b:7 0 EOF\n1: FLOCK ADVISORY READ 2 a:b:7 0 EOF
            1: -> FLOCK ADVISORY WRITE 3 a:b:7 0 EOF";
        let below = |outer| {
            let parent = move |process| (process == 3).then_some(outer);
            Locks::of(shared).nested(outer, parent).collect::<Vec<_>>()
        };
        let stuck = |outer| Stuck {
            outer,
            inner: 3,
            inode: 7,
        };
        assert_eq!(below(1), [stuck(1)]);
        assert_eq!(below(2), [stuck(2)]);
        assert_eq!(below(4), []);
    }

    #[test]
    fn only_a_process_that_waits_for_one_above_it_never_goes_on() {
        // 10 is the program, which has started 100, that 110, and that 120. 130 is beside them.
        let parent = |process| match process {
            120 => Some(110),
            110 | 130 => Some(100),
            100 | 140 => Some(10),
            10 => Some(1),
            // A process cannot be its own parent, but this must end too.
            5 => Some(5),
            _ => None,
        };
        let is_nested = |outer: u32, inner: u32, program| {
            let file = "103:01:55";
            let locks = Locks {
                holders: [(file, [outer].into())].into(),
                waiting: vec![(file, inner)],
            };
            let found: Vec<Stuck> = locks.nested(program, parent).collect();
            let inode = 55;
            let expected = Stuck {
                outer,
                inner,
                inode,
            };
            assert!(found.is_empty() || found == [expected]);
            !found.is_empty()
        };
        assert!(is_nested(100, 120, 10));
        assert!(is_nested(100, 130, 10));
        // The program itself is the outer Cargo.
        assert!(is_nested(100, 120, 100));
        // Another build that takes its turn, and a build of another program.
        assert!(!is_nested(140, 120, 10));
        assert!(!is_nested(120, 100, 10));
        assert!(!is_nested(100, 120, 110));
        assert!(!is_nested(100, 120, 77));
        assert!(!is_nested(6, 5, 10));
        assert!(!is_nested(100, 99, 10));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_open_files_of_a_process_count_also_behind_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let own = std::process::id();
        let file = File::create(real.join("lock")).unwrap();
        let inode = file.metadata().unwrap().ino();
        assert!(uses(own, &link, inode) && uses(own, &real, inode));
        assert!(!uses(own, &dir.path().join("none"), inode));
        // Another file there is open, but not the one with the lock.
        let elsewhere = File::create(dir.path().join("lock")).unwrap();
        assert!(!uses(own, &real, elsewhere.metadata().unwrap().ino()));
        drop(file);
        assert!(!uses(own, &real, inode));
        let shell = std::os::unix::process::parent_id();
        assert_eq!(parent(own), Some(shell));
        assert_eq!(parent(u32::MAX), None);
    }

    /// `flock` holds a lock and runs a program that waits for the same one, as Cargo does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_wait_is_found_only_in_the_directory_of_cargo() {
        use nix::{
            sys::signal::{killpg, Signal},
            unistd::Pid,
        };
        use std::{os::unix::process::CommandExt as _, process::Command, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let (builds, other) = (dir.path().join("builds"), dir.path().join("other"));
        fs::create_dir(&builds).unwrap();
        fs::create_dir(&other).unwrap();
        // The one that waits also has a file in `other` open, which has nothing to do with it.
        let script = "flock \"$1\" sh -c 'flock -w 20 \"$1\" true 8>\"$2\"; true' sh \"$@\"; true";
        let mut program = Command::new("sh");
        let program = program.args(["-c", script, "sh"]);
        let program = program.arg(builds.join("lock")).arg(other.join("lock"));
        let mut program = program.process_group(0).spawn().unwrap();
        let mut elsewhere = Watch::new(other, program.id());
        let mut watch = Watch::new(builds, program.id());
        let mut stranger = Watch::new(watch.builds.clone(), u32::MAX);
        let told = (0..200).find_map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            watch.look()
        });
        let others = [(); 2].map(|()| (elsewhere.look(), stranger.look()));
        killpg(
            Pid::from_raw(program.id().try_into().unwrap()),
            Signal::SIGKILL,
        )
        .unwrap();
        program.wait().unwrap();
        assert!(told.unwrap().contains("a build waits for ever"));
        assert_eq!(others, [(None, None), (None, None)]);
    }

    #[test]
    fn a_wait_is_told_once_and_only_if_it_lasts() {
        let mut watch = Watch::new("/x".into(), 10);
        let one = Stuck {
            outer: 100,
            inner: 120,
            inode: 55,
        };
        let other = Stuck { inner: 121, ..one };
        assert_eq!(watch.confirm(None), None);
        assert_eq!(watch.confirm(None), None);
        assert_eq!(watch.confirm(Some(one)), None);
        assert_eq!(watch.confirm(Some(other)), None);
        assert_eq!(watch.confirm(None), None);
        assert_eq!(watch.confirm(Some(other)), None);
        let told = watch.confirm(Some(other)).unwrap();
        assert!(told.contains("(process 100)") && told.contains("(process 121)"));
        assert!(told.contains("env -u CARGO_BUILD_BUILD_DIR"));
        assert_eq!(watch.look(), None);
        assert!(watch.is_told);
    }
}

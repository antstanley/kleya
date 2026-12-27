//! What the kernel's client has asked, for the output of a failed test.
//!
//! Everything goes to stderr, which the test runner keeps to itself if the test passes.
#![allow(clippy::print_stderr)]

use super::kernel::{procedure, Seen};
use space_core::attribute_files::is_attribute_name;
use space_nfs::{
    proto::{nfs_proc, NfsStat3, NFS_PROGRAM},
    xdr::XdrReader,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// Most calls and replies that are printed one by one, the last ones.
const SHOWN_MAX: usize = 400;
/// Most calls for files with attributes that are printed one by one because they failed.
const FAILED_MAX: usize = 100;

/// The result of a call that was denied, or that has none.
pub const NO_STATUS: &str = "no status";

/// What passed one [`super::kernel::Tap`].
pub struct Log {
    pub started: Instant,
    seen: Mutex<Vec<(Duration, Seen)>>,
    /// The name under which the client last got to know each inode.
    names: Mutex<HashMap<u64, String>>,
}

/// The logs of all taps of this process.
static LOGS: Mutex<Vec<Arc<Log>>> = Mutex::new(Vec::new());

/// What a call is about: the inode in its first handle, and the names in its arguments.
#[derive(Clone, PartialEq, Eq)]
pub struct Target {
    pub ino: u64,
    pub names: Vec<String>,
}

impl Target {
    /// Read the target from the arguments of an NFS call.
    pub fn of(proc_num: u32, mut args: XdrReader<'_>) -> Option<Self> {
        let ino = read_ino(&mut args)?;
        let mut names = Vec::new();
        let mut name = |args: &mut XdrReader<'_>| {
            let read = args.read_opaque(1024).ok();
            names.extend(read.map(|name| String::from_utf8_lossy(&name).into_owned()));
        };
        match proc_num {
            nfs_proc::LOOKUP
            | nfs_proc::CREATE
            | nfs_proc::MKDIR
            | nfs_proc::SYMLINK
            | nfs_proc::REMOVE
            | nfs_proc::RMDIR => name(&mut args),
            nfs_proc::RENAME => {
                name(&mut args);
                read_ino(&mut args)?;
                name(&mut args);
            }
            nfs_proc::LINK => {
                read_ino(&mut args)?;
                name(&mut args);
            }
            _ => {}
        }
        Some(Self { ino, names })
    }
}

/// The inode number, with which the server begins each file handle.
fn read_ino(r: &mut XdrReader<'_>) -> Option<u64> {
    let handle = r.read_opaque(64).ok()?;
    Some(u64::from_be_bytes(*handle.first_chunk()?))
}

/// The inode that a successful `LOOKUP`, `CREATE` or `MKDIR` has told. `result` begins after the
/// status.
pub fn told_ino(proc_num: u32, mut result: XdrReader<'_>) -> Option<u64> {
    match proc_num {
        nfs_proc::LOOKUP => read_ino(&mut result),
        nfs_proc::CREATE | nfs_proc::MKDIR if result.read_u32().ok()? == 1 => read_ino(&mut result),
        _ => None,
    }
}

/// The name of an NFS status, or its number.
pub fn status_name(status: u32) -> String {
    use NfsStat3 as S;
    let known = [
        S::Ok,
        S::Perm,
        S::NoEnt,
        S::Io,
        S::Acces,
        S::Exist,
        S::XDev,
        S::NotDir,
        S::IsDir,
        S::Inval,
        S::FBig,
        S::NoSpc,
        S::RoFs,
        S::NameTooLong,
        S::NotEmpty,
        S::DQuot,
        S::Stale,
        S::BadHandle,
        S::NotSync,
        S::NotSupp,
        S::Jukebox,
    ];
    let known = known.into_iter().find(|known| *known as u32 == status);
    known.map_or_else(|| status.to_string(), |known| format!("{known:?}"))
}

/// What was seen of one kind of call.
#[derive(Default)]
struct Sum {
    calls: usize,
    replies: usize,
    took: Duration,
    failures: BTreeMap<String, usize>,
}

impl Log {
    /// A log that [`show_all`] prints.
    pub fn new() -> Arc<Self> {
        let log = Arc::new(Self {
            started: Instant::now(),
            seen: Mutex::default(),
            names: Mutex::default(),
        });
        let mut logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
        logs.push(Arc::clone(&log));
        log
    }

    pub fn note(&self, seen: Seen) {
        let at = self.started.elapsed();
        self.seen.lock().unwrap().push((at, seen));
    }

    pub fn note_name(&self, ino: u64, name: &str) {
        self.names.lock().unwrap().insert(ino, name.to_owned());
    }

    pub fn timed(&self) -> Vec<(Duration, Seen)> {
        self.seen.lock().unwrap().clone()
    }

    /// The names that a call is about, as far as they are known.
    fn names_in(&self, target: Option<&Target>) -> Vec<String> {
        let Some(target) = target else {
            return Vec::new();
        };
        if !target.names.is_empty() {
            return target.names.clone();
        }
        let names = self.names.lock().unwrap();
        names.get(&target.ino).cloned().into_iter().collect()
    }

    fn is_for_attributes(&self, target: Option<&Target>) -> bool {
        let names = self.names_in(target);
        names.iter().any(|name| is_attribute_name(name))
    }

    fn sums(&self, timed: &[(Duration, Seen)]) -> BTreeMap<(String, bool), Sum> {
        let mut sums = BTreeMap::<_, Sum>::new();
        for (_, seen) in timed {
            match seen {
                Seen::Call {
                    prog,
                    proc_num,
                    target,
                    ..
                } => {
                    let is_for_attributes = self.is_for_attributes(target.as_ref());
                    let key = (procedure(*prog, *proc_num), is_for_attributes);
                    sums.entry(key).or_default().calls += 1;
                }
                Seen::Reply {
                    prog,
                    proc_num,
                    target,
                    status,
                    took,
                    ..
                } => {
                    let is_for_attributes = self.is_for_attributes(target.as_ref());
                    let key = (procedure(*prog, *proc_num), is_for_attributes);
                    let sum = sums.entry(key).or_default();
                    sum.replies += 1;
                    sum.took += *took;
                    if *prog == NFS_PROGRAM && *proc_num != nfs_proc::NULL && *status != Some(0) {
                        let status = status.map_or_else(|| NO_STATUS.to_owned(), status_name);
                        *sum.failures.entry(status).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
        sums
    }

    fn show_sums(&self, timed: &[(Duration, Seen)]) {
        eprintln!("calls of the kernel's client, those for files `._<name>` apart:");
        for ((procedure, is_for_attributes), sum) in self.sums(timed) {
            let of = if is_for_attributes { "._" } else { "" };
            let replies = u32::try_from(sum.replies.max(1)).unwrap_or(u32::MAX);
            let mean = sum.took.as_secs_f64() * 1_000.0 / f64::from(replies);
            let waiting = sum.calls.saturating_sub(sum.replies);
            eprint!(
                "  {procedure:<12} {of:<2} {:>6}, {mean:>7.2} ms each",
                sum.calls
            );
            if waiting > 0 {
                eprint!(", {waiting} WITHOUT A REPLY");
            }
            for (status, count) in sum.failures {
                eprint!(", {count} {status}");
            }
            eprintln!();
        }
    }

    /// The calls for files with attributes that failed. That a name is missing is no failure.
    fn show_failures(&self, timed: &[(Duration, Seen)]) {
        let is_failure = |seen: &Seen| match seen {
            Seen::Reply {
                proc_num,
                target,
                status,
                ..
            } => {
                let is_missing =
                    *proc_num == nfs_proc::LOOKUP && *status == Some(NfsStat3::NoEnt as u32);
                *status != Some(0) && !is_missing && self.is_for_attributes(target.as_ref())
            }
            _ => false,
        };
        let failed: Vec<_> = timed.iter().filter(|(_, seen)| is_failure(seen)).collect();
        eprintln!("calls for files `._<name>` that failed: {}", failed.len());
        for (at, seen) in failed.iter().take(FAILED_MAX) {
            self.show_one(*at, seen);
        }
    }

    fn show_one(&self, at: Duration, seen: &Seen) {
        let target = match seen {
            Seen::Call { target, .. } | Seen::Reply { target, .. } => target.as_ref(),
            _ => None,
        };
        // The names in the arguments are printed anyway.
        let is_known = target.is_some_and(|target| target.names.is_empty());
        let known = self.names_in(target.filter(|_| is_known));
        let known = known.first().map(|name| format!(" ({name})"));
        eprintln!(
            "{:>8.3} s  {seen:?}{}",
            at.as_secs_f64(),
            known.unwrap_or_default()
        );
    }

    fn show(&self) {
        let timed = self.timed();
        self.show_sums(&timed);
        self.show_failures(&timed);
        let left_out = timed.len().saturating_sub(SHOWN_MAX);
        let now = self.started.elapsed().as_secs_f64();
        eprintln!("the last of them until now, {now:.3} s, without {left_out} earlier events:");
        for (at, seen) in &timed[left_out..] {
            self.show_one(*at, seen);
        }
    }
}

/// Print what the taps of this process have seen. If its tests run at the same time as threads,
/// that includes the taps of the others.
pub fn show_all() {
    let logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for (index, log) in logs.iter().enumerate() {
        eprintln!("--- mount {} of {}", index + 1, logs.len());
        log.show();
    }
}

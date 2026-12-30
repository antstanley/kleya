//! Control groups that keep a lack of memory inside one session (Linux with cgroup v2).
//!
//! systemd delegates the group of `kleya-noded.service` to the daemon. A group with processes of
//! its own cannot divide memory among its children, so the daemon moves itself into `daemon`
//! below it. Each session then gets `session-<op-ID>` beside that, with a limit of its own.

use kleya_core::limits::SESSION_MEMORY_PERCENT;
use node_core::{MemoryShortage, ShortageScope};
use std::{
    fs, io,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// Where Linux systems mount cgroup v2.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const DAEMON_GROUP: &str = "daemon";
const SESSION_PREFIX: &str = "session-";
const PROCS_FILE: &str = "cgroup.procs";
const LIMIT_FILE: &str = "memory.max";
/// Says whether a process runs in a group or below it.
const STATE_FILE: &str = "cgroup.events";
const STATE_EMPTY: &str = "populated 0";
/// Ends every process in a group and below it. Linux has it since 5.14.
const KILL_FILE: &str = "cgroup.kill";
/// Time in which the kernel removes the processes of a group that was ended.
pub const SESSION_END_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Counters of a group without those of the groups below it. Linux has them since 5.2.
const EVENTS_FILE: &str = "memory.events.local";
/// The same with those of the groups below it, also of ones that are gone.
const TREE_EVENTS_FILE: &str = "memory.events";
/// Marks with which systemd says that it has delegated a group.
const DELEGATION_MARKS: [&str; 2] = ["user.delegate", "trusted.delegate"];

/// What a refusal says if nobody has given the daemon a group.
const NOT_DELEGATED: &str = "kleya-noded has no control group of its own";

/// The control group that was delegated to this daemon.
#[derive(Debug)]
pub struct Groups {
    own: PathBuf,
    root: PathBuf,
    machine_bytes: u64,
    /// Groups of sessions that have ended, in which programs still ran.
    left: Mutex<Vec<PathBuf>>,
}

impl Groups {
    /// Move this daemon into a group of its own and prepare the one above it for sessions.
    ///
    /// # Errors
    ///
    /// Returns the reason if this host or service does not allow it. Nothing is changed then.
    pub fn prepare() -> Result<Arc<Self>, String> {
        if !cfg!(target_os = "linux") {
            return Err("only Linux has control groups".into());
        }
        let read = |path: &str| {
            fs::read_to_string(path).map_err(|e| format!("{path} cannot be read ({})", e.kind()))
        };
        let machine_bytes =
            machine_memory(&read("/proc/meminfo")?).ok_or("the size of the memory is not known")?;
        let root = Path::new(CGROUP_ROOT);
        let own = root.join(own_group(&read("/proc/self/cgroup")?)?);
        if !is_delegated(&own) {
            return Err(NOT_DELEGATED.into());
        }
        let controllers = fs::read_to_string(own.join("cgroup.controllers"));
        if !controllers.is_ok_and(|names| has_memory(&names)) {
            return Err("the control group of kleya-noded cannot limit memory".into());
        }
        take_over(&own)?;
        let groups = Self::new(own, root.to_owned(), machine_bytes);
        groups.adopt_left();
        Ok(Arc::new(groups))
    }

    pub(crate) fn new(own: PathBuf, root: PathBuf, machine_bytes: u64) -> Self {
        assert!(own.starts_with(&root), "a group is below the mountpoint");
        Self {
            own,
            root,
            machine_bytes,
            left: Mutex::default(),
        }
    }

    /// Find the groups of sessions of an earlier daemon in the same group. systemd leaves none.
    fn adopt_left(&self) {
        let Ok(entries) = fs::read_dir(&self.own) else {
            return;
        };
        let of_session = |entry: &fs::DirEntry| {
            let name = entry.file_name();
            name.to_str().is_some_and(|n| n.starts_with(SESSION_PREFIX))
        };
        let found = entries.flatten().filter(of_session).map(|e| e.path());
        let mut left = self.left();
        left.extend(found);
        remove_empty(&mut left);
    }

    fn left(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.left.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The groups that limit a session from above, the nearest first.
    fn above(&self) -> impl Iterator<Item = &Path> {
        self.own
            .ancestors()
            .take_while(|group| group.starts_with(&self.root))
    }

    /// What a session may use without a setting, in bytes. A limit above it can change at any
    /// time, so this is computed for each session.
    #[must_use]
    pub fn usual_limit(&self) -> u64 {
        let limits = self.above().filter_map(limit_of);
        let tightest = limits.fold(self.machine_bytes, u64::min);
        let usual = percent_of(tightest, SESSION_MEMORY_PERCENT);
        debug_assert!(usual <= tightest);
        usual
    }

    /// How often each group above the sessions has reached its limit and found nothing to give up.
    fn shortages_above(&self) -> Vec<u64> {
        let counts = self
            .above()
            .map(|group| Events::of(group, EVENTS_FILE).shortages);
        counts.collect()
    }

    /// Make the group of the session `id`, which may use `limit` bytes of memory.
    ///
    /// # Errors
    ///
    /// Returns the error of the file system, which is `AlreadyExists` if another session has this
    /// `id`. No group is left by this call then.
    pub fn begin(self: &Arc<Self>, id: &str, limit: u64) -> io::Result<SessionGroup> {
        if !node_core::is_lower_hex_64(id) || limit == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        remove_empty(&mut self.left());
        let path = self.own.join(format!("{SESSION_PREFIX}{id}"));
        // Read first, so that no shortage is missed.
        let shortages_before = self.shortages_above();
        fs::create_dir(&path)?;
        // From here on, dropping it removes the group.
        let group = SessionGroup {
            groups: Arc::clone(self),
            path,
            shortages_before,
        };
        put(&group.path.join(LIMIT_FILE), &limit.to_string())?;
        Ok(group)
    }
}

/// The group of one session, which is removed when the session ends.
///
/// Programs that go on keep it, and with it their limit. It is then removed when another session
/// begins or ends after them.
#[derive(Debug)]
pub struct SessionGroup {
    groups: Arc<Groups>,
    path: PathBuf,
    /// What [`Groups::shortages_above`] was when the session began.
    shortages_before: Vec<u64>,
}

impl SessionGroup {
    /// The directory of the group.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// End every process of the session, also those that have left its process group.
    pub fn kill(&self) {
        if let Err(error) = put(&self.path.join(KILL_FILE), "1") {
            tracing::warn!(%error, "the processes of a session were not ended");
        }
    }

    /// Whether no process of the session runs any more.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        is_empty(&self.path)
    }

    /// The processes of this session that the kernel has ended for lack of memory, if any.
    ///
    /// A group counts a shortage where the limit is that was reached, and an ended process where
    /// that ran. If the session had none of its own, one above it did, or the machine. Groups that
    /// the programs have made below that of the session, and limits that they set there, belong
    /// to it. Such a limit is not named.
    #[must_use]
    pub fn shortage(&self) -> Option<MemoryShortage> {
        let events = Events::of(&self.path, TREE_EVENTS_FILE);
        if events.ended == 0 {
            return None;
        }
        let (scope, limit_bytes) = if events.shortages > 0 {
            let own = Events::of(&self.path, EVENTS_FILE).shortages > 0;
            let limit = own.then(|| limit_of(&self.path)).flatten();
            (ShortageScope::Session, limit)
        } else {
            let now = self.groups.shortages_above();
            let grown = now
                .iter()
                .zip(&self.shortages_before)
                .position(|(now, before)| now > before);
            match grown.and_then(|at| self.groups.above().nth(at)) {
                Some(group) => (ShortageScope::Node, limit_of(group)),
                None => (ShortageScope::Machine, None),
            }
        };
        let shortage = MemoryShortage {
            ended: u32::try_from(events.ended).unwrap_or(u32::MAX),
            scope,
            limit_bytes: limit_bytes.filter(|bytes| *bytes > 0),
        };
        debug_assert!(shortage.validate().is_ok());
        Some(shortage)
    }
}

impl Drop for SessionGroup {
    fn drop(&mut self) {
        let mut left = self.groups.left();
        left.push(std::mem::take(&mut self.path));
        remove_empty(&mut left);
    }
}

/// Counters of one group, with or without those below it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Events {
    /// How often its own limit was reached and nothing could be given up.
    shortages: u64,
    /// How many of its processes the kernel has ended, whichever limit was the reason.
    ended: u64,
}

impl Events {
    /// What `file` of `group` says. The topmost group has no such file, and no limit.
    fn of(group: &Path, file: &str) -> Self {
        let text = fs::read_to_string(group.join(file)).inspect_err(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, "losses for lack of memory cannot be read");
            }
        });
        text.map_or_default(|text| Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let count = |name: &str| {
            let mut pairs = text.lines().filter_map(|line| line.split_once(' '));
            let found = pairs.find(|(key, _)| *key == name);
            found
                .and_then(|(_, n)| n.trim_end().parse().ok())
                .unwrap_or(0)
        };
        Self {
            shortages: count("oom"),
            ended: count("oom_kill"),
        }
    }
}

/// Move this process into `group`.
///
/// # Errors
///
/// Returns the error of the kernel, for example if the group is gone.
pub fn enter(group: &Path) -> io::Result<()> {
    // The kernel takes 0 for the process that writes.
    put(&group.join(PROCS_FILE), "0")
}

/// Write to a file of the kernel, which must exist.
pub(crate) fn put(file: &Path, value: &str) -> io::Result<()> {
    use io::Write as _;
    // One call, because the kernel takes each as a value of its own.
    let mut file = fs::OpenOptions::new().write(true).open(file)?;
    file.write_all(value.as_bytes())
}

/// Remove each group in which no program runs any more, and keep the others.
fn remove_empty(left: &mut Vec<PathBuf>) {
    left.retain(|group| match remove_group(group) {
        Ok(()) => false,
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    });
}

/// Remove `group`, with the groups that its programs have made below it once all have ended.
fn remove_group(group: &Path) -> io::Result<()> {
    let removed = fs::remove_dir(group);
    if removed.is_ok() || !is_empty(group) {
        return removed;
    }
    for below in groups_below(group).iter().rev() {
        fs::remove_dir(below)?;
    }
    fs::remove_dir(group)
}

/// Whether the kernel says that no process runs in `group` or below it.
fn is_empty(group: &Path) -> bool {
    let state = fs::read_to_string(group.join(STATE_FILE));
    state.is_ok_and(|text| text.lines().any(|line| line == STATE_EMPTY))
}

/// All groups below `group`, each after the one that it is in.
fn groups_below(group: &Path) -> Vec<PathBuf> {
    let inside = |group: &Path| {
        let entries = fs::read_dir(group).into_iter().flatten().flatten();
        let groups = entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        groups.map(|entry| entry.path()).collect::<Vec<_>>()
    };
    let mut found = inside(group);
    let mut next = 0;
    while let Some(group) = found.get(next) {
        let more = inside(group);
        found.extend(more);
        next += 1;
    }
    debug_assert!(found.iter().all(|below| below.starts_with(group)));
    found
}

/// Path of the own group below the mountpoint, from the text of `/proc/self/cgroup`.
fn own_group(text: &str) -> Result<PathBuf, String> {
    let path = text.lines().find_map(|line| line.strip_prefix("0::/"));
    let path = path.ok_or("this system does not use cgroup v2")?;
    let path = Path::new(path);
    // A process outside of its cgroup namespace has a path that begins with `..`.
    let inside = path.components().all(|c| matches!(c, Component::Normal(_)));
    inside
        .then(|| path.to_owned())
        .ok_or_else(|| NOT_DELEGATED.into())
}

/// Whether the memory controller is in the text of `cgroup.controllers`.
fn has_memory(controllers: &str) -> bool {
    controllers.split_whitespace().any(|name| name == "memory")
}

/// Memory of the machine in bytes, from the text of `/proc/meminfo`.
fn machine_memory(text: &str) -> Option<u64> {
    let total = text.lines().find_map(|line| line.strip_prefix("MemTotal:"));
    let kib = total?.trim().strip_suffix("kB")?.trim_end();
    let bytes = kib.parse::<u64>().ok()?.checked_mul(1024)?;
    (bytes > 0).then_some(bytes)
}

/// Whether this daemon may divide `group`.
///
/// Write access alone does not say so: root can write everywhere, and a user owns all groups of
/// the own service manager. systemd would undo the change there some time later, and the limits
/// would be gone. Its mark says that it does not. Before systemd 251 only root can read the mark,
/// but then a group that belongs to this user below one of somebody else shows the same.
fn is_delegated(group: &Path) -> bool {
    let marked = DELEGATION_MARKS.iter().any(|mark| {
        let mut value = [0_u8; 8];
        let read = rustix::fs::getxattr(group, *mark, &mut value);
        read.is_ok_and(|length| value[..length] == *b"1")
    });
    let owner = |path: &Path| fs::metadata(path).ok().map(|meta| meta.uid());
    let user = rustix::process::geteuid();
    let given = !user.is_root()
        && owner(group) == Some(user.as_raw())
        && group.parent().and_then(owner) != Some(user.as_raw());
    marked || given
}

/// Move this process below `own`, and let `own` divide its memory.
fn take_over(own: &Path) -> Result<(), String> {
    let daemon = own.join(DAEMON_GROUP);
    match fs::create_dir(&daemon) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(format!("no control group can be made ({})", e.kind()));
        }
        _ => {}
    }
    let divided = enter(&daemon).and_then(|()| {
        put(&own.join("cgroup.subtree_control"), "+memory")?;
        fs::metadata(daemon.join(EVENTS_FILE)).map(drop)
    });
    divided.map_err(|e| {
        // Fails if this process did not get there. Then it is where it was.
        let _ = put(&own.join("cgroup.subtree_control"), "-memory");
        let _ = enter(own);
        let _ = fs::remove_dir(&daemon);
        match e.kind() {
            io::ErrorKind::ResourceBusy => {
                "other processes are in the control group of kleya-noded".into()
            }
            kind => format!("the control group of kleya-noded cannot be divided ({kind})"),
        }
    })
}

/// The `memory.max` of `group` in bytes, or `None` if it has none.
fn limit_of(group: &Path) -> Option<u64> {
    let text = fs::read_to_string(group.join(LIMIT_FILE)).ok()?;
    text.trim_end().parse().ok()
}

/// `percent` of `bytes`, rounded down.
fn percent_of(bytes: u64, percent: u64) -> u64 {
    assert!(percent <= 100);
    // Below 100 for each term, so nothing overflows.
    bytes / 100 * percent + bytes % 100 * percent / 100
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// A tree like that of a launched Node: a slice, the service in it, and what they are limited
    /// to. The files of the kernel are ordinary ones here.
    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new(slice: &str, service: &str) -> io::Result<Self> {
            let tree = Self(tempfile::tempdir()?);
            fs::create_dir_all(tree.service())?;
            fs::write(tree.slice().join(LIMIT_FILE), slice)?;
            fs::write(tree.service().join(LIMIT_FILE), service)?;
            Ok(tree)
        }

        fn slice(&self) -> PathBuf {
            self.0.path().join("kleya.slice")
        }

        fn service(&self) -> PathBuf {
            self.slice().join("kleya-noded.service")
        }

        fn groups(&self, machine_bytes: u64) -> Arc<Groups> {
            let root = self.0.path().to_owned();
            Arc::new(Groups::new(self.service(), root, machine_bytes))
        }
    }

    #[test]
    fn the_usual_limit_is_a_part_of_the_tightest_one() -> io::Result<()> {
        for (slice, service, machine, usual) in [
            // The numbers are whole pages, but 80 % of them need not be.
            ("max\n", "max\n", 10 * 4096, 8 * 4096),
            ("max\n", "max\n", 4096, 3276),
            ("40960\n", "max\n", GIB, 32_768),
            ("max\n", "40960\n", GIB, 32_768),
            ("81920\n", "40960\n", GIB, 32_768),
            ("40960\n", "81920\n", GIB, 32_768),
            // A limit above the memory of the machine is none.
            ("9223372036854771712\n", "max\n", 40_960, 32_768),
        ] {
            let tree = Tree::new(slice, service)?;
            let found = tree.groups(machine).usual_limit();
            assert_eq!(found, usual, "{slice} {service} {machine}");
        }
        Ok(())
    }

    #[test]
    fn a_part_of_any_number_of_bytes_does_not_overflow() {
        assert_eq!(percent_of(0, 80), 0);
        assert_eq!(percent_of(1, 80), 0);
        assert_eq!(percent_of(199, 80), 159);
        assert_eq!(percent_of(u64::MAX, 100), u64::MAX);
        assert_eq!(percent_of(u64::MAX, 0), 0);
    }

    #[test]
    fn only_cgroup_v2_has_a_group() {
        let v2 = "0::/kleya.slice/kleya-noded.service\n";
        let found = own_group(v2);
        assert_eq!(
            found.as_deref(),
            Ok(Path::new("kleya.slice/kleya-noded.service"))
        );
        // In a cgroup namespace, the own group is the root.
        assert_eq!(own_group("0::/\n").as_deref(), Ok(Path::new("")));

        let v1 = "12:memory:/system.slice/kleya-noded.service\n1:name=systemd:/x\n";
        for text in [v1, "", "0:"] {
            assert!(own_group(text).is_err_and(|reason| reason.contains("cgroup v2")));
        }
        let outside = own_group("0::/../other.service\n");
        assert_eq!(outside, Err(NOT_DELEGATED.to_owned()));
    }

    #[test]
    fn the_memory_of_the_machine_is_read() {
        let text = "MemTotal:       32310280 kB\nMemFree:          262144 kB\n";
        assert_eq!(machine_memory(text), Some(32_310_280 * 1024));
        for text in [
            "",
            "MemFree: 1 kB\n",
            "MemTotal: 0 kB\n",
            "MemTotal: x kB\n",
            "MemTotal: 12\n",
            "MemTotal: 18446744073709551615 kB\n",
        ] {
            assert_eq!(machine_memory(text), None, "{text}");
        }
    }

    #[test]
    fn a_directory_that_nobody_delegated_is_refused() -> io::Result<()> {
        // It belongs to this user, but so does the one above it.
        let tree = Tree::new("max", "max")?;
        assert!(!is_delegated(&tree.service()));
        assert!(!is_delegated(&tree.0.path().join("missing")));
        assert!(!is_delegated(Path::new("/")));
        Ok(())
    }

    #[test]
    fn a_directory_of_this_user_below_one_of_another_is_delegated() -> io::Result<()> {
        // `/tmp` belongs to root.
        let given = tempfile::tempdir_in("/tmp")?;
        let is_root = rustix::process::geteuid().is_root();
        assert_eq!(is_delegated(given.path()), !is_root);
        Ok(())
    }

    #[test]
    #[allow(clippy::print_stderr)] // Says that a test did not run.
    fn the_mark_of_systemd_says_that_a_group_is_delegated() -> io::Result<()> {
        let tree = Tree::new("max", "max")?;
        let flags = rustix::fs::XattrFlags::empty();
        for (value, delegated) in [(&b"1"[..], true), (b"0", false), (b"11", false)] {
            let set = rustix::fs::setxattr(tree.service(), DELEGATION_MARKS[0], value, flags);
            if let Err(error) = set {
                eprintln!("skipping: the temporary directory has no such marks: {error}");
                return Ok(());
            }
            assert_eq!(is_delegated(&tree.service()), delegated, "{value:?}");
        }
        Ok(())
    }

    #[test]
    fn only_a_group_with_the_memory_controller_can_limit_memory() {
        assert!(has_memory("cpu io memory pids\n") && has_memory("memory\n"));
        assert!(!has_memory("cpu io pids\n") && !has_memory("memory_x\n") && !has_memory(""));
    }

    #[test]
    fn a_daemon_that_cannot_divide_its_group_leaves_no_trace() -> io::Result<()> {
        let tree = Tree::new("max", "max")?;
        // The files that the kernel would have made are missing.
        let refused = take_over(&tree.service());
        assert!(refused.is_err_and(|reason| reason.contains("cannot be divided")));
        assert!(!tree.service().join(DAEMON_GROUP).exists());
        // An earlier daemon can have left its group.
        fs::create_dir(tree.service().join(DAEMON_GROUP))?;
        let refused = take_over(&tree.service());
        assert!(refused.is_err_and(|reason| reason.contains("cannot be divided")));
        let refused = take_over(&tree.service().join("missing"));
        assert!(refused.is_err_and(|reason| reason.contains("no control group can be made")));
        Ok(())
    }

    #[test]
    fn a_group_that_cannot_be_limited_is_removed() -> io::Result<()> {
        let tree = Tree::new("max", "max")?;
        let groups = tree.groups(GIB);
        // There is no `memory.max` to write to, as without the controller.
        assert!(groups.begin(&"a".repeat(64), GIB).is_err());
        for (id, limit) in [("../outside", GIB), (&"a".repeat(64), 0)] {
            let refused = groups.begin(id, limit).map(drop);
            assert!(refused.is_err_and(|e| e.kind() == io::ErrorKind::InvalidInput));
        }
        assert_eq!(fs::read_dir(tree.service())?.count(), 1);
        assert!(groups.left().is_empty());
        Ok(())
    }

    #[test]
    fn groups_are_listed_after_those_that_they_are_in() -> io::Result<()> {
        let tree = tempfile::tempdir()?;
        let path = |name: &str| tree.path().join(name);
        fs::create_dir_all(path("a/b/c"))?;
        fs::create_dir(path("d"))?;
        fs::write(path("a/cgroup.procs"), "")?;
        std::os::unix::fs::symlink("/", path("link"))?;
        let found = groups_below(tree.path());
        assert_eq!(found.len(), 4, "{found:?}");
        let at = |name: &str| found.iter().position(|group| *group == path(name));
        assert!(at("a").is_some() && at("a") < at("a/b") && at("a/b") < at("a/b/c"));
        assert!(at("d").is_some());
        assert_eq!(groups_below(&path("missing")), Vec::<PathBuf>::new());
        Ok(())
    }

    #[test]
    fn only_the_kernel_says_that_a_group_is_empty() -> io::Result<()> {
        let group = tempfile::tempdir()?;
        assert!(!is_empty(group.path()));
        for (text, empty) in [
            ("populated 0\nfrozen 0\n", true),
            ("populated 1\nfrozen 0\n", false),
            ("frozen 0\n", false),
        ] {
            fs::write(group.path().join(STATE_FILE), text)?;
            assert_eq!(is_empty(group.path()), empty, "{text}");
        }
        Ok(())
    }

    #[test]
    fn a_group_with_programs_is_removed_later() -> io::Result<()> {
        let tree = Tree::new("max", "max")?;
        let earlier = tree.service().join("session-earlier");
        fs::create_dir(&earlier)?;
        fs::create_dir(tree.service().join(DAEMON_GROUP))?;
        // A directory with something in it stands for a group with a program.
        fs::write(earlier.join("program"), "")?;
        let groups = tree.groups(GIB);
        groups.adopt_left();
        assert_eq!(groups.left().as_slice(), std::slice::from_ref(&earlier));

        fs::remove_file(earlier.join("program"))?;
        let path = tree.service().join("session-b");
        fs::create_dir(&path)?;
        let session = SessionGroup {
            groups: Arc::clone(&groups),
            path: path.clone(),
            shortages_before: groups.shortages_above(),
        };
        assert_eq!(session.path(), path);
        assert_eq!(session.shortage(), None);
        drop(session);
        assert!(!earlier.exists() && !path.exists());
        assert!(groups.left().is_empty());
        assert!(tree.service().join(DAEMON_GROUP).exists());
        Ok(())
    }

    #[test]
    fn counters_are_found_by_their_whole_name() {
        let text = "low 0\nhigh 0\nmax 25\noom 3\noom_kill 2\noom_group_kill 7\n";
        let (shortages, ended) = (3, 2);
        assert_eq!(Events::parse(text), Events { shortages, ended });
        for text in ["", "oom_kill x\n", "oom_group_kill 7\n", "oom\n"] {
            assert_eq!(Events::parse(text), Events::default(), "{text}");
        }
    }

    #[test]
    fn the_scope_is_that_of_the_limit_that_was_reached() -> io::Result<()> {
        let tree = Tree::new("85\n", "max\n")?;
        let events = |group: &Path, shortages: u32, ended: u32| {
            let text = format!("max 9\noom {shortages}\noom_kill {ended}\n");
            fs::write(group.join(EVENTS_FILE), &text)?;
            fs::write(group.join(TREE_EVENTS_FILE), text)
        };
        // An earlier session has reached the common limit.
        events(&tree.slice(), 4, 0)?;
        let groups = tree.groups(GIB);
        let path = tree.service().join("session-a");
        fs::create_dir(&path)?;
        fs::write(path.join(LIMIT_FILE), "68\n")?;
        let session = SessionGroup {
            groups: Arc::clone(&groups),
            path: path.clone(),
            shortages_before: groups.shortages_above(),
        };
        let shortage = |ended, scope, limit_bytes| {
            let shortage = MemoryShortage {
                ended,
                scope,
                limit_bytes,
            };
            Some(shortage)
        };
        assert_eq!(session.shortage(), None);
        events(&path, 0, 1)?;
        let machine = shortage(1, ShortageScope::Machine, None);
        assert_eq!(session.shortage(), machine);
        events(&tree.slice(), 5, 0)?;
        let node = shortage(1, ShortageScope::Node, Some(85));
        assert_eq!(session.shortage(), node);
        events(&path, 1, 3)?;
        let own = shortage(3, ShortageScope::Session, Some(68));
        assert_eq!(session.shortage(), own);
        // A program can write the limit of its own session. Zero is not one to tell.
        fs::write(path.join(LIMIT_FILE), "0\n")?;
        let own = shortage(3, ShortageScope::Session, None);
        assert_eq!(session.shortage(), own);
        // A group that a program made has reached a limit of its own.
        fs::write(path.join(EVENTS_FILE), "oom 0\noom_kill 0\n")?;
        let below = shortage(3, ShortageScope::Session, None);
        assert_eq!(session.shortage(), below);
        // The limit was reached, but nothing was lost.
        events(&path, 1, 0)?;
        assert_eq!(session.shortage(), None);
        Ok(())
    }
}

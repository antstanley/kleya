//! How a host is: how full its volumes and its memory are, and how busy it is.
//!
//! `kleya status` measures its own host with this, and `kleya-noded` its Node. What cannot be read
//! is absent, never `0`.

use kleya_core::limits::STATUS_MEMORY_FREE_PERCENT_MIN;
use kleya_core::volume::{is_below_percent, VolumeSpace};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

/// Volumes that are measured: those of the home directory and `/tmp`.
pub const HEALTH_VOLUMES_MAX: usize = 2;
/// Most threads that Linux can have (`PID_MAX_LIMIT`), and more than macOS allows. So no load and
/// no number of programs is larger.
pub const HEALTH_THREADS_MAX: u32 = 4_194_304;
/// Most that is read of one file of the kernel (64 KiB).
const KERNEL_FILE_BYTES_MAX: u64 = 64 * 1024;
/// Control groups between that of this process and the root that are looked at.
const GROUP_DEPTH_MAX: usize = 64;

/// What limits the memory of the programs that are meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryScope {
    /// The machine has no more.
    Machine,
    /// A control group may not use more.
    Group,
}

/// How much memory there is, and how much of it is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryUse {
    /// Where the limit is from.
    pub scope: MemoryScope,
    /// What can be used in all.
    pub limit_bytes: u64,
    /// What is used and is not given up when memory runs short.
    pub used_bytes: u64,
}

impl MemoryUse {
    const fn free_bytes(&self) -> u64 {
        self.limit_bytes.saturating_sub(self.used_bytes)
    }

    /// Whether these can be the values of a host. A group can use more than its limit for a
    /// moment, for example after somebody has lowered that, and a machine cannot.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.limit_bytes > 0
            && match self.scope {
                MemoryScope::Machine => self.used_bytes <= self.limit_bytes,
                MemoryScope::Group => true,
            }
    }

    /// Whether so little is free that the kernel may soon end programs.
    #[must_use]
    pub fn is_nearly_full(&self) -> bool {
        let percent = STATUS_MEMORY_FREE_PERCENT_MIN;
        is_below_percent(self.free_bytes(), self.limit_bytes, percent)
    }

    /// Whether a smaller share is free here than in `other`.
    fn is_tighter_than(&self, other: &Self) -> bool {
        u128::from(self.free_bytes()) * u128::from(other.limit_bytes)
            < u128::from(other.free_bytes()) * u128::from(self.limit_bytes)
    }
}

/// Whether a Node accepts work, as it answers `Check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    /// Whether it does.
    pub ready: bool,
    /// Why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// State of a host. An absent value is not known.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHealth {
    /// Volumes with the home directory and `/tmp`. One volume is listed once. There are none if
    /// they could not be measured.
    pub volumes: Vec<VolumeSpace>,
    /// Memory, by the limit that is reached first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryUse>,
    /// Processors that programs can use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processors: Option<u32>,
    /// Programs that ran or waited to run, on average over one minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    /// Whether the Node accepts work. Like all that follows, only `kleya-noded` says this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<Readiness>,
    /// Programs that `kleya node exec`, `kleya node harness` and `kleya connect` have started and
    /// that still run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<u64>,
    /// When the credentials for the MCP servers of its Library end, in Unix seconds, or when they
    /// have ended. Absent if the Node has got none, or if they were taken back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_credentials_expire_at: Option<u64>,
    /// Clock of the Node at the time of this answer, in Unix seconds. That of the host that asks
    /// can differ, and the Node ends its credentials by its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<u64>,
}

impl NodeHealth {
    /// Drop the values that no host can have, which another host may have sent. They are not
    /// known then.
    #[must_use]
    pub fn without_impossible(mut self) -> Self {
        let volumes = &self.volumes;
        if volumes.len() > HEALTH_VOLUMES_MAX || !volumes.iter().all(VolumeSpace::is_valid) {
            self.volumes.clear();
        }
        self.memory = self.memory.filter(MemoryUse::is_valid);
        self.processors = self.processors.filter(|count| *count > 0);
        self.load = self.load.filter(|load| is_load(*load));
        let sessions_max = u64::from(HEALTH_THREADS_MAX);
        self.sessions = self.sessions.filter(|count| *count <= sessions_max);
        debug_assert!(self.volumes.len() <= HEALTH_VOLUMES_MAX);
        self
    }
}

/// Measure everything but the volumes, which can make the caller wait.
#[must_use]
pub fn measure_system() -> NodeHealth {
    let processors = std::thread::available_parallelism().ok();
    NodeHealth {
        volumes: Vec::new(),
        memory: system::memory(),
        processors: processors.and_then(|count| u32::try_from(count.get()).ok()),
        load: system::load().filter(|load| is_load(*load)),
        ..NodeHealth::default()
    }
}

fn is_load(load: f64) -> bool {
    (0.0..=f64::from(HEALTH_THREADS_MAX)).contains(&load)
}

/// Measure the volumes with `paths`, one after another. This waits for as long as a volume does
/// not answer, so it belongs on a thread of its own.
///
/// # Errors
/// If a path cannot be measured. Then nothing is said of the others either.
#[allow(clippy::missing_panics_doc)] // The assertion is on what this function itself has done.
pub fn measure_volumes(paths: &[PathBuf]) -> io::Result<Vec<VolumeSpace>> {
    let mut volumes: Vec<VolumeSpace> = Vec::with_capacity(paths.len());
    for path in paths {
        let device = fs::metadata(path)?.dev();
        if volumes.iter().any(|volume| volume.device == device) {
            continue;
        }
        let stat = rustix::fs::statvfs(path)?;
        let bytes = |blocks: u64| blocks.checked_mul(stat.f_frsize);
        let volume =
            bytes(stat.f_blocks)
                .zip(bytes(stat.f_bavail))
                .map(|(total_bytes, free_bytes)| VolumeSpace {
                    path: path.display().to_string(),
                    device,
                    total_bytes,
                    free_bytes,
                });
        let volume = volume.filter(VolumeSpace::is_valid);
        let unusable = || io::Error::other(format!("no usable size of {}", path.display()));
        volumes.push(volume.ok_or_else(unusable)?);
    }
    assert!(volumes.len() <= paths.len());
    Ok(volumes)
}

/// What the kernel of Linux says, read below a root that a test can replace.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // The tests run on every system.
mod linux {
    use super::{
        fs, io, MemoryScope, MemoryUse, Path, PathBuf, GROUP_DEPTH_MAX, KERNEL_FILE_BYTES_MAX,
    };
    use std::io::Read as _;

    /// Memory of a control group that the kernel gives up before it ends a program.
    const RECLAIMABLE: [&str; 3] = ["active_file", "inactive_file", "slab_reclaimable"];

    /// The memory below `root`, by the limit that is reached first. `None` if a limit applies of
    /// which the use cannot be read.
    pub(super) fn memory(root: &Path) -> Option<MemoryUse> {
        let mut tightest = machine_memory(&read(&root.join("proc/meminfo")).ok()?)?;
        let machine_bytes = tightest.limit_bytes;
        for group in groups(root) {
            let limit = match read(&group.join("memory.max")) {
                // The root has no limit, and version 1 of control groups has no such file.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                limit => limit.ok()?,
            };
            if limit.trim() == "max" {
                continue;
            }
            let limit: u64 = limit.trim().parse().ok()?;
            // The machine is full before such a group is.
            if limit >= machine_bytes {
                continue;
            }
            let current = read(&group.join("memory.current")).ok()?;
            let stat = read(&group.join("memory.stat")).ok()?;
            let used = group_memory(limit, &current, &stat)?;
            if used.is_tighter_than(&tightest) {
                tightest = used;
            }
        }
        assert!(tightest.limit_bytes <= machine_bytes);
        Some(tightest)
    }

    /// The first number of `/proc/loadavg`.
    pub(super) fn load(root: &Path) -> Option<f64> {
        let averages = read(&root.join("proc/loadavg")).ok()?;
        averages.split_whitespace().next()?.parse().ok()
    }

    fn machine_memory(meminfo: &str) -> Option<MemoryUse> {
        let bytes = |name: &str| {
            let mut lines = meminfo.lines();
            let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
            let kibibytes: u64 = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
            kibibytes.checked_mul(1024)
        };
        let limit_bytes = bytes("MemTotal").filter(|total| *total > 0)?;
        let available = bytes("MemAvailable")?;
        Some(MemoryUse {
            scope: MemoryScope::Machine,
            limit_bytes,
            used_bytes: limit_bytes.checked_sub(available)?,
        })
    }

    /// The memory of one group. A group that may use nothing is always full.
    fn group_memory(limit: u64, current: &str, stat: &str) -> Option<MemoryUse> {
        let current: u64 = current.trim().parse().ok()?;
        let mut reclaimable = 0_u64;
        for name in RECLAIMABLE {
            let mut lines = stat.lines();
            let bytes = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))?;
            reclaimable = reclaimable.checked_add(bytes.trim().parse().ok()?)?;
        }
        Some(MemoryUse {
            scope: MemoryScope::Group,
            limit_bytes: limit.max(1),
            // The kernel counts the parts at different moments, so they can be more than the sum.
            used_bytes: current.saturating_sub(reclaimable),
        })
    }

    /// Directories of the control group of this process and of those above it.
    fn groups(root: &Path) -> Vec<PathBuf> {
        let base = root.join("sys/fs/cgroup");
        let memberships = read(&root.join("proc/self/cgroup")).unwrap_or_default();
        let own = memberships
            .lines()
            .find_map(|line| line.strip_prefix("0::/"));
        let Some(own) = own else {
            return Vec::new();
        };
        // A group outside of the namespace of this process is shown with `..`.
        let own = if own.split('/').any(|part| part == "..") {
            base.clone()
        } else {
            base.join(own)
        };
        let above = own.ancestors().take_while(|group| group.starts_with(&base));
        above.take(GROUP_DEPTH_MAX).map(Path::to_owned).collect()
    }

    fn read(path: &Path) -> io::Result<String> {
        let mut text = String::new();
        let file = fs::File::open(path)?;
        file.take(KERNEL_FILE_BYTES_MAX).read_to_string(&mut text)?;
        Ok(text)
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::{linux, MemoryUse, Path};

    pub(super) fn memory() -> Option<MemoryUse> {
        linux::memory(Path::new("/"))
    }

    pub(super) fn load() -> Option<f64> {
        linux::load(Path::new("/"))
    }
}

/// `sysinfo` calls the system, which `unsafe_code = "forbid"` does not allow here.
#[cfg(target_os = "macos")]
mod system {
    use super::{MemoryScope, MemoryUse};

    pub(super) fn memory() -> Option<MemoryUse> {
        let mut system = sysinfo::System::new().ok()?;
        system.refresh_memory();
        let limit_bytes = Some(system.total_memory()).filter(|total| *total > 0)?;
        // It stays 0 if the system does not say, and a machine that runs has never none.
        let available = Some(system.available_memory()).filter(|bytes| *bytes > 0)?;
        let used_bytes = limit_bytes.checked_sub(available)?;
        Some(MemoryUse {
            scope: MemoryScope::Machine,
            limit_bytes,
            used_bytes,
        })
    }

    pub(super) fn load() -> Option<f64> {
        Some(sysinfo::System::load_average().ok()?.one)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;
    const MEMINFO: &str = "MemTotal:       33554432 kB\nMemFree:         1048576 kB\n\
                           MemAvailable:   16777216 kB\nBuffers:            1024 kB\n";

    /// Files of a kernel, by their path below `/`.
    fn kernel(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        root
    }

    fn stat(active: u64, inactive: u64, slab: u64) -> String {
        format!("anon 5\nactive_file {active}\ninactive_file {inactive}\nslab_reclaimable {slab}\n")
    }

    #[test]
    fn without_a_limit_the_memory_is_that_of_the_machine() {
        let machine = MemoryUse {
            scope: MemoryScope::Machine,
            limit_bytes: 32 * GIB,
            used_bytes: 16 * GIB,
        };
        let version_1 = "12:memory:/a\n1:name=systemd:/a\n";
        for (what, files) in [
            ("no groups", &[][..]),
            ("version 1", &[("proc/self/cgroup", version_1)]),
            (
                "no limit",
                &[
                    ("proc/self/cgroup", "0::/a.slice\n"),
                    ("sys/fs/cgroup/a.slice/memory.max", "max\n"),
                ],
            ),
            (
                "a limit above the machine",
                &[
                    ("proc/self/cgroup", "0::/a.slice\n"),
                    ("sys/fs/cgroup/a.slice/memory.max", "34359738368\n"),
                ],
            ),
        ] {
            let root = kernel(files);
            fs::create_dir_all(root.path().join("proc")).unwrap();
            fs::write(root.path().join("proc/meminfo"), MEMINFO).unwrap();
            assert_eq!(linux::memory(root.path()), Some(machine), "{what}");
        }
    }

    #[test]
    fn the_tightest_group_above_this_process_counts() {
        let (roomy, tight) = (stat(0, 0, 0), stat(GIB, 2 * GIB, GIB));
        let (limit, current) = ((10 * GIB).to_string(), (13 * GIB).to_string());
        let root = kernel(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/kleya.slice/session.scope\n"),
            ("sys/fs/cgroup/kleya.slice/memory.max", &limit),
            ("sys/fs/cgroup/kleya.slice/memory.current", &current),
            ("sys/fs/cgroup/kleya.slice/memory.stat", &tight),
            ("sys/fs/cgroup/kleya.slice/session.scope/memory.max", &limit),
            (
                "sys/fs/cgroup/kleya.slice/session.scope/memory.current",
                "5",
            ),
            (
                "sys/fs/cgroup/kleya.slice/session.scope/memory.stat",
                &roomy,
            ),
        ]);
        let memory = linux::memory(root.path()).unwrap();
        let expected = MemoryUse {
            scope: MemoryScope::Group,
            limit_bytes: 10 * GIB,
            used_bytes: 9 * GIB,
        };
        assert_eq!(memory, expected);
        assert!(!memory.is_nearly_full(), "exactly 10 % are free");
    }

    #[test]
    fn a_container_sees_its_own_limit() {
        for own in ["0::/\n", "0::/../other\n"] {
            let root = kernel(&[
                ("proc/meminfo", MEMINFO),
                ("proc/self/cgroup", own),
                ("sys/fs/cgroup/memory.max", "1000\n"),
                ("sys/fs/cgroup/memory.current", "950\n"),
                ("sys/fs/cgroup/memory.stat", &stat(0, 0, 0)),
            ]);
            let memory = linux::memory(root.path()).unwrap();
            assert_eq!((memory.limit_bytes, memory.used_bytes), (1_000, 950));
            assert!(memory.is_nearly_full());
        }
    }

    #[test]
    fn files_that_can_be_given_up_may_be_more_than_what_is_used() {
        let root = kernel(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/memory.max", "1000\n"),
            ("sys/fs/cgroup/memory.current", "10\n"),
            ("sys/fs/cgroup/memory.stat", &stat(5, 5, 5)),
        ]);
        // Nothing is used there, so the machine is tighter.
        let memory = linux::memory(root.path()).unwrap();
        assert_eq!(memory.scope, MemoryScope::Machine);
    }

    #[test]
    fn of_two_limits_that_are_equally_near_the_machine_is_shown() {
        let (limit, current) = ((16 * GIB).to_string(), (8 * GIB).to_string());
        let root = kernel(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/memory.max", &limit),
            ("sys/fs/cgroup/memory.current", &current),
            ("sys/fs/cgroup/memory.stat", &stat(0, 0, 0)),
        ]);
        let memory = linux::memory(root.path()).unwrap();
        assert_eq!(memory.scope, MemoryScope::Machine);
    }

    #[test]
    fn a_line_far_down_in_a_file_is_found() {
        let long = format!("{}{}", "other 1\n".repeat(1_000), stat(100, 0, 0));
        let root = kernel(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/memory.max", "1000\n"),
            ("sys/fs/cgroup/memory.current", "1000\n"),
            ("sys/fs/cgroup/memory.stat", &long),
        ]);
        assert_eq!(linux::memory(root.path()).unwrap().used_bytes, 900);
    }

    #[test]
    fn a_limit_that_cannot_be_read_is_not_taken_for_none() {
        let root = kernel(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/\n"),
            // A directory exists and cannot be read as a file.
            ("sys/fs/cgroup/memory.max/file", ""),
        ]);
        assert_eq!(linux::memory(root.path()), None);
    }

    #[test]
    fn a_limit_whose_use_is_not_known_is_not_shown_as_the_machine() {
        let whole = stat(0, 0, 0);
        for (current, stat) in [
            ("x\n", whole.as_str()),
            ("-1\n", &whole),
            ("10\n", "active_file 1\ninactive_file 1\n"),
            (
                "10\n",
                "active_file 1\ninactive_file 1\nslab_reclaimable x\n",
            ),
            ("10\n", ""),
        ] {
            let root = kernel(&[
                ("proc/meminfo", MEMINFO),
                ("proc/self/cgroup", "0::/\n"),
                ("sys/fs/cgroup/memory.max", "1000\n"),
                ("sys/fs/cgroup/memory.current", current),
                ("sys/fs/cgroup/memory.stat", stat),
            ]);
            assert_eq!(linux::memory(root.path()), None, "{current:?} {stat:?}");
        }
    }

    #[test]
    fn a_strange_meminfo_gives_no_memory() {
        for meminfo in [
            "",
            "MemTotal: 10 kB\n",
            "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
            "MemTotal: 10 kB\nMemAvailable: 11 kB\n",
            "MemTotal: 10\nMemAvailable: 1\n",
            "MemTotal: 18446744073709551615 kB\nMemAvailable: 1 kB\n",
        ] {
            let root = kernel(&[("proc/meminfo", meminfo)]);
            assert_eq!(linux::memory(root.path()), None, "{meminfo:?}");
        }
        assert_eq!(linux::memory(kernel(&[]).path()), None);
    }

    #[test]
    fn a_share_of_nine_percent_is_nearly_full() {
        for (used_bytes, expected) in [(91, true), (90, false), (89, false), (101, true)] {
            let memory = MemoryUse {
                scope: MemoryScope::Machine,
                limit_bytes: 100,
                used_bytes,
            };
            assert_eq!(memory.is_nearly_full(), expected, "{used_bytes}");
        }
    }

    #[test]
    fn the_load_is_the_first_number() {
        let load = |text| linux::load(kernel(&[("proc/loadavg", text)]).path());
        assert_eq!(load("2.10 1.50 1.00 3/900 4242\n"), Some(2.1));
        assert_eq!(load(""), None);
        assert_eq!(load("x 1 1\n"), None);
        assert_eq!(linux::load(kernel(&[]).path()), None);
    }

    #[test]
    fn a_load_is_a_number_from_zero() {
        for (load, expected) in [
            (0.0, true),
            (14.2, true),
            (-0.1, false),
            (f64::NAN, false),
            (f64::INFINITY, false),
        ] {
            assert_eq!(is_load(load), expected, "{load}");
        }
    }

    #[test]
    fn what_no_host_can_have_is_not_known() {
        let volume = |free_bytes| VolumeSpace {
            path: "/tmp".into(),
            device: 1,
            total_bytes: 10,
            free_bytes,
        };
        let memory = |scope, limit_bytes, used_bytes| MemoryUse {
            scope,
            limit_bytes,
            used_bytes,
        };
        let (machine, group) = (MemoryScope::Machine, MemoryScope::Group);
        let well = NodeHealth {
            volumes: vec![volume(10), volume(0)],
            memory: Some(memory(machine, 10, 10)),
            processors: Some(1),
            load: Some(0.0),
            ..NodeHealth::default()
        };
        assert_eq!(well.clone().without_impossible(), well);
        for volumes in [vec![volume(1), volume(11)], vec![volume(1); 3]] {
            let health = NodeHealth {
                volumes,
                ..well.clone()
            };
            let left = health.without_impossible();
            assert_eq!((left.volumes.len(), left.load), (0, Some(0.0)));
        }
        for (memory, is_kept) in [
            (memory(machine, 10, 11), false),
            (memory(machine, 0, 0), false),
            (memory(group, 0, 0), false),
            (memory(group, 10, 11), true),
        ] {
            let health = NodeHealth {
                memory: Some(memory),
                ..well.clone()
            };
            let left = health.without_impossible().memory;
            assert_eq!(left.is_some(), is_kept, "{memory:?}");
        }
        for (sessions, is_kept) in [
            (0, true),
            (4_194_303, true),
            (4_194_304, true),
            (4_194_305, false),
            (u64::MAX, false),
        ] {
            let health = NodeHealth {
                sessions: Some(sessions),
                ..well.clone()
            };
            let left = health.without_impossible().sessions;
            assert_eq!(left, is_kept.then_some(sessions));
        }
        for load in [-0.1, 4_194_304.5, f64::MAX, f64::NAN, f64::INFINITY] {
            let health = NodeHealth {
                processors: Some(0),
                load: Some(load),
                ..well.clone()
            };
            let left = health.without_impossible();
            assert_eq!((left.load, left.processors), (None, None), "{load}");
        }
    }

    #[test]
    fn a_volume_is_listed_once_and_a_missing_directory_is_an_error() {
        let one = tempfile::tempdir().unwrap();
        let other = one.path().join("below");
        fs::create_dir(&other).unwrap();
        let paths = [one.path().to_owned(), other];
        let volumes = measure_volumes(&paths).unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].path, one.path().display().to_string());
        assert!(volumes[0].is_valid());
        assert!(measure_volumes(&[one.path().join("absent")]).is_err());
    }

    #[test]
    fn this_host_can_be_measured() {
        let health = measure_system();
        assert!(health.processors.unwrap() > 0);
        assert!(health.load.is_some_and(|load| load >= 0.0));
        assert!(health.memory.unwrap().limit_bytes > 0);
    }
}

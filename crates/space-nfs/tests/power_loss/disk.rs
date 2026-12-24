//! Disks in files, one of them with a record of what is written to it.

use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};

const DISK_BYTES: u64 = 512 * 1024 * 1024;
/// The file is sparse. It has to hold everything that is written during a recording.
const LOG_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const SECTOR_BYTES: u64 = 512;

/// Run a command as root that must succeed, and return its output.
pub fn sudo(args: &[&str]) -> String {
    let output = Command::new("sudo").arg("-n").args(args).output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {said}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Undo something, also after a failure of the test.
fn undo(args: &[&str]) {
    let ended = Command::new("sudo").arg("-n").args(args).output();
    let is_undone = ended.is_ok_and(|output| output.status.success());
    assert!(is_undone || std::thread::panicking(), "{args:?} failed");
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// A block device whose content is that of a file.
struct LoopDevice(String);

impl LoopDevice {
    fn new(file: &Path) -> Self {
        Self(sudo(&["losetup", "--find", "--show", text(file)]))
    }
}

impl Drop for LoopDevice {
    fn drop(&mut self) {
        undo(&["losetup", "--detach", &self.0]);
    }
}

/// A file system that is mounted until this is dropped.
pub struct Mounted {
    at: PathBuf,
    /// Below it, if it is not used otherwise.
    device: Option<LoopDevice>,
}

impl Mounted {
    fn new(kind: &str, device: &str, at: &Path) -> Self {
        std::fs::create_dir_all(at).unwrap();
        let options = if kind == "xfs" { "nouuid" } else { "defaults" };
        sudo(&["mount", "-t", kind, "-o", options, device, text(at)]);
        Self {
            at: at.to_path_buf(),
            device: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.at
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        undo(&["umount", text(&self.at)]);
        drop(self.device.take());
    }
}

fn sparse_file(path: &Path, bytes: u64) {
    File::create(path).unwrap().set_len(bytes).unwrap();
}

/// A disk in a file that nothing uses while it is changed here.
pub struct Image {
    path: PathBuf,
    file: File,
}

impl Image {
    /// An empty disk of the size of another.
    pub fn empty_like(other: &Path, path: &Path) -> Self {
        sparse_file(path, other.metadata().unwrap().len());
        Self::at(path)
    }

    fn at(path: &Path) -> Self {
        let mut options = File::options();
        Self {
            path: path.to_path_buf(),
            file: options.read(true).write(true).open(path).unwrap(),
        }
    }

    pub fn write(&self, offset: u64, bytes: &[u8]) {
        self.file.write_all_at(bytes, offset).unwrap();
    }

    pub fn copy(&self, to: &Path) -> Self {
        let mut copy = Command::new("cp");
        copy.args(["--reflink=auto", "--sparse=always"]);
        assert!(copy.arg(&self.path).arg(to).status().unwrap().success());
        Self::at(to)
    }

    /// Mount it, which repairs the file system as after a power failure.
    pub fn mount(&self, kind: &str, at: &Path) -> Mounted {
        let device = LoopDevice::new(&self.path);
        let mut mounted = Mounted::new(kind, &device.0, at);
        mounted.device = Some(device);
        mounted
    }
}

/// The files that a recording leaves.
pub struct Recorded {
    pub data: PathBuf,
    pub log: PathBuf,
}

struct Mapping(String);

impl Drop for Mapping {
    fn drop(&mut self) {
        undo(&["dmsetup", "remove", "--retry", &self.0]);
    }
}

/// A mounted file system on a disk that records everything from its creation on.
///
/// The fields are dropped in this order.
pub struct LoggedDisk {
    mounted: Mounted,
    mapping: Mapping,
    _devices: [LoopDevice; 2],
    files: Recorded,
}

impl LoggedDisk {
    pub fn new(dir: &Path, kind: &str, seed: u64) -> Self {
        let files = Recorded {
            data: dir.join("data.img"),
            log: dir.join("log.img"),
        };
        sparse_file(&files.data, DISK_BYTES);
        sparse_file(&files.log, LOG_BYTES);
        let devices = [&files.data, &files.log].map(|file| LoopDevice::new(file));
        let sectors = DISK_BYTES / SECTOR_BYTES;
        let table = format!("0 {sectors} log-writes {} {}", devices[0].0, devices[1].0);
        let name = format!("kleya-power-loss-{}-{seed}", std::process::id());
        sudo(&["dmsetup", "create", &name, "--table", &table]);
        let mapping = Mapping(name);
        let device = format!("/dev/mapper/{}", mapping.0);
        // Without discards, which would only make the log longer.
        match kind {
            "xfs" => sudo(&["mkfs.xfs", "-q", "-K", &device]),
            _ => sudo(&["mkfs.ext4", "-q", "-E", "nodiscard", &device]),
        };
        let at = dir.join("mounted");
        let mounted = Mounted::new(kind, &device, &at);
        let owner = dir.metadata().unwrap().uid().to_string();
        sudo(&["chown", &owner, text(&at)]);
        Self {
            mounted,
            mapping,
            _devices: devices,
            files,
        }
    }

    pub fn mountpoint(&self) -> &Path {
        self.mounted.path()
    }

    /// Write a number to the log. It comes after every flush that was completed before.
    pub fn mark(&self, number: usize) {
        let number = number.to_string();
        sudo(&["dmsetup", "message", &self.mapping.0, "0", "mark", &number]);
    }

    /// Unmount and end the recording.
    pub fn end(self) -> Recorded {
        let Self {
            mounted,
            mapping,
            _devices: devices,
            files,
        } = self;
        drop(mounted);
        drop(mapping);
        drop(devices);
        files
    }
}

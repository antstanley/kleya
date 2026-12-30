//! A small volume, for tests of a full disk.

use super::{kernel::run, private_dir};
use std::{
    fs::File,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

const MIB: u64 = 1024 * 1024;
/// Size of the volume, of which the cache leaves 8 MiB free.
pub const VOLUME_BYTES: u64 = 160 * MIB;
const DETACH_ATTEMPTS_MAX: usize = 10;
const DETACH_PAUSE: Duration = Duration::from_millis(500);
/// Times that an image is tried to be created while the system is busy with others.
const CREATE_ATTEMPTS_MAX: usize = 5;
const CREATE_PAUSE: Duration = Duration::from_secs(2);

/// A small volume of its own, mounted until this is dropped.
pub struct Volume(tempfile::TempDir);

impl Volume {
    pub async fn mounted() -> Self {
        let volume = Self(private_dir());
        let at = volume.path();
        let at = at.to_str().unwrap();
        let made = if cfg!(target_os = "macos") {
            let image = volume.0.path().join("image.dmg");
            let image = image.to_str().unwrap();
            create_image(image).await;
            run(
                "hdiutil",
                &["attach", "-nobrowse", "-mountpoint", at, image],
            )
            .await
        } else {
            let owner = volume.0.path().metadata().unwrap().uid();
            let options = format!("size={VOLUME_BYTES},mode=700,uid={owner}");
            let mount = ["-n", "mount", "-t", "tmpfs", "-o", &options, "tmpfs", at];
            run("sudo", &mount).await
        };
        let why = why_not_attached(&made.stderr, volume.0.path());
        assert!(made.status.success(), "{why}{made:?}");
        volume
    }

    pub fn path(&self) -> std::path::PathBuf {
        let path = self.0.path().join("volume");
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let at = self.path();
        let open = open_files(&at);
        let mut refusals = Vec::new();
        while is_mounted(&at) && refusals.len() < DETACH_ATTEMPTS_MAX {
            if !refusals.is_empty() {
                std::thread::sleep(DETACH_PAUSE);
            }
            refusals.push(detach(&at));
        }
        let is_gone = !is_mounted(&at);
        if !std::thread::panicking() {
            assert!(open.is_empty(), "still open: {open:?}");
            assert!(is_gone, "{refusals:?}");
        }
    }
}

/// Create the image of a volume. Another program can keep the system from doing so for a moment.
async fn create_image(image: &str) {
    let size = format!("{}m", VOLUME_BYTES / MIB);
    let create = ["create", "-size", &size, "-fs", "HFS+", image];
    let mut failed = Vec::new();
    loop {
        let created = run("hdiutil", &create).await;
        if created.status.success() {
            return;
        }
        let is_busy = is_busy(&created.stderr);
        failed.push(created);
        assert!(is_busy && failed.len() < CREATE_ATTEMPTS_MAX, "{failed:?}");
        // What a failed attempt has left would make the next one fail.
        let _ = std::fs::remove_file(image);
        tokio::time::sleep(CREATE_PAUSE).await;
    }
}

/// Whether `hdiutil create` failed only because the system was busy.
pub fn is_busy(stderr: &[u8]) -> bool {
    let stderr = String::from_utf8_lossy(stderr);
    let last = stderr.lines().last();
    last == Some("hdiutil: create failed - Resource busy")
}

/// What to do if macOS refuses to attach an image that is below `dir`, or nothing.
pub fn why_not_attached(stderr: &[u8], dir: &Path) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    if !stderr.contains("attach failed - Permission denied") {
        return String::new();
    }
    format!(
        "macOS attaches no disk image in a directory on an external volume, and this one is in \
         {}. Set TMPDIR=$(getconf DARWIN_USER_TEMP_DIR), see CONTRIBUTING.md: ",
        dir.display()
    )
}

fn is_mounted(at: &Path) -> bool {
    let device = |path: &Path| path.metadata().unwrap().dev();
    device(at) != device(at.parent().unwrap())
}

/// The volume goes even if a file on it is open, but another program can still delay that.
fn detach(at: &Path) -> std::io::Result<std::process::Output> {
    let (program, args): (_, &[_]) = if cfg!(target_os = "macos") {
        ("hdiutil", &["detach", "-force"])
    } else {
        ("sudo", &["-n", "umount", "-l"])
    };
    std::process::Command::new(program)
        .args(args)
        .arg(at)
        .output()
}

/// Files below `at` that this process has open. Only Linux can tell.
fn open_files(at: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir("/proc/self/fd").into_iter().flatten();
    // One that is closed meanwhile has no name any more.
    let names = files.filter_map(|file| std::fs::read_link(file.ok()?.path()).ok());
    names.filter(|name| name.starts_with(at)).collect()
}

/// Take all the space that is left on the volume.
pub fn fill(path: &Path) {
    let mut file = File::create(path).unwrap();
    for block in [vec![1; 65_536], vec![1; 512]] {
        while file.write_all(&block).is_ok() {}
    }
    let _ = file.sync_all();
}

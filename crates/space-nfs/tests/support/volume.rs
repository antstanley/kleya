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
            let size = format!("{}m", VOLUME_BYTES / MIB);
            let create = ["create", "-size", &size, "-fs", "HFS+", image];
            let created = run("hdiutil", &create).await;
            assert!(created.status.success(), "{created:?}");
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
        assert!(made.status.success(), "{made:?}");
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

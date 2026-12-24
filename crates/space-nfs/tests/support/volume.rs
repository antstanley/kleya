//! A small volume, for tests of a full disk.

use super::{kernel::run, private_dir};
use std::{fs::File, io::Write, path::Path};

const MIB: u64 = 1024 * 1024;
/// Size of the volume, of which the cache leaves 8 MiB free.
pub const VOLUME_BYTES: u64 = 160 * MIB;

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
            let owner = std::os::unix::fs::MetadataExt::uid(&volume.0.path().metadata().unwrap());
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
        let (program, args) = if cfg!(target_os = "macos") {
            ("hdiutil", ["detach", "-force", "-quiet"])
        } else {
            ("sudo", ["-n", "umount", "-l"])
        };
        let ended = std::process::Command::new(program)
            .args(args)
            .arg(at)
            .status();
        assert!(ended.is_ok_and(|status| status.success()) || std::thread::panicking());
    }
}

/// Take all the space that is left on the volume.
pub fn fill(path: &Path) {
    let mut file = File::create(path).unwrap();
    for block in [vec![1; 65_536], vec![1; 512]] {
        while file.write_all(&block).is_ok() {}
    }
    let _ = file.sync_all();
}

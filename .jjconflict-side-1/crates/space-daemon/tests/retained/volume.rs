//! A volume that is pulled out while the local store on it is open, or is copied to it.
//!
//! It needs `sudo` without a password, `dmsetup` and `losetup`, so it runs on demand:
//!
//! ```text
//! cargo test -p space-daemon --test daemon_e2e -- --ignored a_volume_that_vanishes
//! ```

use super::{
    moves::{copying, follow, move_to, with_store, HeldCopy},
    places::{chosen, disk, invalid},
    *,
};
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf};

const VOLUME_BYTES: u64 = 2 << 30;
const SECTOR_BYTES: u64 = 512;

/// Run a command as root that must succeed, and return its output.
fn sudo(args: &[&str]) -> String {
    let output = Command::new("sudo").arg("-n").args(args).output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {said}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A file system on a disk that can go away.
struct Volume {
    at: PathBuf,
    name: String,
    device: String,
}

impl Volume {
    fn new(dir: &Path) -> Self {
        let (at, image) = (dir.join("volume"), dir.join("disk.img"));
        fs::create_dir(&at).unwrap();
        let file = fs::File::create(&image).unwrap();
        file.set_len(VOLUME_BYTES).unwrap();
        let device = sudo(&["losetup", "--find", "--show", image.to_str().unwrap()]);
        let name = format!("kleya-vanishing-{}", std::process::id());
        let volume = Self { at, name, device };
        sudo(&[
            "dmsetup",
            "create",
            &volume.name,
            "--table",
            &volume.table(),
        ]);
        sudo(&["mkfs.ext4", "-q", &volume.path()]);
        volume.mount();
        let owner = dir.metadata().unwrap().uid().to_string();
        sudo(&["chown", &owner, volume.at.to_str().unwrap()]);
        volume
    }

    fn path(&self) -> String {
        format!("/dev/mapper/{}", self.name)
    }

    fn table(&self) -> String {
        let sectors = VOLUME_BYTES / SECTOR_BYTES;
        format!("0 {sectors} linear {} 0", self.device)
    }

    fn mount(&self) {
        sudo(&[
            "mount",
            "-t",
            "ext4",
            &self.path(),
            self.at.to_str().unwrap(),
        ]);
    }

    fn load(&self, table: &str) {
        sudo(&["dmsetup", "suspend", "--noflush", "--nolockfs", &self.name]);
        sudo(&["dmsetup", "load", &self.name, "--table", table]);
        sudo(&["dmsetup", "resume", &self.name]);
    }

    /// Fail every access, and leave the empty directory below the mountpoint.
    fn pull_out(&self) {
        let sectors = VOLUME_BYTES / SECTOR_BYTES;
        self.load(&format!("0 {sectors} error"));
        sudo(&["umount", "--lazy", self.at.to_str().unwrap()]);
    }

    fn put_in(&self) {
        self.load(&self.table());
        self.mount();
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        // Whatever the test has got to.
        for args in [
            &["umount", "--lazy", self.at.to_str().unwrap()][..],
            &["dmsetup", "remove", "--retry", &self.name],
            &["losetup", "--detach", &self.device],
        ] {
            let ended = Command::new("sudo").arg("-n").args(args).output();
            let is_undone = ended.is_ok_and(|output| output.status.success());
            assert!(is_undone || std::thread::panicking(), "{args:?} failed");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs root and device-mapper"]
async fn a_volume_that_vanishes_keeps_its_edits() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let volume = Volume::new(&dir);
    let below = || fs::read_dir(&volume.at).unwrap().count();
    let (t, daemon) = chosen(0x91, &node, &volume.at).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let store = daemon.daemon().local_store().await.unwrap();
    store.sync().unwrap();
    volume.pull_out();
    drop(store);
    let answer = send(&daemon, &unmount(FORCE)).await;
    assert!(kept(answer).is_some());
    assert!(daemon.wait().await.unwrap().is_some());
    assert_eq!(below(), 0, "nothing is written below the mountpoint");

    let daemon = t.spawn(&node);
    let refused = invalid(send(&daemon, &STATUS).await);
    assert!(refused.contains("which is not there"), "{refused}");
    assert_eq!(below(), 0);
    assert!(!node.store_dir().exists());

    volume.put_in();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    assert!(volume.at.join("alpha/store/store.json").exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// The copy that cannot be reached is remembered, so the repeated move makes way for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs root and device-mapper"]
async fn a_volume_that_vanishes_during_a_move_leaves_the_old_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let volume = Volume::new(&dir);
    let to = volume.at.join("kleya");
    fs::create_dir(&to).unwrap();
    let (t, daemon) = with_store(0x92, &node).await;
    let request = move_to(Some(&to), false);
    let held = HeldCopy::new(&node);
    copying(daemon.control_socket(), &to).await;
    let failed = async {
        loop {
            match send(&daemon, &request).await {
                SpaceIpcResponse::Error { code, reason } => return (code, reason),
                SpaceIpcResponse::StoreMove { state, .. } => {
                    assert_ne!(state, space_core::model::StoreMoveState::Done);
                }
                other => panic!("{other:?}"),
            }
        }
    };
    let ((code, reason), ()) = tokio::join!(failed, async {
        tokio::task::block_in_place(|| volume.pull_out());
        drop(held);
    });
    assert_eq!(code, SpaceIpcErrorCode::Io, "{reason}");
    let below = fs::read_dir(&volume.at).unwrap().count();
    assert_eq!(below, 0, "nothing is written below the mountpoint");
    assert!(node.store_dir().join("store.json").exists());

    volume.put_in();
    let end = follow(&daemon, Some(&to)).await;
    let SpaceIpcResponse::StoreMove { store_dir, .. } = &end else {
        panic!("{end:?}");
    };
    assert_eq!(PathBuf::from(store_dir), to.join("alpha"));
    assert!(!node.store_dir().exists());
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

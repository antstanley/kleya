//! Mounts whose server is gone, through the operating system's own NFS client.
//!
//! See `support/kernel.rs` for what these tests need. The programs that use such a mount are
//! processes of their own, because one that waits for a server that is gone cannot be ended.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

mod support;

use space_core::model::WorkspaceName;
use space_nfs::{
    mount_space, proto::NfsStat3, MountRequest, NfsAddress, NfsEndpoint, NfsServer,
    NfsServerHandle, OfflineChunkHydrator, SpaceVfs,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use support::{
    kernel::{blocking, can_mount, run_ok, MountGuard, Tap},
    private_dir, space,
};

const NAME: &str = "kleya-dead";
/// Longest wait for something that has to happen.
const PATIENCE: Duration = Duration::from_secs(40);
/// Opens the file in its first argument, writes to it, says so and keeps it open.
const HOLD: &str = "import os, sys, time\n\
                    fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT)\n\
                    os.write(fd, b'never sent')\n\
                    print('open', flush=True)\n\
                    time.sleep(1000)\n";

struct Served {
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    mountpoint: PathBuf,
    // Unmounts before the directories are removed.
    _guard: MountGuard,
    _mount_dir: tempfile::TempDir,
    _state_dir: tempfile::TempDir,
}

impl Served {
    async fn start() -> Self {
        let (state_dir, mount_dir) = (private_dir(), private_dir());
        let vfs = space(state_dir.path(), NAME, Arc::new(OfflineChunkHydrator));
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let server = NfsServer::bind(NfsEndpoint::LoopbackTcp, Arc::clone(&vfs)).await;
        let mountpoint = mount_dir.path().join("mnt");
        fs::create_dir(&mountpoint).unwrap();
        Self {
            vfs,
            server: server.unwrap(),
            _guard: MountGuard::new(&mountpoint),
            mountpoint,
            _mount_dir: mount_dir,
            _state_dir: state_dir,
        }
    }

    async fn mount(&self, address: &NfsAddress) {
        let request = MountRequest {
            space: self.vfs.space_name(),
            token: self.server.export_token(),
            mountpoint: &self.mountpoint,
        };
        mount_space(address, request).await.unwrap();
        self.server.activate().await.unwrap();
    }

    fn file(&self, name: &str) -> PathBuf {
        self.mountpoint.join("ws/dev").join(name)
    }

    /// Number of the device that the kernel has made for the mount, which stands for its caches.
    fn device(&self) -> String {
        let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let at = self.mountpoint.to_str().unwrap();
        let mut rows = table.lines().map(|row| row.split(' ').collect::<Vec<_>>());
        let row = rows.find(|row| row[4] == at).expect("not mounted");
        row[2].to_owned()
    }
}

/// A program that keeps a file open. It is ended with the test.
struct Holder(Child);

impl Holder {
    /// Start it, and wait until it has written what the kernel has not sent yet.
    async fn of(file: &Path) -> Self {
        let mut command = Command::new("python3");
        command.args(["-c", HOLD]).arg(file).current_dir("/");
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn();
        let mut child = child.unwrap();
        let mut output = child.stdout.take().unwrap();
        let said = blocking(move || {
            let mut said = [0; 5];
            std::io::Read::read_exact(&mut output, &mut said).unwrap();
            said
        });
        assert_eq!(&said.await, b"open\n");
        Self(child)
    }

    /// End it, and wait until the kernel has let go of it.
    async fn end(&mut self) {
        self.0.kill().unwrap();
        let started = Instant::now();
        while self.0.try_wait().unwrap().is_none() {
            assert!(started.elapsed() < PATIENCE, "the program cannot be ended");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.try_wait();
    }
}

fn can_run() -> bool {
    if !can_mount() {
        return false;
    }
    let has_python = Path::new("/usr/bin/python3").exists();
    if !has_python {
        assert!(std::env::var_os("CI").is_none(), "CI needs python3");
        eprintln!("skipping: python3 is not installed");
    }
    has_python
}

/// The kernel goes on sending what a dead mount had cached to whoever has its port by now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_of_a_dead_mount_does_not_reach_the_next_one_on_its_port() {
    if !can_run() {
        return;
    }
    let old = Served::start().await;
    old.mount(old.server.address()).await;
    let mut program = Holder::of(&old.file("late.txt")).await;
    let old_device = old.device();
    let at = old.mountpoint.display().to_string();
    let NfsAddress::Tcp(address) = old.server.address().clone() else {
        panic!("not a port");
    };
    old.server.shutdown().await;
    // The program keeps the mount alive, but its path no longer leads there.
    run_ok("sudo", &["-n", "umount", "-l", &at]).await;

    let new = Served::start().await;
    let tap = Tap::on_port(address.port(), new.server.address());
    new.mount(&tap.address).await;
    assert_ne!(new.device(), old_device, "both mounts share their caches");
    let note = new.file("note.txt");
    blocking(move || fs::write(note, b"new").unwrap()).await;
    // With shared caches, this would send what the program has written, and report its error.
    let mountpoint = new.mountpoint.display().to_string();
    run_ok("sync", &["-f", &mountpoint]).await;
    let refused = NfsStat3::Stale as u32;
    program.end().await;
    let stored = tap.stored();
    let is_refused = stored.iter().any(|(_, status)| *status == Some(refused));
    assert!(
        is_refused,
        "the new server never got the old write: {stored:?}"
    );
    for _ in 0..2 {
        run_ok("sync", &["-f", &mountpoint]).await;
    }
    support::kernel::unmount(&new.mountpoint).await;
    new.server.shutdown().await;
}

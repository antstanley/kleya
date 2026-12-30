//! Mounts whose server is gone, through the operating system's own NFS client.
//!
//! See `support/kernel.rs` for what these tests need. The programs that use such a mount are
//! processes of their own, because one that waits for a server that is gone cannot be ended.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

mod support;

use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use space_core::model::{SpaceName, WorkspaceName};
#[cfg(target_os = "linux")]
use space_nfs::proto::NfsStat3;
use space_nfs::{
    force_unmount_space, is_space_left_mounted, limits::OS_LEFT_UNMOUNT_TIMEOUT_SECONDS,
    mount_space, MountRequest, NfsAddress, NfsEndpoint, NfsServer, NfsServerHandle,
    OfflineChunkHydrator, OwnMount, SpaceVfs, StuckMount,
};
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use support::kernel::{mount_table, text, unmount, Tap};
use support::{
    kernel::{blocking, can_mount, run_ok, MountGuard},
    private_dir, space,
};

const NAME: &str = "kleya-dead";
/// File that the program writes.
const LATE: &str = "late.txt";
/// Times that a test begins again if the kernel has sent what it was to keep.
const ATTEMPTS_MAX: usize = 10;
const LEFT_LIMIT: Duration = Duration::from_secs(OS_LEFT_UNMOUNT_TIMEOUT_SECONDS);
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
    guard: MountGuard,
    mount_dir: tempfile::TempDir,
    state_dir: tempfile::TempDir,
}

/// Ends all calls of a mount with the test, also of one that no path leads to any more. A test
/// that fails would otherwise leave a program behind that hangs with every `sync` on the host.
#[cfg(target_os = "linux")]
struct Volume {
    /// The kernel's row for it, with the number that only this server has as its file system id.
    row: String,
}

#[cfg(target_os = "linux")]
const VOLUMES: &str = "/proc/fs/nfsfs/volumes";

#[cfg(target_os = "linux")]
impl Volume {
    /// Number of the device that the kernel has made for the mount.
    fn device(&self) -> &str {
        self.row.split_whitespace().nth(3).unwrap_or_default()
    }

    fn of(mount: &Served) -> Self {
        let device = mount.device();
        let volumes = fs::read_to_string(VOLUMES).unwrap();
        let mut rows = volumes.lines();
        let row = rows.find(|row| row.split_whitespace().nth(3) == Some(device.as_str()));
        let row = row.expect("the kernel does not list the mount").to_owned();
        Self { row }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Volume {
    fn drop(&mut self) {
        let volumes = fs::read_to_string(VOLUMES).unwrap_or_default();
        if !volumes.lines().any(|row| row == self.row) {
            return;
        }
        let switch = format!("/sys/fs/nfs/{}/shutdown", self.device());
        let mut command = Command::new("sudo");
        let command = command.args(["-n", "sh", "-c", "echo 1 > \"$1\"", "sh", &switch]);
        let _ = command.stderr(Stdio::null()).status();
    }
}

/// What a server that is gone has left.
struct Mount {
    space: SpaceName,
    mountpoint: PathBuf,
    #[cfg(target_os = "linux")]
    address: NfsAddress,
    #[cfg(target_os = "linux")]
    volume: Volume,
    _guard: MountGuard,
    _dirs: [tempfile::TempDir; 2],
}

impl Mount {
    async fn force(&self) -> Option<StuckMount> {
        let own = OwnMount {
            space: &self.space,
            mountpoint: &self.mountpoint,
            token: None,
        };
        let started = Instant::now();
        let forced = force_unmount_space(own, LEFT_LIMIT).await;
        eprintln!("forced unmount: {forced:?} after {:?}", started.elapsed());
        assert!(!is_space_left_mounted(&self.space, &self.mountpoint).await);
        forced.unwrap()
    }
}

impl Served {
    async fn start() -> Self {
        let (state_dir, mount_dir) = (private_dir(), private_dir());
        let vfs = space(state_dir.path(), NAME, Arc::new(OfflineChunkHydrator));
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        #[cfg(target_os = "linux")]
        let endpoint = NfsEndpoint::LoopbackTcp;
        #[cfg(not(target_os = "linux"))]
        let endpoint = NfsEndpoint::UnixSocket(state_dir.path().join("nfs.sock"));
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await;
        let mountpoint = mount_dir.path().join("mnt");
        fs::create_dir(&mountpoint).unwrap();
        Self {
            vfs,
            server: server.unwrap(),
            guard: MountGuard::new(&mountpoint),
            mountpoint,
            mount_dir,
            state_dir,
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

    fn own<'a>(&'a self, space: &'a SpaceName, token: Option<&'a str>) -> OwnMount<'a> {
        OwnMount {
            space,
            mountpoint: &self.mountpoint,
            token,
        }
    }

    /// Start, mount, and let the server go while a program has something that the kernel has not
    /// sent.
    async fn abandoned() -> (Mount, Holder) {
        for _ in 0..ATTEMPTS_MAX {
            let served = Self::start().await;
            served.mount(served.server.address()).await;
            #[cfg(target_os = "linux")]
            let volume = Volume::of(&served);
            let mut program = Holder::of(&served.file(LATE)).await;
            #[cfg(target_os = "linux")]
            let address = served.server.address().clone();
            served.server.shutdown().await;
            let file = served.vfs.lookup_rel_path(&format!("ws/dev/{LATE}"));
            let stored = served.vfs.getattr(file.unwrap().unwrap()).unwrap();
            let mount = Mount {
                space: served.vfs.space_name().clone(),
                mountpoint: served.mountpoint,
                #[cfg(target_os = "linux")]
                address,
                #[cfg(target_os = "linux")]
                volume,
                _guard: served.guard,
                _dirs: [served.mount_dir, served.state_dir],
            };
            if stored.size == 0 {
                return (mount, program);
            }
            // Somebody else on this host has called `sync`.
            drop(mount);
            program.end().await;
        }
        panic!("the kernel sends everything at once");
    }

    /// Number of the device that the kernel has made for the mount, which stands for its caches.
    #[cfg(target_os = "linux")]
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

/// The program has written something that the kernel can no longer send, so a mount that is only
/// detached would keep it, and every `sync` on the host, waiting for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_can_be_ended_once_its_dead_mount_was_removed_by_force() {
    if !can_run() {
        return;
    }
    let (mount, mut program) = Served::abandoned().await;
    assert_eq!(mount.force().await, None);
    // It has not noticed anything yet.
    assert!(program.0.try_wait().unwrap().is_none());
    program.end().await;
    // Nothing is mounted there any more, which is no failure.
    assert_eq!(mount.force().await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_dead_mount_of_the_space_is_removed_by_force() {
    if !can_run() {
        return;
    }
    let served = Served::start().await;
    served.mount(served.server.address()).await;
    let note = served.file("note.txt");
    let path = note.clone();
    blocking(move || fs::write(path, b"kept").unwrap()).await;
    let (own, other) = (served.vfs.space_name(), SpaceName::new("other").unwrap());

    let refused = force_unmount_space(served.own(own, None), LEFT_LIMIT).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("still answers"), "{refused}");
    // Another program can have the port of a server that is gone, and only the user can tell.
    // The mount table of macOS has the path without symbolic links.
    let mountpoint = served.mountpoint.clone();
    let mountpoint = blocking(move || mountpoint.canonicalize().unwrap()).await;
    let command = format!("umount -f -l '{}'", mountpoint.display());
    let command = command.replace(" -l", if cfg!(target_os = "linux") { " -l" } else { "" });
    assert!(refused.ends_with(&command), "{refused}");
    // Mounts of another Space or server are not what is asked for, which is therefore gone.
    let wrong = "0".repeat(served.server.export_token().len());
    for foreign in [served.own(&other, None), served.own(own, Some(&wrong))] {
        assert_eq!(
            force_unmount_space(foreign, LEFT_LIMIT).await.unwrap(),
            None
        );
    }
    let kept = blocking(move || fs::read(note).unwrap()).await;
    assert_eq!(kept, b"kept");

    let token = Some(served.server.export_token());
    let forced = force_unmount_space(served.own(own, token), LEFT_LIMIT).await;
    assert_eq!(forced.unwrap(), None);
    assert!(!is_space_left_mounted(own, &served.mountpoint).await);
    served.server.shutdown().await;
}

/// Users may have the right to run `mount` and `umount` only. Then the kernel still gives up what
/// the program has written, and the user hears of the program.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_can_be_ended_although_the_kernel_cannot_be_told_to_refuse_calls() {
    if !can_run() {
        return;
    }
    let dir = private_dir();
    let sudo = dir.path().join("sudo");
    let script = "#!/bin/sh\nfor word; do [ \"$word\" = tee ] && exit 1; done\n\
                  exec /usr/bin/sudo \"$@\"\n";
    fs::write(&sudo, script).unwrap();
    fs::set_permissions(&sudo, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    let output = command
        .args(["--exact", WITHOUT_TEE, "--ignored", "--nocapture"])
        .env("PATH", format!("{}:{path}", dir.path().display()))
        .output();
    let output = output.await.unwrap();
    let (said, errors) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{said}{errors}");
    assert!(said.contains("1 passed"), "{said}");
}

#[cfg(target_os = "linux")]
const WITHOUT_TEE: &str = "without_the_right_to_run_tee";

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "another test runs it, with a sudo that refuses tee"]
async fn without_the_right_to_run_tee() {
    let (mount, mut program) = Served::abandoned().await;
    let stuck = mount.force().await.expect("the program still has its file");
    assert!(stuck.is_in_use());
    let said = stuck.to_string();
    assert!(said.contains(mount.mountpoint.to_str().unwrap()), "{said}");
    let has_switch = Path::new("/sys/fs/nfs").exists();
    assert!(
        said.contains("sudo tee /sys/fs/nfs/") || !has_switch,
        "{said}"
    );
    program.end().await;
    let started = Instant::now();
    while stuck.is_in_use() {
        assert!(started.elapsed() < PATIENCE, "the kernel keeps the mount");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The kernel goes on sending what a dead mount had cached to whoever has its port by now.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_of_a_dead_mount_does_not_reach_the_next_one_on_its_port() {
    if !can_run() {
        return;
    }
    let (old, mut program) = Served::abandoned().await;
    let at = old.mountpoint.display().to_string();
    let NfsAddress::Tcp(address) = &old.address else {
        panic!("not a port");
    };
    // The program keeps the mount alive, but its path no longer leads there.
    run_ok("sudo", &["-n", "umount", "-l", &at]).await;

    let new = Served::start().await;
    let tap = Tap::on_port(address.port(), new.server.address());
    new.mount(&tap.address).await;
    assert_ne!(
        new.device(),
        old.volume.device(),
        "both mounts share their caches"
    );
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
    unmount(&new.mountpoint).await;
    new.server.shutdown().await;
}

/// Where the test below says which mount it has made.
const KILLED_AT: &str = "KLEYA_TEST_KILLED_AT";
/// Set if that is no mount of a Space.
const IS_FOREIGN: &str = "KLEYA_TEST_IS_FOREIGN";

/// A test in a process group of its own, as nextest starts it, that has mounted something.
struct Doomed {
    test: Child,
    group: Pid,
    mountpoint: PathBuf,
    /// Its directories for temporary files are in there.
    _dir: tempfile::TempDir,
}

impl Doomed {
    async fn start(is_foreign: bool) -> Self {
        let dir = private_dir();
        let said = dir.path().join("mountpoint");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "is_killed_while_mounted", "--ignored"]);
        command.env(KILLED_AT, &said).env("TMPDIR", dir.path());
        if is_foreign {
            command.env(IS_FOREIGN, "1");
        }
        let mut test = command.process_group(0).spawn().unwrap();
        let group = Pid::from_raw(i32::try_from(test.id()).unwrap());
        let started = Instant::now();
        let mountpoint = loop {
            assert!(started.elapsed() < PATIENCE, "nothing was mounted");
            assert!(test.try_wait().unwrap().is_none(), "it has ended");
            match fs::read_to_string(&said) {
                Ok(at) if at.ends_with('\n') => break PathBuf::from(at.trim_end()),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        Self {
            test,
            group,
            mountpoint,
            _dir: dir,
        }
    }

    fn kill_the_test(&mut self) {
        self.test.kill().unwrap();
        self.test.wait().unwrap();
    }

    fn kill_the_rest(&self) {
        killpg(self.group, Signal::SIGKILL).unwrap();
    }
}

/// Nextest kills a test that takes too long, and every process that this has started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_mount_of_a_killed_test_is_ended_once_all_its_processes_are_gone() {
    if !can_run() {
        return;
    }
    let mut doomed = Doomed::start(false).await;
    let _guard = MountGuard::new(&doomed.mountpoint);
    let name = SpaceName::new(NAME).unwrap();

    // Another process of the test may still need the mount.
    doomed.kill_the_test();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(is_space_left_mounted(&name, &doomed.mountpoint).await);

    doomed.kill_the_rest();
    let started = Instant::now();
    while is_space_left_mounted(&name, &doomed.mountpoint).await {
        assert!(started.elapsed() < PATIENCE, "the mount is left behind");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mount_that_is_none_of_a_space_outlives_a_killed_test() {
    if !can_run() {
        return;
    }
    let mut doomed = Doomed::start(true).await;
    doomed.kill_the_test();
    doomed.kill_the_rest();
    // The watcher looks once a second.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let is_there = mount_table()
        .await
        .contains(doomed.mountpoint.to_str().unwrap());
    if is_there {
        run_ok(
            "sudo",
            &["-n", "umount", doomed.mountpoint.to_str().unwrap()],
        )
        .await;
    }
    assert!(
        is_there,
        "the watcher has ended a mount that is not of a Space"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "another test runs it, and kills it"]
async fn is_killed_while_mounted() {
    let Some(said) = std::env::var_os(KILLED_AT) else {
        return;
    };
    let is_foreign = std::env::var_os(IS_FOREIGN).is_some();
    let own = (!is_foreign).then(Served::start);
    let own = match own {
        Some(served) => Some(served.await),
        None => None,
    };
    let foreign = private_dir();
    let _guard = MountGuard::new(foreign.path());
    let mountpoint = if let Some(served) = &own {
        served.mount(served.server.address()).await;
        served.mountpoint.clone()
    } else {
        let at = foreign.path().to_str().unwrap();
        run_ok("sudo", &["-n", "mount", "-t", "tmpfs", "tmpfs", at]).await;
        foreign.path().to_path_buf()
    };
    let patience = PATIENCE.as_secs().to_string();
    let mut other = Command::new("sleep").arg(patience).spawn().unwrap();
    fs::write(said, format!("{}\n", mountpoint.display())).unwrap();
    blocking(move || other.wait().unwrap()).await;
}

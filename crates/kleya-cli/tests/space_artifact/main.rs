//! `kleya space artifact` on a Space that the operating system's own NFS client has mounted. The
//! test answers for `kleya-spaced`, with the real server and store behind it.
//!
//! `space-nfs/tests/support/kernel.rs` says what the tests need.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

mod faults;
#[path = "../../../space-nfs/tests/support/mod.rs"]
mod nfs_client;

use kleya_core::CapabilityName;
use kleya_ipc::{capability_socket_path, read_frame, write_frame, PrivateUnixListener};
use nfs_client::{
    kernel::{blocking, can_mount, names_without_attributes, unmount, MountGuard, Tap},
    private_dir,
    volume::{Volume, VOLUME_BYTES},
};
use rustix::process::{kill_process, Pid, Signal};
use space_core::{
    artifacts::STAGED_ARTIFACT_PREFIX,
    model::{SpaceId, SpaceIpcRequest, SpaceIpcResponse, WorkspaceName},
};
use space_nfs::{mount_space, MountRequest, NfsEndpoint, NfsServer, NfsServerHandle, SpaceVfs};
use std::{
    fs::{self, File},
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{process::Command, task::JoinHandle};

/// Longest time for a command to begin what it has to do.
const START_LIMIT: Duration = Duration::from_secs(60);

/// What a command printed, and its exit code.
#[derive(Debug, PartialEq, Eq)]
struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// The mounted Space `demo`, and a home directory for `kleya`.
struct Host {
    // Unmounts before the directories are removed.
    _guard: MountGuard,
    /// Its connections end with it.
    _tap: Tap,
    server: Option<NfsServerHandle>,
    answers: JoinHandle<()>,
    mountpoint: PathBuf,
    home: tempfile::TempDir,
    _state: tempfile::TempDir,
}

fn endpoint(dir: &Path) -> NfsEndpoint {
    #[cfg(target_os = "linux")]
    let endpoint = {
        let _ = dir;
        NfsEndpoint::LoopbackTcp
    };
    #[cfg(not(target_os = "linux"))]
    let endpoint = NfsEndpoint::UnixSocket(dir.join("nfs.sock"));
    endpoint
}

/// Answer what `kleya` asks the daemon of the Space.
async fn answer(listener: PrivateUnixListener, vfs: Arc<SpaceVfs>, mountpoint: String) {
    loop {
        let mut stream = listener.accept().await;
        let Ok(request) = read_frame::<_, SpaceIpcRequest>(&mut stream).await else {
            continue;
        };
        let answer = match request {
            SpaceIpcRequest::Status { .. } => SpaceIpcResponse::Status {
                space_name: vfs.space_name().clone(),
                space_id: SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
                mounted: true,
                mountpoint: Some(mountpoint.clone()),
                leased_workspaces: Vec::new(),
                online_peers: 0,
                store_retained: false,
                durability: None,
                hydration: None,
                host_files: Vec::new(),
                grant: None,
                stuck_mount: None,
                lost_writes: None,
                refused_writes: Vec::new(),
                refused_writes_left_out: 0,
                copy: None,
                store_dir: None,
                quarantines: None,
                manifest_missing: false,
            },
            SpaceIpcRequest::ListArtifacts { after, .. } => {
                let page = vfs.list_artifacts(after.as_deref()).await.unwrap();
                let (artifacts, more) = (page.artifacts, page.more);
                SpaceIpcResponse::Artifacts { artifacts, more }
            }
            other => unreachable!("unexpected request {other:?}"),
        };
        write_frame(&mut stream, &answer).await.unwrap();
    }
}

impl Host {
    /// The store is in `store`, or in a directory of its own.
    async fn mounted(store: Option<&Path>) -> Self {
        // The path of a socket has to be short.
        let private = fs::Permissions::from_mode(0o700);
        let mut home = tempfile::Builder::new();
        let home = home.prefix("kleya-nfs-").permissions(private);
        let home = home.tempdir_in("/tmp").unwrap();
        let (state, mountpoint) = (private_dir(), home.path().join("mnt"));
        let store = store.unwrap_or(state.path());
        let vfs = nfs_client::space(store, "demo", Arc::new(space_nfs::OfflineChunkHydrator));
        vfs.activate_workspace_lease(&WorkspaceName::new("dev").unwrap())
            .unwrap();
        let guard = MountGuard::new(&mountpoint);
        let server = NfsServer::bind(endpoint(home.path()), Arc::clone(&vfs)).await;
        let server = server.unwrap();
        let request = MountRequest {
            space: vfs.space_name(),
            token: server.export_token(),
            mountpoint: &mountpoint,
        };
        let tap = Tap::start(home.path(), server.address());
        mount_space(&tap.address, request).await.unwrap();
        server.activate().await.unwrap();

        fs::write(home.path().join("config.toml"), "").unwrap();
        let spaces = CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&home.path().join("run"), &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let answers = tokio::spawn(answer(listener, vfs, mountpoint.display().to_string()));
        Self {
            _guard: guard,
            _tap: tap,
            server: Some(server),
            answers,
            mountpoint,
            home,
            _state: state,
        }
    }

    /// Unmount, and close the store.
    async fn end(mut self) {
        unmount(&self.mountpoint).await;
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        self.answers.abort();
        let _ = self.answers.await;
    }

    fn at(&self, path: &str) -> PathBuf {
        self.mountpoint.join(path)
    }

    /// Create a file outside of the Space, and return its path.
    fn file(&self, name: &str, content: &[u8]) -> String {
        let path = self.home.path().join(name);
        fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn command(&self, args: &[&str]) -> Command {
        let config = self.home.path().join("config.toml");
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env("HOME", self.home.path())
            .env("KLEYA_RUNTIME_DIR", self.home.path().join("run"))
            .env_remove("RUST_LOG")
            .arg("--config")
            .arg(config)
            .args(["space", "artifact"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Out {
        ended(self.command(args).spawn().unwrap()).await
    }

    /// Names in a directory of the mount, without the files in which macOS keeps attributes.
    async fn names(&self, dir: &str) -> Vec<String> {
        let dir = self.at(dir);
        blocking(move || names_without_attributes(&dir)).await
    }

    /// Wait until a publish writes to a file of its own. By then it handles signals.
    async fn publish_begins(&self) {
        let started = Instant::now();
        let is_staged = |name: &String| name.starts_with(STAGED_ARTIFACT_PREFIX);
        while !self.names("artifacts").await.iter().any(is_staged) {
            assert!(started.elapsed() < START_LIMIT, "it does not begin");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn read(&self, path: &str) -> Vec<u8> {
        let path = self.at(path);
        blocking(move || fs::read(path).unwrap()).await
    }
}

async fn ended(child: tokio::process::Child) -> Out {
    let limit = Duration::from_secs(120);
    let output = tokio::time::timeout(limit, child.wait_with_output()).await;
    let output = output.expect("the command does not end").unwrap();
    Out {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn printed(stdout: &str) -> Out {
    Out {
        code: Some(0),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_published_file_is_complete_read_only_and_listed_by_its_whole_key() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let big: Vec<u8> = (0..3_000_000_u32).map(|at| (at % 249) as u8).collect();
    let (first, second) = (host.file("a.bin", &big), host.file("b.bin", b"second"));
    let out = host.run(&["publish", "demo", &first]).await;
    assert_eq!(out, printed("published artifacts/a.bin\n"));
    let nested = ["publish", "demo", &first, "--key", "ci/pr 42/a.bin"];
    let out = host.run(&nested).await;
    assert_eq!(out, printed("published artifacts/ci/pr 42/a.bin\n"));
    assert_eq!(host.read("artifacts/ci/pr 42/a.bin").await, big);
    let path = host.at("artifacts/ci/pr 42/a.bin");
    let opened = blocking(move || File::options().write(true).open(path)).await;
    let refused = opened.and_then(|mut file| file.write_all(b"x").and_then(|()| file.sync_all()));
    assert!(refused.is_err(), "a published file can be written to");

    let again = ["publish", "demo", &second, "--key", "ci/pr 42/a.bin"];
    assert_eq!(host.run(&again).await.code, Some(0));
    assert_eq!(host.read("artifacts/ci/pr 42/a.bin").await, b"second");
    let fetched = host.home.path().join("fetched");
    let get = ["get", "demo", "ci/pr 42/a.bin", fetched.to_str().unwrap()];
    assert_eq!(host.run(&get).await.code, Some(0));
    assert_eq!(fs::read(&fetched).unwrap(), b"second");

    let listed = host.run(&["list", "demo"]).await;
    assert_eq!(listed, printed("a.bin\nci/pr 42/a.bin\n"));
    let listed = host.run(&["list", "demo", "--json"]).await;
    let json: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(json["items"][1]["key"], "ci/pr 42/a.bin", "{json}");
    assert_eq!(host.names("artifacts").await, ["a.bin", "ci"]);
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_programs_write_and_move_there_is_listed_for_what_it_is() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let artifacts = host.at("artifacts");
    blocking(move || {
        fs::write(artifacts.join("direct"), b"1").unwrap();
        fs::create_dir_all(artifacts.join("new/bin")).unwrap();
        fs::write(artifacts.join("new/bin/kleya"), b"2").unwrap();
        fs::rename(artifacts.join("new"), artifacts.join("v1")).unwrap();
        // Until it is closed, the kernel's client keeps it under another name.
        let mut open = File::create(artifacts.join("gone")).unwrap();
        open.write_all(b"3").unwrap();
        open.sync_all().unwrap();
        fs::remove_file(artifacts.join("gone")).unwrap();
        open.write_all(b"4").unwrap();
        drop(open);
    })
    .await;
    let listed = host.run(&["list", "demo"]).await;
    assert_eq!((listed.code, &*listed.stdout), (Some(0), "v1/bin/kleya\n"));
    let hint = &listed.stderr;
    assert!(
        hint.contains("'artifacts/direct' is not published"),
        "{hint}"
    );
    // The client removes the file that was open some time after it is closed.
    let started = Instant::now();
    while host.names("artifacts").await != ["direct", "v1"] {
        assert!(started.elapsed() < START_LIMIT, "the removed file stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_publish_leaves_the_earlier_version_and_no_other_file() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let old = host.file("old", b"old");
    let publish = ["publish", "demo", &old, "--key", "key"];
    assert_eq!(host.run(&publish).await.code, Some(0));
    // It takes no space, and nobody copies all of it.
    let endless = host.file("endless", b"");
    File::options()
        .write(true)
        .open(&endless)
        .unwrap()
        .set_len(1 << 40)
        .unwrap();
    let child = host.command(&["publish", "demo", &endless, "--key", "key"]);
    let child = { child }.spawn().unwrap();
    host.publish_begins().await;
    let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
    kill_process(pid, Signal::INT).unwrap();
    let out = ended(child).await;
    assert_eq!((out.code, &*out.stdout), (Some(130), ""), "{out:?}");
    assert_eq!(host.names("artifacts").await, ["key"]);
    assert_eq!(host.read("artifacts/key").await, b"old");
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_does_not_fit_on_the_disk_is_not_published() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let host = Host::mounted(Some(&volume.path())).await;
    let small = host.file("small", b"small");
    let publish = ["publish", "demo", &small, "--key", "key"];
    assert_eq!(host.run(&publish).await.code, Some(0));
    let len = usize::try_from(VOLUME_BYTES).unwrap();
    let mut state = 1_u64;
    let random = std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state.to_le_bytes()
    });
    let content: Vec<u8> = random.flatten().take(len).collect();
    let big = host.file("big", &content);
    for key in ["key", "dir/other"] {
        let out = host.run(&["publish", "demo", &big, "--key", key]).await;
        assert_eq!((out.code, &*out.stdout), (Some(74), ""), "{out:?}");
        assert!(out.stderr.contains("cannot write to"), "{out:?}");
        assert_eq!(host.names("artifacts").await, ["key"]);
        assert_eq!(host.read("artifacts/key").await, b"small");
    }
    let publish = ["publish", "demo", &small, "--key", "dir/other"];
    assert_eq!(host.run(&publish).await.code, Some(0));
    let listed = host.run(&["list", "demo"]).await;
    assert_eq!(listed, printed("dir/other\nkey\n"));
    host.end().await;
}

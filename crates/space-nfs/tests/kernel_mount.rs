//! Who may use a mount, and how it ends, through the operating system's own NFS client.
//!
//! The same checks run on Linux and on macOS. See `support/kernel.rs` for what they need.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

mod support;

use space_core::model::WorkspaceName;
use space_nfs::{
    force_unmount_space,
    limits::OS_LEFT_UNMOUNT_TIMEOUT_SECONDS,
    mount_space, prepare_mountpoint,
    proto::{mount_proc, nfs_proc, NfsStat3, MOUNT_PROGRAM, NFS_PROGRAM},
    unmount_space, ColdReadPolicy, MountRequest, NfsAddress, NfsEndpoint, NfsServer,
    NfsServerHandle, OwnMount, SpaceVfs, Writes,
};
use std::{
    collections::BTreeSet,
    fs::{self, File, TryLockError},
    io::{ErrorKind, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use support::{
    gate::Switch,
    gated_space,
    kernel::{
        blocking, can_mount, mount_table, names_without_attributes, run, run_as, run_ok, text,
        unmount, MountGuard, Seen, Tap, ESTALE, STEP_LIMIT,
    },
    owner_uid, private_dir, RpcClient,
};

const UNMOUNT_LIMIT: Duration = Duration::from_secs(10);

/// Longest time until macOS sends what it has begun to write back. It looks for such data by
/// itself every 30 seconds.
const SENT_LIMIT: Duration = Duration::from_secs(40);

/// A Space that is served and can be mounted below a directory that every local user can enter,
/// so that nothing but the server decides who gets in.
struct Served {
    gate: Arc<Switch>,
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    tap: Option<Tap>,
    mountpoint: PathBuf,
    workspace: PathBuf,
    // Unmounts before the directories below it are removed.
    _guard: MountGuard,
    _mount_dir: tempfile::TempDir,
    socket_dir: tempfile::TempDir,
    _state_dir: tempfile::TempDir,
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

impl Served {
    async fn start(tapped: bool) -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let (state_dir, socket_dir) = (private_dir(), private_dir());
        let mount_dir = tempfile::Builder::new()
            .prefix("kleya-nfs-")
            .permissions(fs::Permissions::from_mode(0o755))
            .tempdir_in("/tmp")
            .unwrap();
        // The mode that was asked for is subject to the umask.
        fs::set_permissions(mount_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let mountpoint = mount_dir.path().join("mnt");
        let (gate, policy) = (Arc::new(Switch::default()), ColdReadPolicy::default());
        let vfs = gated_space(state_dir.path(), "kleya-owner", policy, gate.clone());
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let server = NfsServer::bind(endpoint(socket_dir.path()), Arc::clone(&vfs)).await;
        let server = server.unwrap();
        let tap = tapped.then(|| Tap::start(socket_dir.path(), server.address()));
        Some(Self {
            gate,
            vfs,
            server,
            tap,
            workspace: mountpoint.join("ws/dev"),
            _guard: MountGuard::new(&mountpoint),
            mountpoint,
            _mount_dir: mount_dir,
            socket_dir,
            _state_dir: state_dir,
        })
    }

    /// Start, and mount as the daemon does.
    async fn mounted(tapped: bool) -> Option<Self> {
        let space = Self::start(tapped).await?;
        space.mount().await;
        space.server.activate().await.unwrap();
        Some(space)
    }

    async fn mount(&self) {
        let address = self
            .tap
            .as_ref()
            .map_or(self.server.address(), |tap| &tap.address);
        let request = MountRequest {
            space: self.vfs.space_name(),
            token: self.server.export_token(),
            mountpoint: &self.mountpoint,
        };
        let started = Instant::now();
        let mounted = mount_space(address, request).await;
        let took = started.elapsed();
        eprintln!("mount command: {mounted:?} after {took:?}");
        mounted.unwrap();
        let table = run_ok("mount", &[]).await;
        let name = format!(" on {}", self.mountpoint.display());
        // macOS shows `/tmp` as what it is, a link to `/private/tmp`.
        let row = table.lines().find(|row| {
            row.contains(&name) || row.contains(&format!(" on /private{}", &name[4..]))
        });
        let row = row.unwrap_or_else(|| panic!("not in the mount table: {table}"));
        eprintln!("{row}");
        assert!(row.contains("nosuid") && row.contains("nodev"), "{row}");
    }

    fn tap(&self) -> &Tap {
        self.tap.as_ref().unwrap()
    }

    /// Content of `ws/dev/<name>` in the local store.
    async fn stored(&self, name: &str) -> Vec<u8> {
        let ino = self.vfs.lookup_rel_path(&format!("ws/dev/{name}")).unwrap();
        let read = self.vfs.read(ino.unwrap(), 0, 1024 * 1024).await;
        read.unwrap().data
    }

    /// Check that all that a program has written to `ws/dev/<name>` is stored after a write-back,
    /// and that the client was never told so of anything that is not.
    ///
    /// `sync` of Linux waits for that. That of macOS returns once the kernel has begun to send, so
    /// what it still sends may arrive after a look at the store that follows at once.
    ///
    /// Returns whether the look was too early.
    async fn check_written_back(&self, name: &str, content: &str) -> bool {
        let tap = self.tap();
        let file = self.vfs.lookup_rel_path(&format!("ws/dev/{name}")).unwrap();
        let file = file.unwrap();
        // First what the client was told, because more is stored all the time.
        let answered = tap.answered_end_of(file);
        let (looked_at, found) = (tap.now(), self.stored(name).await);
        assert!(content.starts_with(&text(&found)), "{:?}", text(&found));
        assert!(found.len() as u64 >= answered, "an answered write is lost");
        if text(&found) == content {
            return false;
        }
        let is_early = cfg!(target_os = "linux");
        assert!(!is_early, "the write-back ended before all was stored");
        while text(&self.stored(name).await) != content {
            let waited = tap.now().saturating_sub(looked_at);
            assert!(waited < SENT_LIMIT, "{name} is never sent");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let writes = tap.writes_of(file);
        eprintln!("{name}: `sync` had returned at {looked_at:?}, sent: {writes:?}");
        // Not before the look: the client had not been told that it was written.
        assert!(answered < content.len() as u64);
        let sent = writes.iter().map(|(_, range)| range.end()).max();
        assert_eq!(sent, Some(content.len() as u64));
        true
    }

    /// Open `ws/dev/<name>` and write to it, without asking for the pages to be sent.
    async fn write_and_hold(&self, name: &str, content: &'static [u8]) -> File {
        let path = self.workspace.join(name);
        blocking(move || {
            let mut file = File::options();
            let file = file.create(true).truncate(true).read(true).write(true);
            let mut file = file.open(path).unwrap();
            file.write_all(content).unwrap();
            file
        })
        .await
    }
}

/// Ask the kernel to send what it has cached for `mountpoint`, as the daemon does.
async fn write_back(mountpoint: &Path) {
    if cfg!(target_os = "linux") {
        run_ok("sync", &["-f", mountpoint.to_str().unwrap()]).await;
    } else {
        run_ok("sync", &[]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kernel_asks_for_one_mount_and_reconnects_without_another() {
    let Some(space) = Served::start(true).await else {
        return;
    };
    space.mount().await;
    let tap = space.tap();
    let mount_only = [mount_proc::NULL, mount_proc::MNT];
    let metadata = [
        nfs_proc::NULL,
        nfs_proc::GETATTR,
        nfs_proc::FSINFO,
        nfs_proc::FSSTAT,
        nfs_proc::PATHCONF,
    ];
    let early = tap.seen();
    eprintln!("before the server is activated: {early:#?}");
    for seen in &early {
        let (Seen::Call { prog, proc_num, .. } | Seen::Reply { prog, proc_num, .. }) = seen else {
            continue;
        };
        let expected = (*prog == MOUNT_PROGRAM && mount_only.contains(proc_num))
            || (*prog == NFS_PROGRAM && metadata.contains(proc_num));
        // On macOS a system service can look at a new mount at once. It has to be put off.
        let put_off = match seen {
            Seen::Reply { status, .. } => *status == Some(NfsStat3::Jukebox as u32),
            _ => cfg!(target_os = "macos"),
        };
        assert!(expected || put_off, "unexpected {seen:?}");
        // A client that is put off waits for seconds before it asks again.
        let status = match seen {
            Seen::Reply { status, .. } => *status,
            _ => None,
        };
        let is_repeated = expected && status == Some(NfsStat3::Jukebox as u32);
        assert!(!is_repeated, "the command was put off by {seen:?}");
    }
    assert_eq!(tap.mnt_calls(), 1);
    space.server.activate().await.unwrap();

    let note = space.workspace.join("note.txt");
    let path = note.clone();
    blocking(move || fs::write(path, b"before").unwrap()).await;
    let connected = tap.connections().len();
    tap.cut();
    let path = note.clone();
    let read = blocking(move || {
        fs::write(path.with_extension("new"), b"after").unwrap();
        fs::read(path).unwrap()
    })
    .await;
    assert_eq!(read, b"before");
    assert_eq!(space.stored("note.new").await, b"after");
    let connections = tap.connections();
    eprintln!("uids of the connecting sockets: {connections:?}");
    assert!(connections.len() > connected, "no new connection");
    assert_eq!(tap.mnt_calls(), 1, "a reconnect needs no mount");
    if cfg!(target_os = "macos") {
        assert!(connections.iter().all(|uid| *uid == Some(0)));
    }
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

async fn refuse_file_access(user: &str, workspace: &Path) {
    for script in [
        "cat \"$1/note.txt\"",
        "echo changed > \"$1/note.txt\"",
        "echo new > \"$1/new.txt\"",
        "ls \"$1\"",
        "mkdir \"$1/new\"",
        "rm -f \"$1/note.txt\"",
        "chmod 600 \"$1/note.txt\"",
    ] {
        let output = run_as(user, script, workspace).await;
        let errors = text(&output.stderr);
        assert!(!output.status.success(), "{user}: {script} succeeded");
        let refused =
            errors.contains("Permission denied") || errors.contains("Operation not permitted");
        assert!(refused, "{user}: {script}: {errors}");
        assert!(output.stdout.is_empty(), "{user}: {script} gave output");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_users_and_root_are_refused_through_the_kernel() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let note = space.workspace.join("note.txt");
    let path = note.clone();
    blocking(move || {
        fs::write(&path, b"private").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        // The owner's own cached pages are no way around the server.
        assert_eq!(fs::read(&path).unwrap(), b"private");
    })
    .await;
    for user in ["nobody", "root"] {
        refuse_file_access(user, &space.workspace).await;
        let shown = run_as(user, "df \"$1\"", &space.mountpoint).await;
        assert!(shown.status.success(), "{user}: {shown:?}");
        let uid = run_ok("id", &["-u", user]).await;
        // macOS may print the uid of `nobody` as a negative number.
        let uid = uid.trim().parse::<i64>().unwrap() & i64::from(u32::MAX);
        let calls = space.tap().seen();
        let theirs = calls.iter().filter(
            |seen| matches!(seen, Seen::Call { uid: Some(found), .. } if i64::from(*found) == uid),
        );
        assert!(theirs.count() > 0, "no request carries the uid of {user}");
    }
    let path = space.workspace.clone();
    blocking(move || {
        assert_eq!(fs::read(path.join("note.txt")).unwrap(), b"private");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
    })
    .await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// The kernel sends more writes of one file at a time than calls may wait. Linux repeats one that
/// is put off only after 5 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_write_of_a_large_file_is_put_off() {
    const BYTES: usize = 32 * 1024 * 1024;
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let content: Vec<u8> = (0..BYTES / 4)
        .flat_map(|word| u32::try_from(word).unwrap().to_le_bytes())
        .collect();
    let path = space.workspace.join("large.bin");
    let (written, expected) = (path.clone(), content.clone());
    let took = blocking(move || {
        let started = Instant::now();
        let mut file = File::create(written).unwrap();
        file.write_all(&content).unwrap();
        file.sync_all().unwrap();
        started.elapsed()
    })
    .await;
    let replies = space.tap().stored();
    eprintln!("{} writes in {took:?}", replies.len());
    assert!(replies.len() >= 32, "{} writes", replies.len());
    assert!(replies.iter().all(|(_, status)| *status == Some(0)));
    let ino = space.vfs.lookup_rel_path("ws/dev/large.bin").unwrap();
    let stored = space.vfs.read(ino.unwrap(), 0, u32::MAX).await.unwrap();
    assert!(stored.data == expected);
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delayed_writes_carry_the_uid_of_the_owner_whoever_causes_them() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let file = space.write_and_hold("late.txt", b"written late").await;
    // It sends the pages of every file system of the machine, and ends only when all of them are
    // written. Those of others can take longer than this test may, so nothing waits for its end.
    let synced = tokio::spawn(run("sudo", &["-n", "sync"]));
    let started = Instant::now();
    // The contents are there a little before the answer to the kernel.
    while space.stored("late.txt").await != b"written late" || space.tap().stored().is_empty() {
        assert!(started.elapsed() < STEP_LIMIT, "the pages are not sent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!("the pages arrived {:?} after sync", started.elapsed());
    if synced.is_finished() {
        let synced = synced.await.unwrap();
        assert!(synced.status.success(), "{synced:?}");
    } else {
        synced.abort();
    }
    let stored: BTreeSet<_> = space.tap().stored().into_iter().collect();
    assert_eq!(stored, BTreeSet::from([(Some(owner_uid()), Some(0))]));
    blocking(move || drop(file)).await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_user_cannot_talk_to_the_server() {
    // Without a tap, so that the server itself judges who connects.
    let Some(space) = Served::mounted(false).await else {
        return;
    };
    let note = space.workspace.join("note.txt");
    blocking(move || {
        fs::write(&note, b"private").unwrap();
        fs::set_permissions(&note, fs::Permissions::from_mode(0o666)).unwrap();
    })
    .await;
    let mut own = RpcClient::connect(space.server.address()).await;
    let answer = own.call(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    assert_eq!(answer, Vec::<u8>::new());
    match space.server.address() {
        #[cfg(target_os = "linux")]
        NfsAddress::Tcp(address) => connect_to_port(address.port()).await,
        NfsAddress::Unix(socket) => {
            // `nc` of macOS does not say why it failed.
            let connect = "perl -MIO::Socket::UNIX -e \
                           'IO::Socket::UNIX->new(Peer => $ARGV[0]) or die \"$!\\n\"' \"$1\"";
            let me = run_ok("id", &["-un"]).await;
            let own = run_as(me.trim(), connect, socket).await;
            assert!(own.status.success(), "{own:?}");
            let other = run_as("nobody", connect, socket).await;
            assert!(!other.status.success(), "{other:?}");
            assert!(
                text(&other.stderr).contains("Permission denied"),
                "{other:?}"
            );
            mount_as_another_user(socket, space.server.export_token()).await;
        }
    }
    assert!(space.socket_dir.path().is_dir());
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// The kernel connects for whoever mounts, so the server has to refuse the mount.
async fn mount_as_another_user(socket: &Path, used_token: &str) {
    let dir = run_as("nobody", "mktemp -d /tmp/kleya-other-XXXXXX", socket).await;
    assert!(dir.status.success(), "{dir:?}");
    let dir = text(&dir.stdout).trim().to_owned();
    let guess = "0".repeat(used_token.len());
    for token in [used_token, &guess, ""] {
        let script = format!(
            "mount_nfs -o vers=3,proto=ticotsord,port=\"$1\",mountport=\"$1\",locallocks,\
             nobrowse,soft,timeo=10,retrycnt=0,nosuid,nodev ':/kleya-owner/{token}' '{dir}'; \
             echo \"mount: $?\"; cat '{dir}/ws/dev/note.txt'"
        );
        let tried = run_as("nobody", &script, socket).await;
        eprintln!("mount of another user: {tried:?}");
        let table = mount_table().await;
        run("sudo", &["-n", "umount", "-f", &dir]).await;
        assert!(!tried.status.success(), "the file could be read");
        assert!(!text(&tried.stdout).contains("private"));
        // The owner may not have mounted yet, but the root is always there.
        assert!(table.contains(" on / "), "no mount table: {table}");
        let (_, name) = dir.rsplit_once('/').unwrap();
        assert!(
            !table.contains(name),
            "the server gave another user a mount: {table}"
        );
    }
    run("sudo", &["-n", "rmdir", &dir]).await;
}

/// A `NULL` call is answered on the owner's own connection and not on another user's.
#[cfg(target_os = "linux")]
async fn connect_to_port(port: u16) {
    // Record of 40 bytes: xid 7, call, RPC 2, NFS 3, procedure 0, no credential.
    let call = "\\x80\\x00\\x00\\x28\\x00\\x00\\x00\\x07\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x02\
                \\x00\\x01\\x86\\xa3\\x00\\x00\\x00\\x03\\x00\\x00\\x00\\x00\
                \\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00";
    let script = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port}; printf '{call}' >&3 2>/dev/null; \
         head -c 8 <&3 2>/dev/null | wc -c"
    );
    let me = run_ok("id", &["-un"]).await;
    for (user, answered) in [(me.trim(), "8"), ("nobody", "0")] {
        let output = run_as(user, &script, Path::new("/")).await;
        assert_eq!(text(&output.stdout).trim(), answered, "{user}: {output:?}");
    }
}

/// Until the owner's own mount has used it, the token is valid. It still is of no use to others.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_user_cannot_use_the_token_before_the_owner() {
    // The tap shows what the kernel sent if this fails. It connects like the kernel, as root.
    let Some(space) = Served::start(true).await else {
        return;
    };
    let NfsAddress::Unix(socket) = &space.tap().address;
    mount_as_another_user(socket, space.server.export_token()).await;
    let seen = space.tap().seen();
    eprintln!("what the mounts of another user did: {seen:#?}");
    assert!(space.tap().mnt_calls() > 0, "no mount was tried");
    for reply in &seen {
        let Seen::Reply {
            prog: NFS_PROGRAM,
            proc_num,
            uid: Some(1..),
            status,
            ..
        } = reply
        else {
            continue;
        };
        assert!(
            *proc_num == nfs_proc::NULL || *status != Some(0),
            "answered another user: {reply:?}"
        );
    }
    space.mount().await;
    space.server.activate().await.unwrap();
    let note = space.workspace.join("note.txt");
    blocking(move || fs::write(note, b"the owner's").unwrap()).await;
    assert_eq!(space.stored("note.txt").await, b"the owner's");
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// A daemon that crashed leaves a mount whose server is gone. Looking at it could wait for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mount_without_a_server_is_named_and_not_touched() {
    let Some(space) = Served::mounted(false).await else {
        return;
    };
    let Served {
        vfs,
        server,
        mountpoint,
        _guard: guard,
        _mount_dir: mount_dir,
        ..
    } = space;
    // Unmounts before the directory is removed.
    let _dirs = (guard, mount_dir);
    server.shutdown().await;
    let started = Instant::now();
    let found = prepare_mountpoint(vfs.space_name(), &mountpoint).await;
    let found = found.unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(2), "{started:?}");
    let command = format!(
        "umount -f{}",
        if cfg!(target_os = "linux") { " -l" } else { "" }
    );
    assert!(
        found.contains("an earlier mount") && found.contains(&command),
        "{found}"
    );
    let started = Instant::now();
    let left = OwnMount {
        space: vfs.space_name(),
        mountpoint: &mountpoint,
        token: None,
    };
    let limit = Duration::from_secs(OS_LEFT_UNMOUNT_TIMEOUT_SECONDS);
    let forced = force_unmount_space(left, limit).await;
    eprintln!("forced unmount: {forced:?} after {:?}", started.elapsed());
    assert_eq!(forced.unwrap(), None);
    prepare_mountpoint(vfs.space_name(), &mountpoint)
        .await
        .unwrap();
}

/// The program is this test itself. One of the system may go by its name, or run only in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_on_the_mount_is_complete_and_runs() {
    let Some(space) = Served::mounted(false).await else {
        return;
    };
    let program = space.workspace.join("program");
    let source = std::env::current_exe().unwrap();
    let (from, to) = (source.clone(), program.clone());
    blocking(move || {
        fs::copy(from, &to).unwrap();
        fs::set_permissions(&to, fs::Permissions::from_mode(0o500)).unwrap();
    })
    .await;
    // What the server has stored, without the kernel's cache.
    let ino = space
        .vfs
        .lookup_rel_path("ws/dev/program")
        .unwrap()
        .unwrap();
    let expected = fs::read(source).unwrap();
    let mut stored = Vec::new();
    while let Ok(read) = space.vfs.read(ino, stored.len() as u64, 1024 * 1024).await {
        stored.extend_from_slice(&read.data);
        if read.eof {
            break;
        }
    }
    assert_eq!(stored.len(), expected.len());
    assert!(stored == expected, "the server has other content");
    let output = run(program.to_str().unwrap(), &["--list"]).await;
    let listed = text(&output.stdout);
    assert!(
        output.status.success() && listed.contains("is_complete_and_runs"),
        "{}\nstdout: {listed}\nstderr: {}",
        output.status,
        text(&output.stderr)
    );
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// What editors, build tools and package managers do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_and_directories_work_as_usual() {
    const FILES: usize = 600;
    /// Files that are made in one step. Beside tests that keep the disk busy, all of them took
    /// longer than a step may.
    const BATCH: usize = 100;
    const LARGE: usize = 20 * 1024 * 1024 + 7;
    let Some(space) = Served::mounted(false).await else {
        return;
    };
    // Each step has a time limit of its own. Making and removing the files are thousands of calls
    // that each wait for the disk, one after another.
    let dir = space.workspace.clone();
    blocking(move || {
        // An editor saves through a new file that takes the place of the old one.
        let (text, new) = (dir.join("text.txt"), dir.join(".text.txt.new"));
        fs::write(&text, b"old").unwrap();
        let mut old = File::open(&text).unwrap();
        fs::write(&new, b"new").unwrap();
        fs::rename(&new, &text).unwrap();
        assert_eq!(fs::read(&text).unwrap(), b"new");
        let mut content = String::new();
        old.read_to_string(&mut content).unwrap();
        assert_eq!(
            content, "old",
            "an open file that was replaced stays readable"
        );
    })
    .await;

    let many = space.workspace.join("many");
    let made = many.clone();
    blocking(move || fs::create_dir(made).unwrap()).await;
    for first in (0..FILES).step_by(BATCH) {
        let many = many.clone();
        blocking(move || {
            for index in first..first + BATCH {
                fs::write(many.join(format!("file-{index}")), index.to_string()).unwrap();
            }
        })
        .await;
    }
    blocking(move || {
        assert_eq!(names_without_attributes(&many).len(), FILES);
        fs::remove_dir_all(&many).unwrap();
        assert!(!many.exists());
    })
    .await;

    let dir = space.workspace.clone();
    blocking(move || {
        let large: Vec<u8> = (0..LARGE)
            .map(|at| u8::try_from(at % 251).unwrap())
            .collect();
        fs::write(dir.join("large.bin"), &large).unwrap();
        File::open(dir.join("large.bin"))
            .unwrap()
            .sync_all()
            .unwrap();
        assert!(fs::read(dir.join("large.bin")).unwrap() == large);
        let file = File::options()
            .write(true)
            .open(dir.join("large.bin"))
            .unwrap();
        file.set_len(3).unwrap();
        assert_eq!(fs::read(dir.join("large.bin")).unwrap(), large[..3]);
    })
    .await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exclusive_creation_and_locks_work() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let path = space.workspace.join("lock");
    blocking(move || {
        let first = File::create_new(&path).unwrap();
        let again = File::create_new(&path).unwrap_err();
        assert_eq!(again.kind(), ErrorKind::AlreadyExists);
        first.lock().unwrap();
        let second = File::open(&path).unwrap();
        assert!(matches!(second.try_lock(), Err(TryLockError::WouldBlock)));
        first.unlock().unwrap();
        second.try_lock().unwrap();
    })
    .await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copies_git_and_jj_work() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let source = private_dir();
    let tree = source.path().join("tree/deep");
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("big.bin"), vec![b'K'; 300_000]).unwrap();
    fs::write(tree.join("run.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(tree.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let from = source.path().join("tree").display().to_string();
    let workspace = space.workspace.display().to_string();
    let to = format!("{workspace}/copied");
    if cfg!(target_os = "macos") {
        // `ditto` copies with the same library function as Finder. The attribute becomes a file.
        let attribute = [
            "-w",
            "dev.kleya.test",
            "kept",
            &format!("{from}/deep/run.sh"),
        ];
        run_ok("xattr", &attribute).await;
        run_ok("ditto", &[&from, &to]).await;
        let copied = format!("{to}/deep/run.sh");
        let kept = run_ok("xattr", &["-p", "dev.kleya.test", &copied]).await;
        assert_eq!(kept.trim(), "kept");
    }
    run_ok("cp", &["-Rp", &from, &format!("{to}-again")]).await;
    let script =
        format!("tar -C '{from}' -cf - . | (mkdir '{to}-tar' && tar -C '{to}-tar' -xpf -)");
    run_ok("bash", &["-c", &script]).await;
    let mut copies = vec![format!("{to}-again"), format!("{to}-tar")];
    if cfg!(target_os = "macos") {
        copies.push(to);
    }
    blocking(move || {
        for copy in copies {
            let deep = Path::new(&copy).join("deep");
            assert_eq!(fs::read(deep.join("big.bin")).unwrap(), vec![b'K'; 300_000]);
            let mode = fs::metadata(deep.join("run.sh")).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o755, "{copy}");
        }
    })
    .await;
    use_git(&format!("{workspace}/git")).await;
    use_jj(&format!("{workspace}/jj")).await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

async fn use_git(repo: &str) {
    run_ok("git", &["init", "-q", repo]).await;
    let file = format!("{repo}/hello.txt");
    blocking(move || fs::write(file, b"over NFS\n").unwrap()).await;
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    let git = |args: &[&'static str]| [&["-C", repo][..], &identity, args].concat();
    run_ok("git", &git(&["add", "-A"])).await;
    run_ok("git", &git(&["commit", "-q", "-m", "first commit"])).await;
    run_ok("git", &git(&["gc", "-q"])).await;
    run_ok("git", &git(&["fsck", "--strict"])).await;
    let log = run_ok("git", &git(&["log", "--oneline"])).await;
    assert!(log.contains("first commit"), "{log}");
    assert_eq!(run_ok("git", &git(&["status", "--porcelain"])).await, "");
}

async fn use_jj(repo: &str) {
    if cfg!(target_os = "linux")
        && !std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .any(|dir| dir.join("jj").is_file())
    {
        assert!(std::env::var_os("CI").is_none(), "CI needs jj");
        eprintln!("skipping jj, which is not installed");
        return;
    }
    let identity = [
        "--config",
        "user.name=Test",
        "--config",
        "user.email=t@example.com",
    ];
    run_ok("jj", &[&identity[..], &["git", "init", repo]].concat()).await;
    let file = format!("{repo}/notes.txt");
    blocking(move || fs::write(file, b"jj over NFS\n").unwrap()).await;
    let jj = |args: &[&'static str]| [&["-R", repo][..], &identity, args].concat();
    run_ok("jj", &jj(&["commit", "-m", "first change"])).await;
    let log = run_ok("jj", &jj(&["log", "--no-graph"])).await;
    assert!(log.contains("first change"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_teardown_keeps_written_data_and_ends_open_files_with_estale() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    // The file stays open, so nothing but the write-back sends its pages.
    let mut file = space.write_and_hold("open.txt", b"not synced").await;
    write_back(&space.mountpoint).await;
    space.check_written_back("open.txt", "not synced").await;

    let busy = unmount_space(&space.mountpoint, UNMOUNT_LIMIT).await;
    let busy = busy.unwrap_err().to_string();
    assert!(busy.contains("the mountpoint is busy"), "{busy}");
    let mut file = blocking(move || {
        file.write_all(b", still writable").unwrap();
        file.sync_all().unwrap();
        file
    })
    .await;

    space.server.revoke().await;
    let (mut file, failure) = blocking(move || {
        // Either call may report what the server answered.
        let written = file.write_all(b", too late");
        let failure = written.and_then(|()| file.sync_all()).unwrap_err();
        (file, failure)
    })
    .await;
    assert_eq!(failure.raw_os_error(), Some(ESTALE), "{failure}");
    let own = OwnMount {
        space: space.vfs.space_name(),
        mountpoint: &space.mountpoint,
        token: Some(space.server.export_token()),
    };
    force_unmount_space(own, UNMOUNT_LIMIT).await.unwrap();
    let read = blocking(move || {
        let started = Instant::now();
        (file.read(&mut [0; 1]), started.elapsed())
    })
    .await;
    eprintln!("a read after the forced unmount: {read:?}");
    assert!(read.0.is_err());
    let kept = space.stored("open.txt").await;
    assert_eq!(text(&kept), "not synced, still writable");
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_unmount_stores_pages_dirtied_through_a_mapping() {
    if cfg!(target_os = "linux") && !Path::new("/usr/bin/python3").exists() {
        assert!(std::env::var_os("CI").is_none(), "CI needs python3");
        eprintln!("skipping: python3, which maps the file, is not installed");
        return;
    }
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let path = space.workspace.join("mapped.bin");
    let file = path.clone();
    blocking(move || fs::write(file, vec![b'.'; 8_192]).unwrap()).await;
    let script = "import mmap, os, sys\n\
                  fd = os.open(sys.argv[1], os.O_RDWR)\n\
                  pages = mmap.mmap(fd, 8192)\n\
                  os.close(fd)\n\
                  pages[4096:4102] = b'mapped'\n\
                  os._exit(0)\n";
    run_ok("python3", &["-c", script, path.to_str().unwrap()]).await;
    unmount(&space.mountpoint).await;
    let kept = space.stored("mapped.bin").await;
    assert_eq!(kept.len(), 8_192);
    assert_eq!(&kept[4_096..4_102], b"mapped");
    space.server.shutdown().await;
}

/// Linux repeats what was put off after 5 seconds, and Apple's client waits for the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_wait_while_a_workspace_is_held_and_lose_nothing() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let mut file = space.write_and_hold("synced.txt", b"first").await;
    let cached = space
        .write_and_hold("cached.txt", b"only in the cache")
        .await;
    let new = space.workspace.join("new.txt");
    space.gate.set("dev", Writes::Held);
    let synced = tokio::spawn(blocking(move || {
        file.write_all(b", second").unwrap();
        file.sync_all().unwrap();
        file
    }));
    let created = tokio::spawn(blocking(move || fs::write(new, b"new").unwrap()));
    space.gate.wait_until_held(2).await;
    assert!(!synced.is_finished() && !created.is_finished());
    let mountpoint = space.mountpoint.clone();
    let written_back = tokio::spawn(async move { write_back(&mountpoint).await });
    space.gate.set("dev", Writes::Allowed);
    let started = Instant::now();
    let file = synced.await.unwrap();
    created.await.unwrap();
    written_back.await.unwrap();
    eprintln!("went on after {:?}", started.elapsed());
    for (name, content) in [("synced.txt", "first, second"), ("new.txt", "new")] {
        assert_eq!(text(&space.stored(name).await), content);
    }
    // No program has waited for this one.
    space
        .check_written_back("cached.txt", "only in the cache")
        .await;
    blocking(move || drop((file, cached))).await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// The server gets each `WRITE` late, so `sync` of macOS returns while most are on their way. The
/// output shows how many.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whatever_is_written_before_a_sync_is_stored() {
    const ROUNDS: usize = 3;
    const FILES: usize = 10;
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    space.tap().delay_writes(Duration::from_millis(50));
    let (mut late, mut open) = (0, Vec::new());
    for round in 0..ROUNDS {
        let names: Vec<String> = (0..FILES).map(|file| format!("{round}-{file}")).collect();
        for name in &names {
            open.push(space.write_and_hold(name, b"only in the cache").await);
        }
        write_back(&space.mountpoint).await;
        for name in names.iter().rev() {
            let is_late = space.check_written_back(name, "only in the cache").await;
            late += usize::from(is_late);
        }
    }
    eprintln!("{late} of {} files came after `sync`", ROUNDS * FILES);
    assert!(cfg!(target_os = "macos") || late == 0);
    blocking(move || drop(open)).await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// Directories below which programs copy whole trees, also into the directory itself.
const COPY_TARGETS: [&str; 6] = [
    "ws/dev",
    "repo/.git",
    "repo/.jj/repo",
    "repo/.git/objects",
    "artifacts",
    "shared",
];

/// `cp` sets the mode and the times of the directory that it copies into. On macOS 15, it does so
/// without being asked to keep them, and as `copyfile` of every release.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tree_can_be_copied_into_every_directory_of_a_space() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let root = space.mountpoint.display();
    let make = format!("cd {root}; mkdir -p repo/.jj/repo ws/dev/made/sub; echo x > ws/dev/made/f");
    run_ok("bash", &["-ec", &make]).await;
    for target in COPY_TARGETS {
        for cp in ["cp -R", "cp -Rp"] {
            let script = format!("cd {root}; {cp} ws/dev/made/. {target}/; cat {target}/f");
            assert_eq!(run_ok("bash", &["-ec", &script]).await, "x\n", "{target}");
        }
        #[cfg(target_os = "macos")]
        {
            let script = "import ctypes, sys; c = ctypes.CDLL(None, use_errno=True); \
                 r = c.copyfile(sys.argv[1].encode(), sys.argv[2].encode(), None, 4); \
                 sys.exit(r and f'errno {ctypes.get_errno()}')";
            let (from, to) = (format!("{root}/ws/dev/made"), format!("{root}/{target}"));
            run_ok("python3", &["-c", script, &from, &to]).await;
        }
    }
    for target in ["", "ws", "repo"] {
        let script = format!("cd {root}; echo x > ./{target}/f");
        let refused = run("bash", &["-ec", &script]).await;
        assert!(!refused.status.success(), "{target}");
    }
    // A mode without any right locks nobody out, whatever `cp` has taken it from.
    let script = format!(
        "cd {root}; chmod 0 ws repo repo/.git .; ls ws repo; echo y > ws/dev/after; \
         cat ws/dev/after; mkdir repo/.git/after; chmod 755 . ws repo repo/.git"
    );
    let shown = run_ok("bash", &["-ec", &script]).await;
    assert!(shown.contains("dev\n") && shown.ends_with("y\n"), "{shown}");
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// macOS keeps the attributes of a file on a mount in another file, `._<name>`, and moves and
/// removes that along with it.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extended_attributes_go_with_their_file() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let outside = space.socket_dir.path().join("file");
    fs::write(&outside, "x").unwrap();
    let outside = outside.display();
    run_ok("xattr", &["-w", "user.kleya", "kept", &outside.to_string()]).await;
    let root = space.mountpoint.display();
    run_ok("mkdir", &["-p", &format!("{root}/repo/.jj/repo")]).await;
    for target in COPY_TARGETS {
        // Apple's client would create no `._` file in a directory that it has just listed as a
        // whole, and report `EPERM` without asking the server, if it listed with `READDIRPLUS3`.
        let script = format!(
            "cd {root}/{target}; ls -lA . > {outside}.list; cp {outside} copied; xattr -p user.kleya copied; \
             mv copied moved; xattr -p user.kleya moved; test -f ._moved; test ! -e ._copied"
        );
        let shown = run_ok("bash", &["-ec", &script]).await;
        assert_eq!(shown, "kept\nkept\n", "{target}");
        if target != "artifacts" {
            let script = format!("cd {root}/{target}; rm moved; test ! -e ._moved");
            run_ok("bash", &["-ec", &script]).await;
        }
    }
    // Attributes can be set on a file of the Space, too. Git and `jj` do not see where they are.
    let script = format!(
        "cd {root}/repo/.jj/repo; mkdir own; cp {outside} own/file; \
         ls -lA own > {outside}.list; xattr -w user.other set own/file; xattr -p user.other own/file; \
         test -f own/._file; ls -A own; rm own/file; rmdir own"
    );
    let shown = run_ok("bash", &["-ec", &script]).await;
    assert_eq!(shown, "set\nfile\n");
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_can_be_used_again_right_after_a_pause() {
    let Some(space) = Served::mounted(true).await else {
        return;
    };
    let (old, new) = (space.workspace.join("old"), space.workspace.join("new"));
    let old_path = old.clone();
    blocking(move || fs::write(old_path, b"old").unwrap()).await;
    space.gate.set("dev", Writes::Refused);
    let append = |path: PathBuf| {
        move || {
            let mut file = File::options().append(true).open(path)?;
            file.write_all(b", more")?;
            file.sync_all()
        }
    };
    let (path, created) = (old.clone(), new.clone());
    let refused = blocking(append(path)).await.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ReadOnlyFilesystem, "{refused}");
    let refused = blocking(move || fs::write(created, b"new"))
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ReadOnlyFilesystem, "{refused}");
    assert_eq!(text(&space.stored("old").await), "old");

    space.gate.set("dev", Writes::Allowed);
    blocking(append(old)).await.unwrap();
    blocking(move || fs::write(new, b"new").unwrap()).await;
    assert_eq!(text(&space.stored("old").await), "old, more");
    assert_eq!(text(&space.stored("new").await), "new");
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

/// The server cannot answer on a thread that waits for a new process to start. Here that process
/// closes its copy of a file that is not stored yet, for which the kernel asks the server. It would
/// also ask if `PATH` led to a directory of the Space.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_server_that_starts_a_command_answers_what_the_command_waits_for() {
    let Some(space) = Served::mounted(false).await else {
        return;
    };
    let file = space.write_and_hold("open.txt", b"not synced").await;
    let limit = Duration::from_secs(30);
    let mountpoint = space.mountpoint.clone();
    // As in the daemon, on the thread that also serves.
    let busy = tokio::spawn(async move { unmount_space(&mountpoint, limit).await });
    let busy = tokio::time::timeout(2 * limit, busy).await;
    let busy = busy
        .expect("nothing goes on")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(busy.contains("busy"), "{busy}");
    assert_eq!(space.stored("open.txt").await, b"not synced");
    blocking(move || drop(file)).await;
    unmount(&space.mountpoint).await;
    space.server.shutdown().await;
}

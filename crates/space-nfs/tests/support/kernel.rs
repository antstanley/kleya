//! What tests need to mount a Space with the operating system's own NFS client.
//!
//! Linux needs passwordless `sudo` and `mount.nfs`. Without them tests fail in CI, and skip and
//! say so elsewhere. On macOS nothing is skipped: tests that act as another user need passwordless
//! `sudo`, and those with a disk image a temporary directory on an internal volume. Without them
//! they fail and say so.
#![allow(clippy::panic, clippy::expect_used, clippy::print_stderr)]

use super::calls::{self, status_name, told_ino, Log, Target, NO_STATUS};
use space_core::attribute_files::{is_attribute_file, is_attribute_name, ATTRIBUTE_HEAD_BYTES};
use space_nfs::{
    beside_tasks, is_space_mounted,
    proto::{mount_proc, nfs_proc, MOUNT_PROGRAM, NFS_PROGRAM},
    rpc::{read_rpc_record, write_rpc_record},
    unmount_space,
    xdr::XdrReader,
    NfsAddress,
};
use std::{
    collections::HashMap,
    fmt, fs,
    io::{ErrorKind, Read as _, Write as _},
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Child, Output, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{io::split, net::UnixListener, process::Command, sync::watch};

/// Longest time for one command or one blocking step.
pub const STEP_LIMIT: Duration = Duration::from_secs(60);
/// Longest time for one test, after which its process is ended.
const TEST_LIMIT: Duration = Duration::from_secs(240);
/// Longest time for a forced unmount. Apple's `umount -f` first tries for 10 s to reach a server.
pub const FORCE_LIMIT: Duration = Duration::from_secs(30);
/// Time for a failed test to end by itself.
const FAILED_TEST_LIMIT: Duration = Duration::from_secs(10);
/// Ends the mount at `$1` if this process is killed, for example by nextest after its limit.
/// Whoever looks at a mount without a server waits for ever.
///
/// The test says `done` when it needs nobody. Otherwise its end closes the pipe. Other processes of
/// the test may go on with the mount or make another one there, so this waits until none of its
/// group is left. If it cannot find that out, it leaves the mount alone. The mountpoint is in a
/// folder that the test has made, so nobody else has one there, and only an NFS mount is ended.
const WATCH: &str = r#"
group=$(ps -o pgid= -p "$PPID" | tr -d ' ')
read -r _ && exit 0
[ "${group:-0}" -gt 1 ] || exit 0
seconds=3600
while :; do
    # Without the folder of the test there is no mount in it. A group can outlive its test by far, for
    # example that of a shell.
    [ -d "${1%/*}" ] || exit 0
    # A test can have hundreds of watchers, so this starts no program as long as somebody is left.
    if ! kill -s 0 -- "-$group" 2> /dev/null; then
        # It also fails if those who are left belong to another user.
        groups=$(ps -A -o pgid=) || exit 0
        if echo "$groups" | awk -v group="$group" '$1 == group { left = 1 } END { exit left }'; then
            break
        fi
    fi
    [ "$seconds" -gt 0 ] || exit 0
    seconds=$((seconds - 1))
    sleep 1
done
[ -e /proc/self/mountinfo ] || exec /sbin/umount -f "$1"
rows=$(awk -v at="$1" '$5 == at && / - nfs / { print $3 }' /proc/self/mountinfo)
device=$(echo "$rows" | tail -n 1)
[ -n "$device" ] || exit 0
sudo -n sh -c 'echo 1 > "$1"' sh "/sys/fs/nfs/$device/shutdown"
exec sudo -n umount -f -l "$1"
"#;
/// Error of a file whose server says that it is gone.
#[cfg(target_os = "macos")]
pub const ESTALE: i32 = 70;
#[cfg(not(target_os = "macos"))]
pub const ESTALE: i32 = 116;

/// Whether this runs in CI, where nothing may be skipped.
fn on_ci() -> bool {
    std::env::var_os("CI").is_some()
}

/// Whether this host can mount. Only Linux may say no, and not in CI.
pub fn can_mount() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    let sudo = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .stderr(Stdio::null())
        .status();
    let helpers = ["/sbin/mount.nfs", "/usr/sbin/mount.nfs"];
    let able = sudo.is_ok_and(|status| status.success())
        && helpers.iter().any(|helper| Path::new(helper).exists());
    if !able {
        assert!(!on_ci(), "CI lacks passwordless sudo or mount.nfs");
        eprintln!("skipping: no passwordless sudo or mount.nfs");
    }
    able
}

/// Runs a step that waits for the kernel away from the server, and gives up on it at a limit.
pub async fn blocking<T: Send + 'static>(step: impl FnOnce() -> T + Send + 'static) -> T {
    let step = tokio::task::spawn_blocking(step);
    let ended = tokio::time::timeout(STEP_LIMIT, step).await;
    ended.expect("a step waits for the kernel").unwrap()
}

/// Run a command within [`STEP_LIMIT`].
pub async fn run(program: &str, args: &[&str]) -> Output {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = async { beside_tasks(|| command.spawn())?.wait_with_output().await };
    let ended = tokio::time::timeout(STEP_LIMIT, output).await;
    let Ok(output) = ended else {
        panic!("{program} {args:?} does not end");
    };
    let output = output.unwrap_or_else(|err| panic!("{program} cannot be run: {err}"));
    assert!(
        program != "sudo" || !is_password_wanted(&output.stderr),
        "this test acts as another user, for which it needs `sudo` without a password on this \
         machine, see CONTRIBUTING.md: {output:?}"
    );
    output
}

/// Whether `sudo -n` ran nothing, because it would have to ask for a password.
pub fn is_password_wanted(stderr: &[u8]) -> bool {
    text(stderr).lines().any(|line| {
        line.starts_with("sudo: ") && line.contains("password") && line.contains("required")
    })
}

/// Run a command that must succeed, and return its output.
pub async fn run_ok(program: &str, args: &[&str]) -> String {
    let output = run(program, args).await;
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(
        output.status.success(),
        "{program} {args:?} failed ({}):\nstdout: {stdout}\nstderr: {stderr}",
        output.status
    );
    stdout
}

/// Run a shell script with `path` as `$1`, as another user.
pub async fn run_as(user: &str, script: &str, path: &Path) -> Output {
    let path = path.to_str().unwrap();
    let args = ["-n", "-u", user, "bash", "-c", script, "bash", path];
    run("sudo", &args).await
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Start [`WATCH`] in a process group of its own, so that it outlives the one of the test.
fn watch(mountpoint: &Path) -> Child {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", WATCH, "sh"]).arg(mountpoint);
    command.current_dir("/").process_group(0);
    // Nextest waits for whoever has the output of a test.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    command.stdin(Stdio::piped()).spawn().unwrap()
}

/// Forces the unmount when a test ends, and ends the process if the test takes too long. If the
/// process is killed, a watcher does it.
///
/// A process that waits for a server which is gone cannot be left to end by itself.
pub struct MountGuard {
    mountpoint: PathBuf,
    /// The watching thread stops once this is dropped.
    finished: Option<mpsc::Sender<()>>,
    watcher: Child,
}

impl MountGuard {
    pub fn new(mountpoint: &Path) -> Self {
        Self::with_limit(mountpoint, TEST_LIMIT)
    }

    /// For a test that may take until `limit`.
    pub fn with_limit(mountpoint: &Path, limit: Duration) -> Self {
        let (finished, watched) = mpsc::channel::<()>();
        let watched_mountpoint = mountpoint.to_path_buf();
        std::thread::spawn(move || {
            if watched.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                eprintln!("the test did not end within {limit:?}");
                show_mounts();
                calls::show_all();
                force_unmount(&watched_mountpoint);
                std::process::exit(101);
            }
        });
        Self {
            mountpoint: mountpoint.to_path_buf(),
            finished: Some(finished),
            watcher: watch(mountpoint),
        }
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            show_mounts();
            calls::show_all();
            std::mem::forget(self.finished.take());
            let started = Instant::now();
            force_unmount(&self.mountpoint);
            eprintln!("the forced unmount took {:?}", started.elapsed());
            // Threads that the panic left behind may wait for a server that is gone.
            std::thread::spawn(|| {
                std::thread::sleep(FAILED_TEST_LIMIT);
                eprintln!("the failed test does not end by itself");
                std::process::exit(101);
            });
            return;
        }
        force_unmount(&self.mountpoint);
        let mut watched = self.watcher.stdin.take().unwrap();
        if watched.write_all(b"done\n").is_ok() {
            let _ = self.watcher.wait();
        }
    }
}

/// The names in a directory without the files in which macOS keeps attributes, in order.
///
/// macOS makes one beside almost every file on a mount, and removes it with the file.
pub fn names_without_attributes(dir: &Path) -> Vec<String> {
    let names = fs::read_dir(dir).unwrap();
    let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let mut names: Vec<String> = names
        .filter(|name| !keeps_attributes(&dir.join(name)))
        .collect();
    names.sort_unstable();
    names
}

/// Whether macOS keeps attributes in a file, or has just removed it with the file they belong to.
pub fn keeps_attributes(path: &Path) -> bool {
    let name = path.file_name().unwrap().to_str().unwrap();
    if !is_attribute_name(name) {
        return false;
    }
    let mut head = Vec::new();
    let file = fs::File::open(path);
    let read = file.and_then(|file| {
        let limit = u64::try_from(ATTRIBUTE_HEAD_BYTES).unwrap();
        file.take(limit).read_to_end(&mut head)
    });
    match read {
        Ok(_) => is_attribute_file(name, &head),
        Err(err) => err.kind() == ErrorKind::NotFound,
    }
}

/// Unmount whatever is there, within [`FORCE_LIMIT`].
fn force_unmount(mountpoint: &Path) {
    #[cfg(target_os = "linux")]
    refuse_calls(mountpoint);
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("/sbin/umount");
        command.arg("-f");
        command
    } else {
        let mut command = std::process::Command::new("sudo");
        command.args(["-n", "umount", "-f", "-l"]);
        command
    };
    command.arg(mountpoint).stdin(Stdio::null());
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let started = Instant::now();
    while started.elapsed() < FORCE_LIMIT {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
}

/// Have Linux refuse all calls of the mount, so that no program waits for its server for ever.
#[cfg(target_os = "linux")]
fn refuse_calls(mountpoint: &Path) {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let at = mountpoint.to_str().unwrap();
    let rows = table.lines().filter(|row| row.contains(" - nfs "));
    let mut fields = rows.map(|row| row.split(' ').collect::<Vec<_>>());
    let Some(row) = fields.find(|fields| fields[4] == at) else {
        return;
    };
    let switch = format!("/sys/fs/nfs/{}/shutdown", row[2]);
    let mut command = std::process::Command::new("sudo");
    let command = command.args(["-n", "sh", "-c", "echo 1 > \"$1\"", "sh", &switch]);
    let _ = command.stderr(Stdio::null()).status();
}

fn show_mounts() {
    if let Ok(table) = std::process::Command::new("mount").output() {
        let table = text(&table.stdout);
        let rows = table.lines().filter(|row| row.contains("nfs"));
        eprintln!("NFS mounts: {:#?}", rows.collect::<Vec<_>>());
    }
}

/// What is mounted on this host. Listing it can take long on a busy machine.
pub async fn mount_table() -> String {
    run_ok("mount", &[]).await
}

/// Unmount without force, which must work.
pub async fn unmount(mountpoint: &Path) {
    unmount_space(mountpoint, Duration::from_secs(10))
        .await
        .unwrap();
    // It also says yes if a busy machine takes too long to list its mounts.
    let started = Instant::now();
    while is_space_mounted(mountpoint).await {
        assert!(started.elapsed() < Duration::from_secs(60), "still mounted");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One thing that the kernel's client did.
#[derive(Clone, PartialEq, Eq)]
pub enum Seen {
    /// Uid of the connecting socket, where the socket itself tells it.
    Connected(Option<u32>),
    Closed,
    Call {
        prog: u32,
        proc_num: u32,
        /// Uid in the `AUTH_SYS` credential.
        uid: Option<u32>,
        range: Option<Range>,
        target: Option<Target>,
    },
    Reply {
        prog: u32,
        proc_num: u32,
        /// Uid in the call that is answered.
        uid: Option<u32>,
        status: Option<u32>,
        range: Option<Range>,
        target: Option<Target>,
        /// Time from the call to the reply.
        took: Duration,
    },
}

const NFS_PROCEDURES: [&str; 22] = [
    "NULL",
    "GETATTR",
    "SETATTR",
    "LOOKUP",
    "ACCESS",
    "READLINK",
    "READ",
    "WRITE",
    "CREATE",
    "MKDIR",
    "SYMLINK",
    "MKNOD",
    "REMOVE",
    "RMDIR",
    "RENAME",
    "LINK",
    "READDIR",
    "READDIRPLUS",
    "FSSTAT",
    "FSINFO",
    "PATHCONF",
    "COMMIT",
];

pub fn procedure(prog: u32, proc_num: u32) -> String {
    let known = NFS_PROCEDURES.get(proc_num as usize);
    match (prog, known) {
        (NFS_PROGRAM, Some(name)) => (*name).to_owned(),
        (MOUNT_PROGRAM, _) => format!("mount procedure {proc_num}"),
        _ => format!("program {prog} procedure {proc_num}"),
    }
}

/// What a `WRITE` or `COMMIT` is about. A `COMMIT` of 0 bytes covers the rest of the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// Inode number, with which the server begins each file handle.
    pub ino: u64,
    pub offset: u64,
    pub count: u32,
}

impl Range {
    fn of(proc_num: u32, args: &mut XdrReader<'_>) -> Option<Self> {
        if ![nfs_proc::WRITE, nfs_proc::COMMIT].contains(&proc_num) {
            return None;
        }
        let handle = args.read_opaque(64).ok()?;
        Some(Self {
            ino: u64::from_be_bytes(*handle.first_chunk()?),
            offset: args.read_u64().ok()?,
            count: args.read_u32().ok()?,
        })
    }

    /// First byte after it.
    pub fn end(&self) -> u64 {
        self.offset + u64::from(self.count)
    }
}

impl fmt::Debug for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "inode {}, {}..{}", self.ino, self.offset, self.end())
    }
}

fn write_target(
    f: &mut fmt::Formatter<'_>,
    range: Option<&Range>,
    target: Option<&Target>,
) -> fmt::Result {
    if let Some(range) = range {
        return write!(f, ", {range:?}");
    }
    let Some(target) = target else {
        return Ok(());
    };
    write!(f, ", inode {}", target.ino)?;
    target
        .names
        .iter()
        .try_for_each(|name| write!(f, " {name:?}"))
}

impl fmt::Debug for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected(uid) => write!(f, "connected, socket of uid {uid:?}"),
            Self::Closed => write!(f, "closed"),
            Self::Call {
                prog,
                proc_num,
                uid,
                range,
                target,
            } => {
                write!(f, "{} by uid {uid:?}", procedure(*prog, *proc_num))?;
                write_target(f, range.as_ref(), target.as_ref())
            }
            Self::Reply {
                prog,
                proc_num,
                status,
                range,
                target,
                took,
                ..
            } => {
                let status = status.map_or_else(|| NO_STATUS.to_owned(), status_name);
                write!(f, "  {} -> {status}", procedure(*prog, *proc_num))?;
                write_target(f, range.as_ref(), target.as_ref())?;
                write!(f, ", after {:.1} ms", took.as_secs_f64() * 1_000.0)
            }
        }
    }
}

/// Stands between the kernel's client and the server, and records what passes.
///
/// It connects to the server as the owner, so it does not show whom the server admits.
pub struct Tap {
    pub address: NfsAddress,
    log: Arc<Log>,
    cut: watch::Sender<u32>,
    write_delay_ms: Arc<AtomicU64>,
}

impl Tap {
    /// Listen on the same kind of endpoint as `server`. A socket is put into `dir`.
    pub fn start(dir: &Path, server: &NfsAddress) -> Self {
        let (link, log, cut) = Link::to(server);
        let write_delay_ms = Arc::clone(&link.write_delay_ms);
        let address = match server {
            #[cfg(target_os = "linux")]
            NfsAddress::Tcp(_) => NfsAddress::Tcp(link.listen_on(0)),
            NfsAddress::Unix(_) => {
                let path = dir.join("tap.sock");
                let listener = UnixListener::bind(&path).unwrap();
                tokio::spawn(async move {
                    while let Ok((client, _)) = listener.accept().await {
                        let uid = client.peer_cred().unwrap().uid();
                        tokio::spawn(link.clone().carry(client, Some(uid)));
                    }
                });
                NfsAddress::Unix(path)
            }
        };
        Self {
            address,
            log,
            cut,
            write_delay_ms,
        }
    }

    /// Listen on a port that an earlier server had.
    #[cfg(target_os = "linux")]
    pub fn on_port(port: u16, server: &NfsAddress) -> Self {
        assert_ne!(port, 0);
        let (link, log, cut) = Link::to(server);
        let write_delay_ms = Arc::clone(&link.write_delay_ms);
        let address = NfsAddress::Tcp(link.listen_on(port));
        Self {
            address,
            log,
            cut,
            write_delay_ms,
        }
    }

    /// Let the server get each `WRITE` from now on only after `delay`, as if it were busy.
    pub fn delay_writes(&self, delay: Duration) {
        let delay = u64::try_from(delay.as_millis()).unwrap();
        self.write_delay_ms.store(delay, Ordering::Relaxed);
    }

    /// Time on the clock of the recorded events.
    pub fn now(&self) -> Duration {
        self.log.started.elapsed()
    }

    pub fn timed(&self) -> Vec<(Duration, Seen)> {
        self.log.timed()
    }

    /// Everything that was seen so far.
    pub fn seen(&self) -> Vec<Seen> {
        self.timed().into_iter().map(|(_, seen)| seen).collect()
    }

    pub fn mnt_calls(&self) -> usize {
        let is_mnt = |seen: &Seen| match seen {
            Seen::Call { prog, proc_num, .. } => {
                *prog == MOUNT_PROGRAM && *proc_num == mount_proc::MNT
            }
            _ => false,
        };
        self.seen().iter().filter(|seen| is_mnt(seen)).count()
    }

    /// Uids of the sockets that have connected.
    pub fn connections(&self) -> Vec<Option<u32>> {
        let connected = |seen: Seen| match seen {
            Seen::Connected(uid) => Some(uid),
            _ => None,
        };
        self.seen().into_iter().filter_map(connected).collect()
    }

    /// Uid and status of every answered `WRITE` and `COMMIT`.
    pub fn stored(&self) -> Vec<(Option<u32>, Option<u32>)> {
        let procedures = [nfs_proc::WRITE, nfs_proc::COMMIT];
        let stored = |seen: Seen| match seen {
            Seen::Reply {
                prog: NFS_PROGRAM,
                proc_num,
                uid,
                status,
                ..
            } if procedures.contains(&proc_num) => Some((uid, status)),
            _ => None,
        };
        self.seen().into_iter().filter_map(stored).collect()
    }

    /// Every `WRITE` of a file: when it was sent, and what of it.
    pub fn writes_of(&self, file: u64) -> Vec<(Duration, Range)> {
        let sent = |(at, seen)| match seen {
            Seen::Call {
                proc_num: nfs_proc::WRITE,
                range: Some(range),
                ..
            } if range.ino == file => Some((at, range)),
            _ => None,
        };
        self.timed().into_iter().filter_map(sent).collect()
    }

    /// First byte of a file after all that the client was told is written.
    pub fn answered_end_of(&self, file: u64) -> u64 {
        let answered = |seen| match seen {
            Seen::Reply {
                proc_num: nfs_proc::WRITE,
                status: Some(0),
                range: Some(range),
                ..
            } if range.ino == file => Some(range.end()),
            _ => None,
        };
        let ends = self.seen().into_iter().filter_map(answered);
        ends.max().unwrap_or(0)
    }

    /// Close every connection.
    pub fn cut(&self) {
        self.cut.send_modify(|cuts| *cuts += 1);
    }
}

#[derive(Clone)]
struct Link {
    server: NfsAddress,
    log: Arc<Log>,
    cut: watch::Receiver<u32>,
    write_delay_ms: Arc<AtomicU64>,
}

impl Link {
    fn to(server: &NfsAddress) -> (Self, Arc<Log>, watch::Sender<u32>) {
        let log = Log::new();
        let (cut, watched) = watch::channel(0);
        let link = Self {
            server: server.clone(),
            log: Arc::clone(&log),
            cut: watched,
            write_delay_ms: Arc::default(),
        };
        (link, log, cut)
    }

    #[cfg(target_os = "linux")]
    fn listen_on(self, port: u16) -> std::net::SocketAddrV4 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("not an IPv4 address");
        };
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                client.set_nodelay(true).unwrap();
                tokio::spawn(self.clone().carry(client, None));
            }
        });
        address
    }

    fn note_reply(&self, took: Duration, call: Seen, record: &[u8]) {
        let Seen::Call {
            prog,
            proc_num,
            uid,
            range,
            target,
        } = call
        else {
            return;
        };
        let result = read_result(record);
        let status = result.as_ref().map(|(status, _)| *status);
        let name = target.as_ref().and_then(|target| target.names.first());
        if let (NFS_PROGRAM, Some(name), Some((0, result))) = (prog, name, result) {
            if let Some(ino) = told_ino(proc_num, result) {
                self.log.note_name(ino, name);
            }
        }
        self.log.note(Seen::Reply {
            prog,
            proc_num,
            uid,
            status,
            range,
            target,
            took,
        });
    }

    async fn carry(mut self, client: impl super::Stream, uid: Option<u32>) {
        self.cut.mark_unchanged();
        self.log.note(Seen::Connected(uid));
        let server = super::RpcClient::connect(&self.server).await.stream;
        let (mut from_client, mut to_client) = split(client);
        let (mut from_server, mut to_server) = split(server);
        let calls = Mutex::new(HashMap::new());
        let up = async {
            while let Ok(Some(record)) = read_rpc_record(&mut from_client).await {
                if let Some((xid, call)) = read_call(&record) {
                    let asked = (Instant::now(), call.clone());
                    calls.lock().unwrap().insert(xid, asked);
                    let is_write = matches!(
                        call,
                        Seen::Call {
                            prog: NFS_PROGRAM,
                            proc_num: nfs_proc::WRITE,
                            ..
                        }
                    );
                    self.log.note(call);
                    let delay = self.write_delay_ms.load(Ordering::Relaxed);
                    if is_write && delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
                if write_rpc_record(&mut to_server, &record).await.is_err() {
                    return;
                }
            }
        };
        let down = async {
            while let Ok(Some(record)) = read_rpc_record(&mut from_server).await {
                let xid = record.first_chunk().map(|xid| u32::from_be_bytes(*xid));
                let call = xid.and_then(|xid| calls.lock().unwrap().remove(&xid));
                if let Some((asked, call)) = call {
                    self.note_reply(asked.elapsed(), call, &record);
                }
                if write_rpc_record(&mut to_client, &record).await.is_err() {
                    return;
                }
            }
        };
        let mut cut = self.cut.clone();
        tokio::select! {
            () = up => {}
            () = down => {}
            _ = cut.changed() => {}
        }
        self.log.note(Seen::Closed);
    }
}

fn read_call(record: &[u8]) -> Option<(u32, Seen)> {
    let mut r = XdrReader::new(record);
    let xid = r.read_u32().ok()?;
    let (_call, _rpc_version) = (r.read_u32().ok()?, r.read_u32().ok()?);
    let (prog, _version) = (r.read_u32().ok()?, r.read_u32().ok()?);
    let proc_num = r.read_u32().ok()?;
    let flavor = r.read_u32().ok()?;
    let body = r.read_opaque(400).ok()?;
    let uid = (flavor == 1).then(|| {
        let mut r = XdrReader::new(&body);
        let (_stamp, _host) = (r.read_u32().ok()?, r.read_opaque(255).ok()?);
        r.read_u32().ok()
    });
    let _verifier = (r.read_u32().ok()?, r.read_opaque(400).ok()?);
    let is_nfs = prog == NFS_PROGRAM;
    let args = &record[record.len() - r.remaining()..];
    let target = is_nfs.then(|| Target::of(proc_num, XdrReader::new(args)));
    let call = Seen::Call {
        prog,
        proc_num,
        uid: uid.flatten(),
        range: is_nfs.then(|| Range::of(proc_num, &mut r)).flatten(),
        target: target.flatten(),
    };
    Some((xid, call))
}

/// The status of an accepted call, which is the first word of its result, and what follows it.
fn read_result(record: &[u8]) -> Option<(u32, XdrReader<'_>)> {
    let mut r = XdrReader::new(record);
    let (_xid, _reply) = (r.read_u32().ok()?, r.read_u32().ok()?);
    let denied = r.read_u32().ok()?;
    if denied != 0 {
        return None;
    }
    let (_flavor, _verifier) = (r.read_u32().ok()?, r.read_opaque(400).ok()?);
    let _accepted = r.read_u32().ok()?;
    Some((r.read_u32().ok()?, r))
}

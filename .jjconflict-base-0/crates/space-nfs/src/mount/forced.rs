//! Taking a mount away while programs use it, so that none of them waits for ever.
//!
//! On Linux, a single `umount -f -l` ends only the calls that are under way. A program that gets
//! an error from it closes its file, for which the kernel asks the server again. That program
//! cannot be ended any more, and every `sync` on the host waits with it. So the kernel is first
//! told to refuse all calls of the mount. Where it cannot be, the calls are ended several times.
//!
//! `umount -f` of macOS ends the later calls too. If the server is gone, it takes 10 s.

use super::{
    io_error, read_mount_table, resolve_mountpoint, rows_at, run_command, unmount_command,
};
use crate::limits::{FORCE_PAUSE_MS, SERVER_PROBE_TIMEOUT_MS};
#[cfg(target_os = "linux")]
use crate::{
    limits::{
        FORCE_ATTEMPTS_MAX, OS_COMMAND_KILL_TIMEOUT_MS, STUCK_MOUNT_POLL_MS, STUCK_MOUNT_SETTLE_MS,
    },
    mount::{privileged, run_with_input},
    tasks::beside_tasks,
};
use space_core::{model::SpaceName, Result, SpaceError};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{fs, process::Stdio};
#[cfg(target_os = "linux")]
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Instant};

/// Volumes of the kernel's NFS client, one in each row: version, address, port and device.
#[cfg(target_os = "linux")]
const VOLUMES: &str = "/proc/fs/nfsfs/volumes";

/// Mount of a Space that is to be taken away by force.
#[derive(Debug, Clone, Copy)]
pub struct OwnMount<'a> {
    /// Name of the Space.
    pub space: &'a SpaceName,
    /// Where it is mounted.
    pub mountpoint: &'a Path,
    /// Export token of its server, which the caller runs. Without one, the server must be gone.
    pub token: Option<&'a str>,
}

/// Mount that no path leads to any more, while programs still use its files. The kernel waits for
/// a server that is gone whenever one of them needs an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckMount {
    mountpoint: PathBuf,
    entry: Entry,
}

impl StuckMount {
    /// Whether programs still use it.
    #[must_use]
    pub fn is_in_use(&self) -> bool {
        self.entry.is_in_use()
    }
}

impl fmt::Display for StuckMount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "programs still use files of the mount that was removed from '{}', and they and every \
             `sync` on this host can hang until ",
            self.mountpoint.display()
        )?;
        match self.entry.refuse_command() {
            Some(command) => write!(f, "you run `{command}`"),
            None => f.write_str("the host is restarted"),
        }
    }
}

/// Take `mount` away within `limit`, although programs use it.
///
/// Returns what may still make programs wait. Succeeds as well if the mount is gone already.
/// Whatever else is mounted there stays, and so does a mount whose server is not the caller's and
/// still runs.
pub async fn force_unmount_space(
    mount: OwnMount<'_>,
    limit: Duration,
) -> Result<Option<StuckMount>> {
    assert!(!limit.is_zero());
    let deadline = Instant::now() + limit;
    let Some((mountpoint, entry)) = find(mount, limit / 2).await? else {
        return Ok(None);
    };
    if mount.token.is_none() {
        if entry.has_server().await {
            return Err(io_error(&format!(
                "the earlier mount of space '{}' at '{}' is not removed by force, because a \
                 program still answers at the address of its server; if that is not \
                 'kleya-spaced', remove the mount with: {}",
                mount.space,
                mountpoint.display(),
                command_for(Some(&entry), &mountpoint)
            )));
        }
        // The kernel gives the number of its device to another mount once this one is gone.
        let now = find(mount, left_until(deadline)?).await?;
        if !now.is_some_and(|(_, now)| now == entry) {
            return Err(io_error("the mount has changed while it was looked at"));
        }
    }
    let is_refusing = end_calls(mount, &entry, deadline).await;
    let removed = remove(mount, &entry, deadline).await;
    removed.map_err(|err| {
        let command = command_for(Some(&entry), &mountpoint);
        let why = match err {
            SpaceError::Io(err) => err.to_string(),
            other => other.to_string(),
        };
        io_error(&format!("{why}; remove the mount with: {command}"))
    })?;
    let stuck = StuckMount { mountpoint, entry };
    Ok((!is_refusing && stuck.entry.stays_in_use().await).then_some(stuck))
}

/// Unmount `entry`, again and again until it is gone. What was mounted before it stays.
async fn remove(mount: OwnMount<'_>, entry: &Entry, deadline: Instant) -> Result<()> {
    let mut failure = None;
    // Asked again each time, so that nothing below it is unmounted as well.
    while let Some((mountpoint, found)) = find(mount, left_until(deadline)?).await? {
        if found != *entry {
            return Err(io_error("another mount of the Space is below it"));
        }
        if let Some(failure) = failure.take() {
            if Instant::now() + Duration::from_millis(FORCE_PAUSE_MS) >= deadline {
                return Err(io_error(&format!("forced NFSv3 unmount {failure}")));
            }
            sleep(Duration::from_millis(FORCE_PAUSE_MS)).await;
        }
        let mut command = unmount_command(&mountpoint, true)?;
        failure = run_command(&mut command, left_until(deadline)?).await.err();
    }
    Ok(())
}

/// What a user has to run to remove the mount in this row of the mount table.
pub(super) fn removal_command(row: &str, path: &Path) -> String {
    command_for(Entry::read(row, path).as_ref(), path)
}

fn command_for(entry: Option<&Entry>, path: &Path) -> String {
    // As one word of a shell, whatever is in it.
    let at = path.display().to_string().replace('\'', r"'\''");
    if cfg!(not(target_os = "linux")) {
        return format!("umount -f '{at}'");
    }
    let refuse = entry.and_then(Entry::refuse_command);
    let refuse = refuse.map_or_else(String::new, |command| format!("{command}; "));
    format!("{refuse}sudo umount -f -l '{at}'")
}

/// Time that is left, or an error if there is none.
fn left_until(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io_error("the mount was not removed by force in time"));
    }
    Ok(left)
}

/// Path and table entry of `mount`, or `None` if it is gone.
async fn find(mount: OwnMount<'_>, limit: Duration) -> Result<Option<(PathBuf, Entry)>> {
    let table = read_mount_table(limit).await;
    let table = table.ok_or_else(|| io_error("the mount table cannot be read"))?;
    let path = resolve_mountpoint(mount.mountpoint, &table);
    let rows: Vec<&str> = rows_at(&table, &path).collect();
    let is_own = |row: &&str| source(row, &path).is_some_and(|found| mount.has_source(found));
    // The last one hides the others, and is the one that is unmounted.
    let Some(row) = rows.last().filter(|row| is_own(row)) else {
        if rows.iter().any(is_own) {
            return Err(io_error(&format!(
                "something else is mounted over the Space at '{}'",
                path.display()
            )));
        }
        return Ok(None);
    };
    let entry = Entry::read(row, &path);
    let entry = entry.ok_or_else(|| io_error("the mount table has an unknown format"))?;
    Ok(Some((path, entry)))
}

/// What is mounted at `path` according to a row of the mount table: `<server>:/<space>/<token>`.
fn source<'a>(row: &'a str, path: &Path) -> Option<&'a str> {
    if cfg!(target_os = "linux") {
        let mut fields = row.split_once(" - ")?.1.split(' ');
        return fields.next()?.starts_with("nfs").then(|| fields.next())?;
    }
    Some(row.split_once(&format!(" on {} (", path.display()))?.0)
}

impl OwnMount<'_> {
    fn has_source(&self, source: &str) -> bool {
        let Some((server, export)) = source.rsplit_once(":/") else {
            return false;
        };
        let Some((space, token)) = export.split_once('/') else {
            return false;
        };
        // A file server on the network can export a directory of the same name.
        let is_local = cfg!(not(target_os = "linux")) || server == "127.0.0.1";
        is_local && space == self.space.as_str() && self.token.is_none_or(|own| own == token)
    }
}

/// Whether a server took the connection. It counts as running if that cannot be told.
fn is_running<T>(
    connected: std::result::Result<io::Result<T>, tokio::time::error::Elapsed>,
) -> bool {
    let gone = [io::ErrorKind::ConnectionRefused, io::ErrorKind::NotFound];
    !matches!(connected, Ok(Err(err)) if gone.contains(&err.kind()))
}

/// What the mount table of Linux says of a mount.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Device number `<major>:<minor>`, which no other mount has while this one is used.
    device: String,
    port: u16,
}

#[cfg(target_os = "linux")]
impl Entry {
    /// Read a row of `/proc/self/mountinfo`.
    fn read(row: &str, _path: &Path) -> Option<Self> {
        let device = row.split(' ').nth(2)?;
        // It becomes part of a path.
        let (major, minor) = device.split_once(':')?;
        let _: (u32, u32) = (major.parse().ok()?, minor.parse().ok()?);
        let mut options = row.rsplit(' ').next()?.split(',');
        let port = options.find_map(|option| option.strip_prefix("port="))?;
        Some(Self {
            device: device.to_owned(),
            port: port.parse().ok()?,
        })
    }

    async fn has_server(&self) -> bool {
        let limit = Duration::from_millis(SERVER_PROBE_TIMEOUT_MS);
        let address = (std::net::Ipv4Addr::LOCALHOST, self.port);
        let connected = timeout(limit, tokio::net::TcpStream::connect(address)).await;
        // On Linux, a socket can connect to itself if it happens to get the same port.
        let is_own = matches!(
            &connected,
            Ok(Ok(stream)) if stream.local_addr().ok() == stream.peer_addr().ok()
        );
        !is_own && is_running(connected)
    }

    /// File that makes the kernel refuse all calls of the mount. Linux has it since 6.5.
    fn switch(&self) -> PathBuf {
        PathBuf::from(format!("/sys/fs/nfs/{}/shutdown", self.device))
    }

    fn refuse_command(&self) -> Option<String> {
        let switch = self.switch();
        let command = || format!("echo 1 | sudo tee {}", switch.display());
        switch.exists().then(command)
    }

    /// Make every call fail from now on. Says no if this user or the kernel cannot do that.
    async fn refuse_calls(&self, limit: Duration) -> bool {
        let switch = self.switch();
        if !switch.exists() {
            return false;
        }
        let mut command = privileged("tee");
        command.arg(&switch);
        run_with_input(&mut command, b"1\n", limit).await.is_ok()
    }

    fn is_in_use(&self) -> bool {
        let volumes = fs::read_to_string(VOLUMES).unwrap_or_default();
        volumes.lines().any(|row| self.is_volume(row))
    }

    fn is_volume(&self, row: &str) -> bool {
        let mut fields = row.split_whitespace().skip(2);
        let port = fields.next().map(|port| u16::from_str_radix(port, 16));
        port == Some(Ok(self.port)) && fields.next() == Some(self.device.as_str())
    }

    /// Whether programs go on using it. One that got an error needs a moment to close its files.
    async fn stays_in_use(&self) -> bool {
        const { assert!(STUCK_MOUNT_POLL_MS < STUCK_MOUNT_SETTLE_MS) };
        for _ in 0..STUCK_MOUNT_SETTLE_MS / STUCK_MOUNT_POLL_MS {
            if !self.is_in_use() {
                return false;
            }
            sleep(Duration::from_millis(STUCK_MOUNT_POLL_MS)).await;
        }
        self.is_in_use()
    }
}

/// End the calls that wait. Returns whether all later ones fail as well.
#[cfg(target_os = "linux")]
async fn end_calls(mount: OwnMount<'_>, entry: &Entry, deadline: Instant) -> bool {
    let half = deadline.saturating_duration_since(Instant::now()) / 2;
    if entry.refuse_calls(half).await {
        return true;
    }
    // A round ends only what is under way, so the kernel first has to begin to send what it has.
    // Ending that makes it give the data up. It needs no path for this, which it might have to ask
    // the server for. `sync` is ended with this function.
    let mut syncing = start_sync();
    for _ in 0..FORCE_ATTEMPTS_MAX {
        sleep(Duration::from_millis(FORCE_PAUSE_MS)).await;
        if syncing.as_mut().is_some_and(has_ended) {
            break;
        }
        let half = deadline.saturating_duration_since(Instant::now()) / 2;
        let Ok(Some((mountpoint, _))) = find(mount, half).await else {
            break;
        };
        let mut command = privileged("umount");
        command.arg("-f").arg(mountpoint);
        let kill_limit = Duration::from_millis(OS_COMMAND_KILL_TIMEOUT_MS);
        if half <= kill_limit || run_command(&mut command, half).await.is_ok() {
            break;
        }
    }
    false
}

/// Have the kernel send all that it has, in a process of its own that may wait for the server.
#[cfg(target_os = "linux")]
fn start_sync() -> Option<Child> {
    let mut command = Command::new("sync");
    let command = command.stdin(Stdio::null()).stdout(Stdio::null());
    let command = command.stderr(Stdio::null()).current_dir("/");
    beside_tasks(|| command.kill_on_drop(true).spawn()).ok()
}

/// Whether nothing is left to send.
#[cfg(target_os = "linux")]
fn has_ended(syncing: &mut Child) -> bool {
    matches!(syncing.try_wait(), Ok(Some(_)))
}

/// What the mount table of macOS says of a mount.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    socket: PathBuf,
}

#[cfg(not(target_os = "linux"))]
impl Entry {
    /// Read a row that `mount` prints: `<socket>:/<space>/<token> on <path> (nfs, ...)`, in which
    /// the socket has angle brackets.
    fn read(row: &str, path: &Path) -> Option<Self> {
        let (socket, _) = source(row, path)?.rsplit_once(":/")?;
        let socket = socket.strip_prefix('<')?.strip_suffix('>')?;
        Some(Self {
            socket: PathBuf::from(socket),
        })
    }

    async fn has_server(&self) -> bool {
        let limit = Duration::from_millis(SERVER_PROBE_TIMEOUT_MS);
        is_running(timeout(limit, tokio::net::UnixStream::connect(&self.socket)).await)
    }

    #[allow(clippy::unused_self)] // Linux needs it.
    const fn refuse_command(&self) -> Option<String> {
        None
    }

    /// Files of a mount that macOS has removed by force fail at once.
    #[allow(clippy::unused_self)] // Linux needs it.
    const fn is_in_use(&self) -> bool {
        false
    }

    // The second name is that of the lint for functions in an `impl`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // Linux waits.
    async fn stays_in_use(&self) -> bool {
        self.is_in_use()
    }
}

/// The unmount itself ends all calls.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async)] // Linux waits.
async fn end_calls(_mount: OwnMount<'_>, _entry: &Entry, _deadline: Instant) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    const ROW: &str = "612 29 0:57 / /home/me/work rw,nosuid,nodev,relatime shared:9 - nfs \
                       127.0.0.1:/alpha/00ff rw,vers=3,rsize=65536,hard,proto=tcp,port=38617,\
                       timeo=600,mountaddr=127.0.0.1,mountport=38617,local_lock=all";
    #[cfg(not(target_os = "linux"))]
    const ROW: &str =
        "</Users/me/.kleya/nfs/alpha.sock>:/alpha/00ff on /home/me/work (nfs, nodev, \
                       nosuid, nobrowse, mounted by me)";

    fn is_own(row: &str, space: &str, token: Option<&str>) -> bool {
        let space = SpaceName::new(space).unwrap();
        let mountpoint = Path::new("/home/me/work");
        let own = OwnMount {
            space: &space,
            mountpoint,
            token,
        };
        source(row, mountpoint).is_some_and(|source| own.has_source(source))
    }

    #[test]
    fn only_a_mount_of_the_same_space_and_server_is_its_own() {
        assert!(is_own(ROW, "alpha", None));
        assert!(is_own(ROW, "alpha", Some("00ff")));
        for (space, token) in [
            ("alph", None),
            ("alphab", None),
            ("beta", Some("00ff")),
            ("alpha", Some("00f")),
            ("alpha", Some("00ff0")),
        ] {
            assert!(!is_own(ROW, space, token), "{space} {token:?}");
        }
        assert!(!is_own("", "alpha", None));
        let without_token = ROW.replace("/alpha/00ff", "/alpha");
        assert!(!is_own(&without_token, "alpha", None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_mount_of_a_file_server_is_not_its_own() {
        for server in ["nas.example", "127.0.0.10", "10.0.0.1", "[::1]"] {
            let row = ROW.replace(" 127.0.0.1:/", &format!(" {server}:/"));
            assert_ne!(row, ROW);
            assert!(!is_own(&row, "alpha", None), "{server}");
        }
    }

    #[test]
    fn a_command_for_the_user_names_the_path_as_one_word() {
        let command = removal_command("", Path::new("/home/me/my work's"));
        assert!(
            command.ends_with(r"umount -f -l '/home/me/my work'\''s'")
                || command == r"umount -f '/home/me/my work'\''s'",
            "{command}"
        );
        assert_eq!(command.starts_with("sudo"), cfg!(target_os = "linux"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_nfs_mounts_have_a_server() {
        for other in ["- tmpfs ", "- ext4 ", "- fuse.nfs "] {
            assert!(!is_own(&ROW.replace("- nfs ", other), "alpha", None));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_row_that_names_no_device_or_port_is_not_used() {
        let read = |row: &str| Entry::read(row, Path::new("/home/me/work"));
        let entry = read(ROW).unwrap();
        assert_eq!((entry.device.as_str(), entry.port), ("0:57", 38_617));
        assert_eq!(entry.switch(), Path::new("/sys/fs/nfs/0:57/shutdown"));
        for device in ["57", "0:", ":57", "0:57/..", "0:../57", "0:-1", "0:5:7"] {
            assert_eq!(read(&ROW.replace(" 0:57 ", &format!(" {device} "))), None);
        }
        for port in ["", "port=,", "port=65536,", "port=x,"] {
            assert_eq!(
                read(&ROW.replace(",port=38617,", &format!(",{port}"))),
                None
            );
        }
        assert_eq!(read(""), None);
    }

    /// Device numbers are used again, so the port has to be the same as well.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_volume_is_known_by_its_device_and_port() {
        let entry = Entry::read(ROW, Path::new("/home/me/work")).unwrap();
        assert!(entry.is_volume("v3 7f000001 96d9 0:57         bac80705c4427187:0  no "));
        for other in [
            "v3 7f000001 96da 0:57         bac80705c4427187:0  no ",
            "v3 7f000001 96d9 0:5          bac80705c4427187:0  no ",
            "v3 7f000001 96d9 0:571        bac80705c4427187:0  no ",
            "NV SERVER   PORT DEV          FSID                              FSC",
            "",
        ] {
            assert!(!entry.is_volume(other), "{other}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_row_names_the_socket_of_the_server() {
        let read = |row: &str| Entry::read(row, Path::new("/home/me/work"));
        let socket = PathBuf::from("/Users/me/.kleya/nfs/alpha.sock");
        assert_eq!(read(ROW), Some(Entry { socket }));
        assert_eq!(read(&ROW.replace('<', "")), None);
        assert_eq!(read(""), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_server_is_gone_only_if_its_port_refuses() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await;
        let listener = listener.unwrap();
        let mut entry = Entry::read(ROW, Path::new("/home/me/work")).unwrap();
        entry.port = listener.local_addr().unwrap().port();
        assert!(entry.has_server().await);
        drop(listener);
        assert!(!entry.has_server().await);
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_asked_counts_as_running() {
        let gone = |kind: io::ErrorKind| is_running::<()>(Ok(Err(kind.into())));
        assert!(!gone(io::ErrorKind::ConnectionRefused));
        assert!(!gone(io::ErrorKind::NotFound));
        assert!(gone(io::ErrorKind::PermissionDenied));
        assert!(is_running(Ok(Ok(()))));
        let never = timeout(
            Duration::from_millis(1),
            std::future::pending::<io::Result<()>>(),
        );
        assert!(is_running(never.await));
    }

    #[test]
    fn a_stuck_mount_says_where_it_was_and_what_to_do() {
        let mountpoint = PathBuf::from("/home/me/work");
        let entry = Entry::read(ROW, &mountpoint).unwrap();
        let said = StuckMount { mountpoint, entry }.to_string();
        assert!(said.contains("removed from '/home/me/work'"), "{said}");
        let has_advice = said.contains("sudo tee /sys/fs/nfs/0:57/shutdown");
        assert!(has_advice || said.ends_with("restarted"), "{said}");
    }

    #[tokio::test]
    async fn a_mountpoint_without_a_mount_needs_no_force() {
        let dir = tempfile::tempdir().unwrap();
        let space = SpaceName::new("alpha").unwrap();
        for token in [None, Some("00ff")] {
            let own = OwnMount {
                space: &space,
                mountpoint: dir.path(),
                token,
            };
            let forced = force_unmount_space(own, Duration::from_secs(10)).await;
            assert_eq!(forced.unwrap(), None);
        }
    }
}

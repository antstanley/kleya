//! Mounting and unmounting through the operating system's own commands: `mount_nfs` on macOS and
//! `mount -t nfs` on Linux.

use crate::{
    limits::{
        OS_COMMAND_KILL_TIMEOUT_MS, OS_COMMAND_OUTPUT_BYTES_MAX, OS_MOUNT_PREPARE_TIMEOUT_SECONDS,
        OS_MOUNT_TABLE_TIMEOUT_SECONDS, OS_MOUNT_TIMEOUT_SECONDS,
    },
    listener::NfsAddress,
    tasks::beside_tasks,
};
use space_core::{model::SpaceName, Result, SpaceError};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

mod forced;
mod trial;
pub use forced::{force_unmount_space, OwnMount, StuckMount};
pub use trial::try_mounting;

/// Most symbolic links that are followed to find a mountpoint.
const MOUNTPOINT_LINKS_MAX: usize = 8;

/// Attribute cache limits, which bound how long a change from elsewhere stays unseen.
const CACHE_OPTIONS: &str = "acregmin=1,acregmax=3,acdirmin=1,acdirmax=3";

/// Let the kernel ask again for a name that was missing. Workspaces appear while the Space is
/// mounted, and a file in them must be found as soon as the attach has succeeded.
const MACOS_MISSING_NAMES: &str = "nonegnamecache";
const LINUX_MISSING_NAMES: &str = "lookupcache=positive";

/// Let macOS ask the server whether a file for extended attributes exists.
///
/// By default its listings bring the handles of all files along. While it has such a listing of a
/// whole directory, it takes each `._<name>` that is not in it for missing, even when it is about
/// to create that file. Setting the first attribute of a file then fails with `EPERM`, and
/// opening its attributes with `ENOENT`, without any call to the server.
const MACOS_LISTINGS: &str = "nordirplus";

/// What to mount, and where.
#[derive(Debug, Clone, Copy)]
pub struct MountRequest<'a> {
    /// Name of the Space, the first part of the export path.
    pub space: &'a SpaceName,
    /// Single-use export token, the second part of the export path.
    pub token: &'a str,
    /// Directory to mount it at.
    pub mountpoint: &'a Path,
}

impl MountRequest<'_> {
    fn source(&self, host: &str) -> String {
        format!("{host}:/{}/{}", self.space, self.token)
    }
}

/// Arguments of macOS `mount_nfs` for a server on the Unix socket `socket`.
///
/// Fails with `Validation` if the path contains a comma, which `mount_nfs` would take for the end
/// of the option.
pub fn macos_mount_args(socket: &Path, request: MountRequest<'_>) -> Result<Vec<String>> {
    let path = socket.to_str().filter(|path| !path.contains(','));
    let Some(path) = path else {
        return Err(SpaceError::Validation {
            reason: format!(
                "NFS socket path '{}' contains a comma or is not UTF-8, which mount_nfs cannot use",
                socket.display()
            ),
        });
    };
    let options = format!(
        "vers=3,proto=ticotsord,port={path},mountport={path},locallocks,nobrowse,nosuid,nodev,\
         {CACHE_OPTIONS},{MACOS_MISSING_NAMES},{MACOS_LISTINGS}"
    );
    assert!(!options.contains(char::is_whitespace) || path.contains(char::is_whitespace));
    Ok(vec![
        "-o".to_owned(),
        options,
        request.source(""),
        request.mountpoint.display().to_string(),
    ])
}

/// Arguments of Linux `mount` for a server on `127.0.0.1:<port>`.
#[must_use]
pub fn linux_mount_args(port: u16, request: MountRequest<'_>) -> Vec<String> {
    assert_ne!(port, 0);
    let options = format!(
        "vers=3,tcp,port={port},mountport={port},nolock,local_lock=all,noresvport,noacl,nosuid,\
         nodev,{CACHE_OPTIONS},{LINUX_MISSING_NAMES}"
    );
    assert!(!options.contains(char::is_whitespace));
    vec![
        "-t".to_owned(),
        "nfs".to_owned(),
        "-o".to_owned(),
        options,
        request.source("127.0.0.1"),
        request.mountpoint.display().to_string(),
    ]
}

#[cfg(target_os = "linux")]
fn is_effective_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// Command that needs root on Linux, through `sudo` unless this process is root.
#[cfg(target_os = "linux")]
fn privileged(program: &str) -> Command {
    if is_effective_root() {
        return Command::new(program);
    }
    let mut cmd = Command::new("sudo");
    cmd.arg("-n").arg(program);
    cmd
}

/// Mount the server at `address` with the operating system's mount command, which is stopped
/// `OS_MOUNT_TIMEOUT_SECONDS` after this began.
pub async fn mount_space(address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
    let started = Instant::now();
    let mountpoint = &prepare_mountpoint(request.space, request.mountpoint).await?;
    let request = MountRequest {
        mountpoint,
        ..request
    };
    let mut cmd = mount_command(address, request)?;
    let limit = Duration::from_secs(OS_MOUNT_TIMEOUT_SECONDS).saturating_sub(started.elapsed());
    let Err(failure) = run_command(&mut cmd, limit).await else {
        return Ok(());
    };
    remove_late_mount(request).await?;
    Err(io_error(&format!("NFSv3 mount {failure}")))
}

/// Remove what a mount command has mounted although it was stopped.
async fn remove_late_mount(request: MountRequest<'_>) -> Result<()> {
    if is_mounted(request.mountpoint, Some(request.token)).await {
        let limit = Duration::from_millis(OS_COMMAND_KILL_TIMEOUT_MS);
        let _ = run_command(&mut unmount_command(request.mountpoint, true)?, limit).await;
    }
    Ok(())
}

/// Settings of a folder that someone has looked at.
const FINDER_FILE: &str = ".DS_Store";

/// Create `mountpoint` if it is missing, and return its path without symbolic links, by which the
/// mount table lists it and by which it can be unmounted.
///
/// Fails if a mount of `space` is there already. A daemon that crashed leaves one behind, and
/// even looking at such a directory would wait for the server that is gone. It also fails if files
/// are in the directory, because a mount would hide them.
pub async fn prepare_mountpoint(space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
    let limit = Duration::from_secs(OS_MOUNT_PREPARE_TIMEOUT_SECONDS);
    let table = read_mount_table(limit).await;
    let table = table.ok_or_else(|| io_error("the mount table cannot be read"))?;
    let path = resolve_mountpoint(mountpoint, &table);
    let export = format!(":/{space}/");
    let left = rows_at(&table, &path).filter(|row| row.contains(&export));
    if let Some(row) = left.last() {
        return Err(io_error(&format!(
            "an earlier mount of space '{space}' is still at '{}'; remove it with: {}",
            path.display(),
            forced::removal_command(row, &path)
        )));
    }
    fs::create_dir_all(&path)?;
    let path = fs::canonicalize(path)?;
    assert!(path.is_absolute());
    check_empty(&path)?;
    Ok(path)
}

/// The path without symbolic links, as [`prepare_mountpoint`] returns it. What is mounted there is
/// not looked at, and nothing is created.
pub async fn locate_mountpoint(mountpoint: &Path) -> Result<PathBuf> {
    let limit = Duration::from_secs(OS_MOUNT_PREPARE_TIMEOUT_SECONDS);
    let table = read_mount_table(limit).await;
    let table = table.ok_or_else(|| io_error("the mount table cannot be read"))?;
    Ok(resolve_mountpoint(mountpoint, &table))
}

/// Refuse a directory that holds anything but what the Finder of macOS leaves in each one.
fn check_empty(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        if entry?.file_name() != FINDER_FILE {
            return Err(SpaceError::Validation {
                reason: format!(
                    "the directory '{}' is not empty, and a mount would hide what is in it; move \
                     its files away or choose another mountpoint",
                    dir.display()
                ),
            });
        }
    }
    Ok(())
}

fn mount_command(address: &NfsAddress, request: MountRequest<'_>) -> Result<Command> {
    match address {
        #[cfg(target_os = "linux")]
        NfsAddress::Tcp(address) => {
            let mut cmd = privileged("mount");
            cmd.args(linux_mount_args(address.port(), request));
            Ok(cmd)
        }
        NfsAddress::Unix(socket) if cfg!(target_os = "macos") => {
            let mut cmd = Command::new("/sbin/mount_nfs");
            cmd.args(macos_mount_args(socket, request)?);
            Ok(cmd)
        }
        NfsAddress::Unix(_) => Err(SpaceError::Validation {
            reason: "this operating system cannot mount NFSv3 over a Unix socket".into(),
        }),
    }
}

fn unmount_command(mountpoint: &Path, force: bool) -> Result<Command> {
    #[cfg(target_os = "linux")]
    let (mut cmd, force_args) = (privileged("umount"), ["-f", "-l"].as_slice());
    #[cfg(not(target_os = "linux"))]
    let (mut cmd, force_args) = (Command::new("/sbin/umount"), ["-f"].as_slice());
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(SpaceError::Validation {
            reason: "this operating system cannot unmount a Space".into(),
        });
    }
    if force {
        cmd.args(force_args);
    }
    cmd.arg(mountpoint);
    Ok(cmd)
}

/// Unmount `mountpoint` within `limit`, unless files on it are open.
///
/// Succeeds as well if nothing is mounted there any more.
pub async fn unmount_space(mountpoint: &Path, limit: Duration) -> Result<()> {
    assert!(!limit.is_zero());
    let Err(failure) = run_command(&mut unmount_command(mountpoint, false)?, limit).await else {
        return Ok(());
    };
    if !is_mounted(mountpoint, None).await {
        return Ok(());
    }
    if failure.is_busy() {
        let busy = io::Error::new(io::ErrorKind::ResourceBusy, "the mountpoint is busy");
        return Err(SpaceError::Io(busy));
    }
    Err(io_error(&format!("NFSv3 unmount {failure}")))
}

fn io_error(message: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(message.to_owned()))
}

/// Why a mount command did not succeed.
#[derive(Debug, thiserror::Error)]
enum CommandFailure {
    #[error("could not run: {0}")]
    NotRun(#[from] io::Error),
    #[error("failed ({status}): {message}")]
    Failed {
        status: std::process::ExitStatus,
        message: String,
    },
    #[error("was stopped after {} ms", .0.as_millis())]
    TimedOut(Duration),
}

impl CommandFailure {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Failed { message, .. } if message.to_lowercase().contains("busy"))
    }
}

/// Run a command to its end, or kill and reap it at `limit`.
///
/// A command under `sudo` may be out of reach of this process's signals. It is then left to end
/// by itself, which it does once its server is closed.
async fn run_command(
    cmd: &mut Command,
    limit: Duration,
) -> std::result::Result<(), CommandFailure> {
    run_with_input(cmd, &[], limit).await
}

/// The same for a command that reads `input`, which has to fit into a pipe.
async fn run_with_input(
    cmd: &mut Command,
    input: &[u8],
    limit: Duration,
) -> std::result::Result<(), CommandFailure> {
    assert!(input.len() <= OS_COMMAND_OUTPUT_BYTES_MAX);
    let kill_limit = Duration::from_millis(OS_COMMAND_KILL_TIMEOUT_MS);
    let stdin = if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    cmd.stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    let mut child = beside_tasks(|| cmd.spawn())?;
    let mut errors = tokio::spawn(read_start(child.stderr.take()));
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ends without reading it says why by its status.
        let _ = stdin.write_all(input).await;
    }
    let Ok(status) = timeout(limit, child.wait()).await else {
        errors.abort();
        let _ = child.start_kill();
        let _ = timeout(kill_limit, child.wait()).await;
        return Err(CommandFailure::TimedOut(limit));
    };
    let status = status?;
    if status.success() {
        errors.abort();
        return Ok(());
    }
    // A process that the command left behind can hold its error output open.
    let message = timeout(kill_limit, &mut errors).await;
    errors.abort();
    Err(CommandFailure::Failed {
        status,
        message: message.map_or_else(|_| String::new(), std::result::Result::unwrap_or_default),
    })
}

/// Read to the end, and keep the first `OS_COMMAND_OUTPUT_BYTES_MAX` bytes.
async fn read_start(output: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut output) = output else {
        return String::new();
    };
    let mut kept = Vec::new();
    let limit = OS_COMMAND_OUTPUT_BYTES_MAX as u64;
    let _ = (&mut output).take(limit).read_to_end(&mut kept).await;
    assert!(kept.len() <= OS_COMMAND_OUTPUT_BYTES_MAX);
    let _ = tokio::io::copy(&mut output, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&kept).trim().to_owned()
}

/// Whether something is mounted at `mountpoint`. Says yes if the mount table cannot be read.
pub async fn is_space_mounted(mountpoint: &Path) -> bool {
    is_mounted(mountpoint, None).await
}

/// Whether a mount of `space` is at `mountpoint`. Asks only the mount table, so it answers also if
/// the server of that mount is gone. Says no if the table cannot be read.
pub async fn is_space_left_mounted(space: &SpaceName, mountpoint: &Path) -> bool {
    let limit = Duration::from_secs(OS_MOUNT_TABLE_TIMEOUT_SECONDS);
    let Some(table) = read_mount_table(limit).await else {
        return false;
    };
    let path = resolve_mountpoint(mountpoint, &table);
    let export = format!(":/{space}/");
    let mut rows = rows_at(&table, &path);
    rows.any(|row| row.contains(&export))
}

/// Whether something is mounted at `mountpoint`, and its source contains `token` if one is given.
/// Says yes if the mount table cannot be read.
async fn is_mounted(mountpoint: &Path, token: Option<&str>) -> bool {
    let limit = Duration::from_secs(OS_MOUNT_TABLE_TIMEOUT_SECONDS);
    let Some(table) = read_mount_table(limit).await else {
        return true;
    };
    let path = resolve_mountpoint(mountpoint, &table);
    let mut rows = rows_at(&table, &path);
    rows.any(|row| token.is_none_or(|token| row.contains(token)))
}

/// Rows of the mount table for what is mounted at `path`.
fn rows_at<'a>(table: &'a str, path: &'a Path) -> impl Iterator<Item = &'a str> {
    table.lines().filter(move |row| {
        if cfg!(target_os = "linux") {
            linux_row_is_at(row, path)
        } else {
            row.contains(&format!(" on {} (", path.display()))
        }
    })
}

/// The path as the mount table shows it, without symbolic links.
///
/// What is mounted there is never looked at, because that would ask its server.
fn resolve_mountpoint(mountpoint: &Path, table: &str) -> PathBuf {
    let mut path = mountpoint.to_path_buf();
    for _ in 0..MOUNTPOINT_LINKS_MAX {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            break;
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let Ok(parent) = fs::canonicalize(parent) else {
            break;
        };
        path = parent.join(name);
        if rows_at(table, &path).next().is_some() {
            break;
        }
        match fs::read_link(&path) {
            Ok(target) => path = parent.join(target),
            Err(_) => break,
        }
    }
    path
}

/// The mount table, or `None` if it cannot be read within `limit`.
#[cfg(target_os = "linux")]
async fn read_mount_table(limit: Duration) -> Option<String> {
    let read = tokio::fs::read_to_string("/proc/self/mountinfo");
    timeout(limit, read).await.ok()?.ok()
}

#[cfg(not(target_os = "linux"))]
async fn read_mount_table(limit: Duration) -> Option<String> {
    let mut cmd = Command::new("/sbin/mount");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // It asks no file server, but starting a command takes long on a busy machine.
    let listed = async { beside_tasks(|| cmd.spawn())?.wait_with_output().await };
    let output = timeout(limit, listed).await.ok()?.ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether a row of `/proc/self/mountinfo` is for `path`, in which the kernel writes blanks and
/// backslashes as octal escapes.
fn linux_row_is_at(row: &str, path: &Path) -> bool {
    let Some(field) = row.split(' ').nth(4) else {
        return false;
    };
    let escaped = path
        .display()
        .to_string()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    field == escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "000102030405060708090a0b0c0d0e0f";

    fn request<'a>(space: &'a SpaceName, mountpoint: &'a str) -> MountRequest<'a> {
        MountRequest {
            space,
            token: TOKEN,
            mountpoint: Path::new(mountpoint),
        }
    }

    #[test]
    fn mount_args_match_spec_for_macos_and_linux() {
        let space = SpaceName::new("alpha").unwrap();
        let request = request(&space, "/tmp/mnt/alpha");
        let socket = Path::new("/tmp/run/nfs/alpha.sock");
        let export = format!("/alpha/{TOKEN}");
        assert_eq!(
            macos_mount_args(socket, request).unwrap(),
            [
                "-o",
                "vers=3,proto=ticotsord,port=/tmp/run/nfs/alpha.sock,\
                 mountport=/tmp/run/nfs/alpha.sock,locallocks,nobrowse,nosuid,nodev,\
                 acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,nonegnamecache,nordirplus",
                &format!(":{export}"),
                "/tmp/mnt/alpha",
            ]
        );
        assert_eq!(
            linux_mount_args(20490, request),
            [
                "-t",
                "nfs",
                "-o",
                "vers=3,tcp,port=20490,mountport=20490,nolock,local_lock=all,noresvport,noacl,\
                 nosuid,nodev,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3,\
                 lookupcache=positive",
                &format!("127.0.0.1:{export}"),
                "/tmp/mnt/alpha",
            ]
        );
    }

    #[test]
    fn a_socket_path_with_a_comma_is_refused() {
        let space = SpaceName::new("alpha").unwrap();
        let socket = Path::new("/tmp/a,rw/nfs/alpha.sock");
        let refused = macos_mount_args(socket, request(&space, "/tmp/mnt"));
        assert!(matches!(refused, Err(SpaceError::Validation { .. })));
    }

    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[tokio::test]
    async fn a_command_has_until_the_limit_and_is_then_killed() {
        let patience = Duration::from_secs(60);
        run_command(&mut shell("sleep 0.2"), patience)
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("id");
        let script = format!("echo $$ > '{}'; exec sleep 600", file.display());
        // On a busy machine the shell may not get as far as its first line. It then has longer.
        for limit in [200, 2_000, 20_000].map(Duration::from_millis) {
            let started = std::time::Instant::now();
            let stopped = run_command(&mut shell(&script), limit).await;
            assert!(matches!(stopped, Err(CommandFailure::TimedOut(at)) if at == limit));
            assert!(started.elapsed() >= limit);
            let id = fs::read_to_string(&file).unwrap_or_default();
            if id.ends_with('\n') {
                let gone = async {
                    while is_running(id.trim()).await {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                let ended = timeout(patience, gone).await;
                assert!(ended.is_ok(), "the command went on after the limit");
                return;
            }
        }
        panic!("the command did not start");
    }

    async fn is_running(id: &str) -> bool {
        let mut cmd = Command::new("/bin/ps");
        let listed = cmd.args(["-p", id, "-o", "stat="]).output().await.unwrap();
        // One that nobody has waited for yet has ended all the same.
        let state = String::from_utf8(listed.stdout).unwrap();
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    }

    #[tokio::test]
    async fn a_failed_command_says_why() {
        let limit = Duration::from_secs(20);
        let failed = run_command(&mut shell("echo target is busy >&2; exit 32"), limit).await;
        let failure = failed.unwrap_err();
        assert!(failure.is_busy());
        assert!(failure.to_string().contains("target is busy"), "{failure}");
        // More output than is kept neither blocks the command nor grows the message.
        let script = "head -c 200000 /dev/zero | tr '\\0' x >&2; exit 1";
        let failure = run_command(&mut shell(script), limit).await.unwrap_err();
        let CommandFailure::Failed { message, .. } = failure else {
            panic!("expected a failed command");
        };
        assert_eq!(message.len(), OS_COMMAND_OUTPUT_BYTES_MAX);
        let missing = run_command(&mut Command::new("/nonexistent/mount"), limit).await;
        assert!(matches!(missing, Err(CommandFailure::NotRun(_))));
    }

    #[tokio::test]
    async fn a_directory_that_is_not_mounted_counts_as_unmounted() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_mounted(dir.path(), None).await);
        assert!(is_mounted(Path::new("/"), None).await || cfg!(target_os = "macos"));
        let limit = Duration::from_secs(20);
        unmount_space(dir.path(), limit).await.unwrap();
    }

    #[test]
    fn a_mountpoint_is_found_through_symbolic_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("link"), root.join("second")).unwrap();
        std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
        for name in ["real", "link", "second"] {
            let found = resolve_mountpoint(&root.join(name), "");
            assert_eq!(found, root.join("real"), "{name}");
        }
        assert_eq!(
            resolve_mountpoint(&root.join("loop"), ""),
            root.join("loop")
        );
        let missing = root.join("missing");
        assert_eq!(resolve_mountpoint(&missing, ""), missing);
    }

    #[tokio::test]
    async fn a_mountpoint_is_created_and_named_without_symbolic_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let space = SpaceName::new("alpha").unwrap();
        let new = root.join("a/b");
        assert_eq!(prepare_mountpoint(&space, &new).await.unwrap(), new);
        std::os::unix::fs::symlink(&new, root.join("link")).unwrap();
        let linked = prepare_mountpoint(&space, &root.join("link")).await;
        assert_eq!(linked.unwrap(), new);
        fs::write(root.join("file"), b"").unwrap();
        assert!(prepare_mountpoint(&space, &root.join("file"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_mount_hides_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let space = SpaceName::new("alpha").unwrap();
        fs::write(root.join(FINDER_FILE), b"").unwrap();
        prepare_mountpoint(&space, &root).await.unwrap();
        fs::write(root.join("notes"), b"kept").unwrap();
        let refused = prepare_mountpoint(&space, &root).await.unwrap_err();
        assert!(matches!(&refused, SpaceError::Validation { reason }
            if reason.contains("is not empty")));
        assert_eq!(fs::read(root.join("notes")).unwrap(), b"kept");
    }

    #[tokio::test]
    async fn a_mountpoint_is_located_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let found = locate_mountpoint(&root.join("link")).await.unwrap();
        assert_eq!(found, root.join("real"));
        assert!(!found.exists());
    }

    #[test]
    fn a_mount_table_row_is_matched_whole() {
        let row = "42 30 0:40 / /mnt/my\\040space rw,nosuid,nodev - nfs 127.0.0.1:/a/b rw";
        assert!(linux_row_is_at(row, Path::new("/mnt/my space")));
        assert!(!linux_row_is_at(row, Path::new("/mnt/my")));
        assert!(!linux_row_is_at("", Path::new("/mnt/my space")));
    }
}

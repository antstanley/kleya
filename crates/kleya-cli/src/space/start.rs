//! Starts the daemon of a Space on this host, and says why if it cannot be started.

use super::{find_trusted_spaced, map_space_err, send_local_space_ipc};
use crate::{
    bus::{is_invalid_reply, resolve_runtime_paths, KleyadBus},
    daemon_env::pass_on,
    output,
};
use kleya_core::{
    limits::{MALLOC_ARENAS_VARIABLE, SPACE_MALLOC_ARENAS_MAX},
    Error, ParsedConfig, Result,
};
use kleya_ipc::is_system_runtime_dir;
use space_core::{
    model::{SpaceIpcRequest, SpaceIpcResponse},
    SpaceExitCode,
};
use std::{
    ffi::OsString,
    future::Future,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{Child, Command},
    task::JoinHandle,
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;

/// Limit on the start of a daemon, with the wait for one that still ends.
const SPACED_AUTOSTART_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const SPACED_AUTOSTART_POLL: Duration = Duration::from_millis(50);
/// Limit on the wait for an unmount that is under way. Before it ends, it stores what was edited.
const SPACED_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause between two questions to a daemon that is stopping.
const SPACED_STOP_POLL: Duration = Duration::from_millis(100);
/// Pause before the next daemon is started while another one has the lock of the Space.
const SPACED_LOCKED_PAUSE: Duration = Duration::from_millis(200);
/// Limit on reading the rest of what a daemon that has ended wrote.
const SPACED_REASON_TIMEOUT: Duration = Duration::from_secs(1);
/// What is kept of the end of its stderr. A reason has at most a few paths of 1 KiB.
const SPACED_STDERR_BYTES_MAX: usize = 16 * 1024;

const _: () = assert!(SPACED_AUTOSTART_POLL.as_millis() < SPACED_LOCKED_PAUSE.as_millis());
const _: () = assert!(SPACED_LOCKED_PAUSE.as_millis() < SPACED_AUTOSTART_TIMEOUT.as_millis());

const _: () = assert!(SPACED_AUTOSTART_TIMEOUT.as_millis() < SPACED_STOP_TIMEOUT.as_millis());
const _: () = assert!(SPACED_STOP_POLL.as_millis() < SPACED_STOP_TIMEOUT.as_millis());

/// How the daemon begins the line that says why it ends.
const REASON_PREFIX: &str = "kleya-spaced: ";
/// How that reason begins if another daemon has the lock of the Space. Earlier versions say the
/// same.
const LOCKED_REASON: &str = "conflict: kleya-spaced is already running for space";

/// The command that starts the daemon of a Space, apart from this process.
///
/// The daemon gets the runtime directory of this process, where its answer is awaited. On a Node
/// it also has its state where systemd starts it, so that `kleyad` finds a local store there.
///
/// A [`MALLOC_ARENAS_VARIABLE`] in the `environment` of the user stays.
fn serve_command(
    spaced: &Path,
    name: &str,
    run_dir: &Path,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Command {
    let mut command = Command::new(spaced);
    command
        .args(["serve", "--space", name, "--run-dir"])
        .arg(run_dir)
        .args(is_system_runtime_dir(run_dir).then_some("--system-node"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Read until the daemon has answered. It drops what it cannot write after that.
        .stderr(Stdio::piped())
        .process_group(0);
    pass_on(&mut command, environment);
    let mut given = command.as_std().get_envs();
    let has_arenas = given.any(|(variable, _)| variable == MALLOC_ARENAS_VARIABLE);
    if cfg!(target_os = "linux") && !has_arenas {
        command.env(MALLOC_ARENAS_VARIABLE, SPACE_MALLOC_ARENAS_MAX.to_string());
    }
    command
}

/// Whether nothing listens on a socket.
pub(super) fn is_absent(err: &io::Error) -> bool {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    matches!(err.kind(), NotFound | ConnectionRefused)
}

/// The wait for an unmount that somebody else has begun.
pub(super) struct Unmounting<'a> {
    space: &'a str,
    /// Set by the first pause.
    deadline: Option<Instant>,
}

impl<'a> Unmounting<'a> {
    pub(super) const fn new(space: &'a str) -> Self {
        Self {
            space,
            deadline: None,
        }
    }

    /// Pause before the next question to a daemon that is stopping, or fail after
    /// [`SPACED_STOP_TIMEOUT`].
    pub(super) async fn pause(&mut self) -> Result<()> {
        let space = self.space;
        let deadline = *self.deadline.get_or_insert_with(|| {
            output::hint(format_args!(
                "space '{space}' is being unmounted; waiting for the end of that"
            ));
            Instant::now() + SPACED_STOP_TIMEOUT
        });
        if Instant::now() + SPACED_STOP_POLL >= deadline {
            let limit = SPACED_STOP_TIMEOUT.as_secs();
            return Err(Error::Io(io::Error::other(format!(
                "the unmount of space '{space}' that is under way did not end within {limit}s; \
                 repeat the command when it has"
            ))));
        }
        tokio::time::sleep(SPACED_STOP_POLL).await;
        Ok(())
    }

    /// [`Self::pause`] until the user interrupts, which is [`Error::UserAborted`].
    pub(super) async fn pause_unless(&mut self, cancel: &CancellationToken) -> Result<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::UserAborted),
            paused = self.pause() => paused,
        }
    }
}

/// The answer of the daemon of a Space to `request`. A daemon is started if none runs, and one
/// that is stopping is waited for.
pub(super) async fn ask_or_start(
    cfg: &ParsedConfig,
    name: &str,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let asked = async {
        let mut unmounting = Unmounting::new(name);
        loop {
            let answer = match send_local_space_ipc(name, request).await {
                Err(err) if !is_invalid_reply(&err) => {
                    // A wrong request is found before a program is started for it.
                    request.validate().map_err(map_space_err)?;
                    start_local_space(cfg, name, request, cancel).await?
                }
                answered => answered?,
            };
            if !answer.is_stopping() {
                return Ok(answer);
            }
            unmounting.pause().await?;
        }
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        answer = asked => answer,
    }
}

/// Start the daemon of a Space, and return its first answer to `request`.
///
/// A daemon that was just told to end answers no more, but has the lock of the Space for a moment
/// longer. The one started here then ends at once, and another is started until one gets the lock.
/// So the lock alone decides which daemon serves the Space.
pub(super) async fn start_local_space(
    cfg: &ParsedConfig,
    name: &str,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let spaced = find_trusted_spaced(cfg)?;
    let starting = async {
        let paths = resolve_runtime_paths()?;
        let _ = KleyadBus::connect_or_start(cfg, &paths).await?;
        let command = || serve_command(&spaced, name, &paths.runtime_dir, std::env::vars_os());
        first_answer(name, command, || send_local_space_ipc(name, request)).await
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        answer = starting => answer,
    }
}

/// Start `command` until one of its daemons, or one that something else has started, gives an
/// answer to `ask`.
async fn first_answer<T, Asked: Future<Output = Result<T>>>(
    name: &str,
    command: impl Fn() -> Command,
    ask: impl Fn() -> Asked,
) -> Result<T> {
    let deadline = Instant::now() + SPACED_AUTOSTART_TIMEOUT;
    let mut started = Started::spawn(command())?;
    let mut locked = None;
    loop {
        // Before the look at the child: it also ends if another daemon was faster.
        match ask().await {
            Err(e) if !is_invalid_reply(&e) => {}
            answered => return answered,
        }
        let mut pause = SPACED_AUTOSTART_POLL;
        if let Some(ended) = started.ended().await? {
            if !ended.is_locked() {
                return Err(ended.into_error(name));
            }
            locked = Some(ended.reason);
            pause = SPACED_LOCKED_PAUSE;
        }
        if Instant::now() + pause >= deadline {
            return Err(late(name, locked.as_deref()));
        }
        tokio::time::sleep(pause).await;
        if pause == SPACED_LOCKED_PAUSE {
            started = Started::spawn(command())?;
        }
    }
}

fn late(name: &str, locked: Option<&str>) -> Error {
    let limit = SPACED_AUTOSTART_TIMEOUT.as_secs();
    let why = locked.map_or_else(String::new, |reason| {
        format!(": {reason}. If that one is still ending, repeat the command")
    });
    Error::Io(io::Error::other(format!(
        "kleya-spaced for '{name}' did not start within {limit}s{why}"
    )))
}

/// A daemon that was started here, and the end of what it has written to stderr.
struct Started {
    child: Child,
    stderr: JoinHandle<Vec<u8>>,
}

impl Started {
    fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command.spawn()?;
        let stderr = child.stderr.take();
        let stderr = tokio::spawn(async move {
            match stderr {
                Some(stderr) => last_bytes(stderr).await,
                None => Vec::new(),
            }
        });
        Ok(Self { child, stderr })
    }

    /// How the daemon has ended, or `None` if it runs.
    async fn ended(&mut self) -> Result<Option<Ended>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        // Something that it has started can still have the stream open.
        let read = timeout(SPACED_REASON_TIMEOUT, &mut self.stderr).await;
        let written = read.ok().and_then(std::result::Result::ok);
        let written = written.unwrap_or_default();
        let reason = reason_in(&String::from_utf8_lossy(&written), status);
        Ok(Some(Ended { status, reason }))
    }
}

impl Drop for Started {
    /// Close the stream. The daemon itself goes on.
    fn drop(&mut self) {
        self.stderr.abort();
    }
}

#[derive(Debug)]
struct Ended {
    status: ExitStatus,
    reason: String,
}

impl Ended {
    fn is_locked(&self) -> bool {
        self.reason.starts_with(LOCKED_REASON)
    }

    /// The error for a daemon that cannot start, in the category that it has given itself.
    fn into_error(self, name: &str) -> Error {
        let reason = format!("kleya-spaced for '{name}' cannot start: {}", self.reason);
        if self.status.code() == Some(SpaceExitCode::ConfigInvalid.code()) {
            return Error::ConfigInvalid { reason };
        }
        Error::Io(io::Error::other(reason))
    }
}

/// Read `stream` to its end, and return the last [`SPACED_STDERR_BYTES_MAX`] of it.
async fn last_bytes(mut stream: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = vec![0; SPACED_STDERR_BYTES_MAX];
    while let Ok(read @ 1..) = stream.read(&mut chunk).await {
        kept.extend_from_slice(&chunk[..read]);
        let surplus = kept.len().saturating_sub(SPACED_STDERR_BYTES_MAX);
        kept.drain(..surplus);
    }
    assert!(kept.len() <= SPACED_STDERR_BYTES_MAX);
    kept
}

/// The line that says why the daemon has ended. Without one, for example if the system could not
/// run the program, it is the first line that says anything, with the `status`, because that line
/// can be one of the log.
fn reason_in(stderr: &str, status: ExitStatus) -> String {
    let lines = || stderr.lines().map(str::trim);
    let mut own = lines().filter_map(|line| line.strip_prefix(REASON_PREFIX));
    if let Some(reason) = own.next_back() {
        return reason.to_owned();
    }
    match lines().find(|line| !line.is_empty()) {
        Some(line) => format!("{line} ({status})"),
        None => format!("it ended without a reason ({status})"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).stderr(Stdio::piped());
        command
    }

    async fn unanswered() -> Result<()> {
        Err(Error::Io(io::Error::other("nobody listens")))
    }

    #[test]
    fn the_daemon_gets_few_arenas_unless_the_user_has_chosen() {
        let set = |environment: &[(&str, &str)]| {
            let (spaced, run_dir) = (Path::new("/bin/kleya-spaced"), Path::new("/tmp/run"));
            let environment = environment
                .iter()
                .map(|(name, value)| (name.into(), value.into()));
            let command = serve_command(spaced, "work", run_dir, environment);
            let command = command.as_std();
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args, ["serve", "--space", "work", "--run-dir", "/tmp/run"]);
            let envs = command.get_envs();
            let envs = envs.map(|(name, value)| (name.to_owned(), value.unwrap().to_owned()));
            envs.collect::<Vec<_>>()
        };
        let few = vec![("MALLOC_ARENA_MAX".into(), "4".into())];
        let expected = if cfg!(target_os = "linux") {
            few
        } else {
            vec![]
        };
        assert_eq!(set(&[("NPM_TOKEN", "marker")]), expected);
        let chosen = ("MALLOC_ARENA_MAX", "2");
        assert_eq!(set(&[chosen]), [("MALLOC_ARENA_MAX".into(), "2".into())]);
    }

    #[test]
    fn a_daemon_on_a_node_keeps_its_state_where_its_service_does() {
        let run_dir = Path::new("/run/kleya");
        let command = serve_command(Path::new("/bin/kleya-spaced"), "work", run_dir, []);
        let args: Vec<_> = command.as_std().get_args().collect();
        let expected = [
            "serve",
            "--space",
            "work",
            "--run-dir",
            "/run/kleya",
            "--system-node",
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn the_reason_is_the_last_line_of_the_daemon_itself() {
        for (stderr, reason) in [
            ("", "it ended without a reason (signal: 9 (SIGKILL))"),
            ("\n \n", "it ended without a reason (signal: 9 (SIGKILL))"),
            ("INFO a\nkleya-spaced: one\nkleya-spaced: two\n", "two"),
            (
                "\ndyld: no library\n  Referenced from: x\n",
                "dyld: no library (signal: 9 (SIGKILL))",
            ),
        ] {
            let killed = std::os::unix::process::ExitStatusExt::from_raw(9);
            assert_eq!(reason_in(stderr, killed), reason, "{stderr:?}");
        }
    }

    #[tokio::test]
    async fn only_the_end_of_a_long_output_is_kept() {
        for written in [
            SPACED_STDERR_BYTES_MAX - 1,
            SPACED_STDERR_BYTES_MAX,
            SPACED_STDERR_BYTES_MAX + 1,
        ] {
            let mut bytes = vec![b'x'; written];
            bytes[0] = b'a';
            let kept = last_bytes(bytes.as_slice()).await;
            assert_eq!(kept.len(), written.min(SPACED_STDERR_BYTES_MAX));
            assert_eq!(kept[0] == b'a', written <= SPACED_STDERR_BYTES_MAX);
        }
    }

    #[tokio::test]
    async fn a_daemon_that_cannot_start_is_reported_at_once_and_started_once() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        for (code, is_invalid) in [(2, true), (74, false)] {
            let script = format!(
                "echo >>'{}'; echo 'kleya-spaced: no room at /x' >&2; exit {code}",
                count.display()
            );
            let begun = Instant::now();
            let failed = first_answer("work", || shell(&script), unanswered).await;
            let failed = failed.unwrap_err();
            assert!(begun.elapsed() < SPACED_AUTOSTART_TIMEOUT / 2);
            let text = failed.to_string();
            let expected = "kleya-spaced for 'work' cannot start: no room at /x";
            assert!(text.ends_with(expected), "{text}");
            let has_kind = matches!(failed, Error::ConfigInvalid { .. });
            assert_eq!(has_kind, is_invalid, "{code}");
        }
        assert_eq!(std::fs::read(&count).unwrap().len(), 2);
        let silent = first_answer("work", || shell("kill -9 $$"), unanswered).await;
        let text = silent.unwrap_err().to_string();
        assert!(text.contains("without a reason (signal: 9"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unmount_is_waited_for_until_the_limit() {
        let begun = Instant::now();
        let mut unmounting = Unmounting::new("work");
        let failed = loop {
            if let Err(failed) = unmounting.pause().await {
                break failed.to_string();
            }
        };
        let took = begun.elapsed();
        assert!(took <= SPACED_STOP_TIMEOUT, "{took:?}");
        assert!(took + 2 * SPACED_STOP_POLL >= SPACED_STOP_TIMEOUT);
        for part in [
            "unmount of space 'work'",
            "within 30s",
            "repeat the command",
        ] {
            assert!(failed.contains(part), "{failed}");
        }
    }

    #[tokio::test]
    async fn a_lock_that_stays_is_the_reason_after_the_limit() {
        let script = format!("echo '{REASON_PREFIX}{LOCKED_REASON} (EAGAIN)' >&2; exit 70");
        let begun = Instant::now();
        let failed = first_answer("work", || shell(&script), unanswered).await;
        let took = begun.elapsed();
        assert!(
            took <= SPACED_AUTOSTART_TIMEOUT + SPACED_REASON_TIMEOUT,
            "{took:?}"
        );
        assert!(took >= SPACED_AUTOSTART_TIMEOUT / 2, "{took:?}");
        let text = failed.unwrap_err().to_string();
        for part in ["within 5s: conflict: ", "(EAGAIN)", "repeat the command"] {
            assert!(text.contains(part), "{text}");
        }
    }
}

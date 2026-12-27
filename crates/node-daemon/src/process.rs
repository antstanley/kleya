//! Foreground child process supervision in pipe and PTY modes over `UnixStream`s.
//!
//! Each channel has independent backpressure (`256 KiB` gather / bounded queues),
//! pipe mode optionally wraps streams in zstd level 1, and cancellation escalates
//! from `SIGTERM` to `SIGKILL` on the child's process group after 5 seconds.

use crate::{
    channel_error, codec, failure,
    programs::{start_error, Program},
    protocol,
    session::ControlChannel,
    storage,
};
use kleya_core::{remote::MemorySize, Result};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use node_core::{Environment, NodeFrame, RemoteJob, RemoteMachine, TerminalSize};
use portable_pty::{CommandBuilder, MasterPty, PtySize};
use std::{
    io::{self, Read, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Condvar, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    process::Command,
    sync::mpsc,
};

/// Output gather buffer size (`256 KiB`) bounding transport writes and per-channel backpressure.
pub const GATHER_BYTES: usize = 256 * 1024;
const CHUNK_BYTES: usize = 16 * 1024;
const PTY_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// `16 * 16 KiB = 256 KiB` bounded channel queue for blocking PTY I/O bridges.
const QUEUE_SLOTS: usize = 16;

const _: () = assert!(GATHER_BYTES == 256 * 1024);
const _: () = assert!(CHUNK_BYTES * QUEUE_SLOTS == GATHER_BYTES);

fn to_pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Resolved execution directory and sanitized environment for a child process.
pub struct Settings {
    /// Working directory strictly beneath the development user's home.
    pub cwd: PathBuf,
    /// Clean environment overlay (`HOME`, `USER`, `LANG`, `PATH`, `KLEYA_RUNTIME_DIR` +
    /// machine/job env).
    pub env: Environment,
    /// Memory for a session that has no limit of its own.
    pub memory: Option<MemorySize>,
}

impl Settings {
    /// Resolve clean execution settings for a standalone command or [`RemoteJob`].
    ///
    /// Never inherits ambient controller, SSH, AWS, or session credentials. `run_dir` is the
    /// runtime directory of this daemon, so that `kleya` on the Node reaches the same daemons.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `cwd` escapes `home` or is missing.
    pub fn resolve(
        home: &Path,
        run_dir: &Path,
        machine: &RemoteMachine,
        job: Option<&RemoteJob>,
    ) -> Result<Self> {
        debug_assert!(run_dir.is_absolute(), "the daemon has bound sockets there");
        let cwd = storage::resolve_cwd(
            home,
            job.and_then(|j| j.cwd.as_deref())
                .or(machine.cwd.as_deref()),
        )?;
        let root = home
            .to_str()
            .ok_or_else(|| failure("invalid home directory"))?;
        let runtime = run_dir
            .to_str()
            .ok_or_else(|| failure("invalid runtime directory"))?;
        let mut env = Environment::from([
            ("HOME".into(), root.into()),
            (
                "USER".into(),
                std::env::var("USER").unwrap_or_else(|_| "ec2-user".into()),
            ),
            ("LANG".into(), "C.UTF-8".into()),
            ("KLEYA_RUNTIME_DIR".into(), runtime.into()),
            (
                "PATH".into(),
                format!(
                    "{root}/.local/bin:{root}/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
                ),
            ),
        ]);
        env.extend(machine.env.clone());
        if let Some(job) = job {
            env.extend(job.env.clone());
        }
        let memory = machine.memory;
        Ok(Self { cwd, env, memory })
    }

    /// Apply clean `current_dir` and `env_clear` + `envs` to a `tokio::process::Command`.
    pub fn configure(&self, cmd: &mut Command) {
        cmd.current_dir(&self.cwd).env_clear().envs(&self.env);
    }
}

static ESCALATING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

fn escalating() -> std::sync::MutexGuard<'static, usize> {
    ESCALATING.0.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Escalation;
impl Escalation {
    fn begin() -> Self {
        *escalating() += 1;
        Self
    }
}
impl Drop for Escalation {
    fn drop(&mut self) {
        let mut left = escalating();
        *left = left.saturating_sub(1);
        ESCALATING.1.notify_all();
    }
}

/// Wait up to `limit` for every cancelling process group to exit or receive `SIGKILL`.
#[must_use]
pub fn settle(limit: Duration) -> bool {
    let (left, _) = ESCALATING
        .1
        .wait_timeout_while(escalating(), limit, |left| *left > 0)
        .unwrap_or_else(PoisonError::into_inner);
    *left == 0
}

/// Time that a program has to end after `SIGTERM`, before it gets `SIGKILL`.
const END_GRACE: Duration = Duration::from_secs(5);
/// Time between two looks whether a program that was told to end has done so.
const END_POLL: Duration = Duration::from_millis(100);
/// Time for which the output of such a program is still read. Longer than the program can live, and
/// bounded, because a process that has left its group can keep the output open.
const DISCARD_LIMIT: Duration = Duration::from_secs(6);
const _: () = assert!(END_POLL.as_millis() * 10 < END_GRACE.as_millis());
const _: () = assert!(END_GRACE.as_millis() < DISCARD_LIMIT.as_millis());

/// Guard owning a child's Unix process group (`SIGTERM` -> 5s -> `SIGKILL` on drop).
struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn new(id: Option<u32>) -> Result<Self> {
        let raw = id
            .and_then(|n| i32::try_from(n).ok())
            .filter(|&pid| pid > 1)
            .ok_or_else(protocol)?;
        Ok(Self(Some(Pid::from_raw(raw))))
    }

    fn complete(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            let _ = killpg(group, Signal::SIGTERM);
            let escalation = Escalation::begin();
            std::thread::spawn(move || {
                let _escalation = escalation;
                let told = Instant::now();
                while told.elapsed() < END_GRACE {
                    if killpg(group, None).is_err() {
                        return;
                    }
                    std::thread::sleep(END_POLL);
                }
                let _ = killpg(group, Signal::SIGKILL);
            });
        }
    }
}

/// The output of a child. If it is dropped before the child has closed it, what still comes is read
/// and discarded for [`DISCARD_LIMIT`]. A program that is told to end and says so would otherwise
/// be killed by `SIGPIPE` before it has cleaned up.
struct ChildOutput<R: AsyncRead + Unpin + Send + 'static>(Option<R>);

impl<R: AsyncRead + Unpin + Send + 'static> ChildOutput<R> {
    /// Copy the output to `stream` until the child closes it.
    async fn pump<W: AsyncWrite + Unpin + Send>(&mut self, stream: W, zstd: bool) -> Result<()> {
        let reader = self.0.as_mut().ok_or_else(protocol)?;
        pump_output(reader, stream, zstd).await?;
        self.0 = None;
        Ok(())
    }
}

impl<R: AsyncRead + Unpin + Send + 'static> Drop for ChildOutput<R> {
    fn drop(&mut self) {
        let Some(mut reader) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let mut nobody = tokio::io::sink();
                let discard = tokio::io::copy(&mut reader, &mut nobody);
                let _ = tokio::time::timeout(DISCARD_LIMIT, discard).await;
            });
        }
    }
}

/// Copy an async reader onto a stream with `256 KiB` gathering and optional zstd framing.
///
/// # Errors
///
/// Returns I/O or channel interruption errors.
pub async fn pump_output<R, W>(mut reader: R, stream: W, zstd: bool) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send,
{
    let stream = BufWriter::with_capacity(GATHER_BYTES, stream);
    let mut stream = codec::writer(stream, zstd);
    tokio::io::copy(&mut reader, &mut stream).await?;
    stream.shutdown().await.map_err(channel_error)
}

async fn pump_input<R: AsyncRead + Unpin>(
    mut rx: R,
    mut stdin: tokio::process::ChildStdin,
) -> Result<()> {
    if let Err(e) = tokio::io::copy(&mut rx, &mut stdin).await {
        if e.kind() != io::ErrorKind::BrokenPipe {
            return Err(e.into());
        }
    }
    drop(stdin);
    std::future::pending().await
}

fn spawn_piped(
    settings: &Settings,
    program: &Program,
    interactive: bool,
) -> Result<tokio::process::Child> {
    let mut cmd = Command::new(program.executable());
    settings.configure(&mut cmd);
    cmd.args(program.arguments())
        .process_group(0)
        .stdin(if interactive {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(start_error)
}

/// Bridged unidirectional streams for one pipe-mode child process.
pub struct PipeStreams<W1, W2, R> {
    /// Outbound stdout (`OUTPUT`) stream.
    pub stdout: W1,
    /// Outbound stderr (`STDERR`) stream.
    pub stderr: W2,
    /// Optional inbound stdin (`INPUT`) stream (`None` for job steps).
    pub stdin: Option<R>,
}

/// Supervise one pipe-mode child process over bridged `OUTPUT`, `STDERR`, and optional `INPUT` streams.
///
/// `begin` runs immediately before spawning the child (after `INPUT` has arrived if interactive).
///
/// # Errors
///
/// Returns spawn, stream, cancellation, or protocol errors.
pub async fn run_pipes<W1, W2, R>(
    streams: PipeStreams<W1, W2, R>,
    control: &mut ControlChannel,
    settings: &Settings,
    program: &Program,
    zstd: bool,
    begin: impl FnOnce() -> Result<()>,
) -> Result<i32>
where
    W1: AsyncWrite + Unpin + Send,
    W2: AsyncWrite + Unpin + Send,
    R: AsyncRead + Unpin + Send,
{
    let PipeStreams {
        stdout: out_stream,
        stderr: err_stream,
        stdin: in_stream,
    } = streams;
    let interactive = in_stream.is_some();
    let mut child = match begin().and_then(|()| spawn_piped(settings, program, interactive)) {
        Ok(child) => child,
        Err(e) => {
            let empty = tokio::io::empty;
            let _ = tokio::join!(
                pump_output(empty(), out_stream, zstd),
                pump_output(empty(), err_stream, zstd)
            );
            return Err(e);
        }
    };
    let mut group = ProcessGroup::new(child.id())?;
    // Dropped before the group, so that the output is still read when the program is told to end.
    let mut stdout = ChildOutput(Some(child.stdout.take().ok_or_else(protocol)?));
    let mut stderr = ChildOutput(Some(child.stderr.take().ok_or_else(protocol)?));
    let stdin = child.stdin.take();

    let feed = async {
        if let (Some(stdin), Some(rx)) = (stdin, in_stream) {
            pump_input(codec::reader(rx, zstd), stdin).await
        } else {
            std::future::pending().await
        }
    };
    let wait = async {
        let (status, (), ()) = tokio::try_join!(
            async { Ok::<_, kleya_core::Error>(child.wait().await?) },
            stdout.pump(out_stream, zstd),
            stderr.pump(err_stream, zstd),
        )?;
        Ok::<_, kleya_core::Error>(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        )
    };
    tokio::select! {
        result = wait => {
            let code = result?;
            group.complete();
            program.outcome(code)
        }
        result = feed => {
            result?;
            Err(protocol())
        }
        _ = control.receive() => Err(failure("execution cancelled")),
    }
}

async fn pump_blocking_reader<W: AsyncWrite + Unpin>(
    mut source: impl Read + Send + 'static,
    stream: &mut W,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel(QUEUE_SLOTS);
    std::thread::Builder::new().spawn(move || loop {
        let mut bytes = vec![0; CHUNK_BYTES];
        match source.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => bytes.truncate(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                break;
            }
        }
        if tx.blocking_send(Ok(bytes)).is_err() {
            break;
        }
    })?;
    while let Some(data) = rx.recv().await {
        stream.write_all(&data?).await.map_err(channel_error)?;
        if rx.is_empty() {
            stream.flush().await.map_err(channel_error)?;
        }
    }
    Ok(())
}

async fn pump_blocking_writer<R: AsyncRead + Unpin>(
    mut stream: R,
    mut sink: impl Write + Send + 'static,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE_SLOTS);
    let worker = tokio::task::spawn_blocking(move || {
        while let Some(data) = rx.blocking_recv() {
            sink.write_all(&data)?;
            sink.flush()?;
        }
        Ok::<_, io::Error>(())
    });
    let mut buf = vec![0; CHUNK_BYTES];
    loop {
        let n = stream.read(&mut buf).await.map_err(channel_error)?;
        if n == 0 {
            break;
        }
        tx.send(buf[..n].to_vec()).await.map_err(channel_error)?;
    }
    drop(tx);
    worker.await.map_err(channel_error)??;
    Ok(())
}

struct PtyChild {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    group: ProcessGroup,
}

fn spawn_pty(settings: &Settings, program: &Program, size: TerminalSize) -> Result<PtyChild> {
    let pair = portable_pty::native_pty_system()
        .openpty(to_pty_size(size))
        .map_err(channel_error)?;
    let mut cmd = CommandBuilder::new(program.executable());
    cmd.args(program.arguments());
    cmd.env_clear();
    for (k, v) in &settings.env {
        cmd.env(k, v);
    }
    cmd.cwd(&settings.cwd);
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|_| failure("PTY child failed to start"))?;
    let group = ProcessGroup::new(child.process_id())?;
    Ok(PtyChild {
        master: pair.master,
        child,
        group,
    })
}

/// Supervise one PTY-mode child process over bridged `OUTPUT` and `INPUT` streams,
/// handling `NodeFrame::Resize` and `Cancel`.
///
/// # Errors
///
/// Returns PTY spawn, resize, stream, or cancellation errors.
pub async fn run_pty<W, R>(
    mut out_stream: W,
    in_stream: R,
    control: &mut ControlChannel,
    settings: Settings,
    program: Program,
    size: TerminalSize,
    begin: impl FnOnce() -> Result<()>,
) -> Result<i32>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    begin()?;
    let start = move || (spawn_pty(&settings, &program, size), program);
    let start = tokio::task::spawn_blocking(start);
    let (started, program) = start.await.map_err(channel_error)?;
    let PtyChild {
        master,
        child,
        mut group,
    } = started?;

    let pid = group.0.ok_or_else(protocol)?;
    let wait = tokio::task::spawn_blocking(move || {
        use nix::sys::wait::{waitpid, WaitStatus};
        let _child = child;
        loop {
            match waitpid(pid, None) {
                Ok(WaitStatus::Exited(_, status)) => return Ok(status),
                Ok(WaitStatus::Signaled(_, signal, _)) => return Ok(128 + signal as i32),
                Err(nix::errno::Errno::EINTR) | Ok(_) => (),
                Err(e) => return Err(kleya_core::Error::from(io::Error::from(e))),
            }
        }
    });

    let reader = master.try_clone_reader().map_err(channel_error)?;
    let writer = master.take_writer().map_err(channel_error)?;

    let run = async {
        let mut wait = wait;
        let status = {
            let copy = pump_blocking_reader(reader, &mut out_stream);
            tokio::pin!(copy);
            tokio::select! {
                result = &mut copy => {
                    result?;
                    (&mut wait).await.map_err(channel_error)??
                }
                status = &mut wait => {
                    let status = status.map_err(channel_error)??;
                    let _ = tokio::time::timeout(PTY_DRAIN_TIMEOUT, &mut copy).await;
                    status
                }
            }
        };
        out_stream.shutdown().await.map_err(channel_error)?;
        Ok::<_, kleya_core::Error>(status)
    };
    let feed = async {
        pump_blocking_writer(in_stream, writer).await?;
        std::future::pending::<Result<()>>().await
    };
    let ctrl = async {
        let master = master;
        loop {
            match control.receive().await? {
                NodeFrame::Resize { size } => {
                    master.resize(to_pty_size(size)).map_err(channel_error)?;
                }
                _ => return Err(failure("PTY cancelled")),
            }
        }
    };
    tokio::select! {
        result = run => {
            let code = result?;
            group.complete();
            program.outcome(code)
        }
        result = feed => {
            result?;
            Err(protocol())
        }
        result = ctrl => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::BufRead as _, os::unix::process::CommandExt as _};

    /// A program writes for as long as it may live after it was told to end, and a bit less long
    /// than its output is read.
    #[tokio::test(start_paused = true)]
    async fn output_that_nobody_wants_is_read_for_a_limited_time() {
        for (after, is_read) in [
            (END_GRACE, true),
            (Duration::from_millis(5_999), true),
            (Duration::from_millis(6_001), false),
        ] {
            let (mut program, output) = tokio::io::duplex(1);
            drop(ChildOutput(Some(output)));
            program.write_all(b"ending\n").await.unwrap();
            tokio::time::sleep(after).await;
            assert_eq!(program.write_all(b"ended\n").await.is_ok(), is_read);
        }
    }

    #[tokio::test]
    async fn output_is_let_go_once_the_program_has_closed_it() {
        let (mut program, output) = tokio::io::duplex(16);
        let mut output = ChildOutput(Some(output));
        program.write_all(b"done\n").await.unwrap();
        drop(program);
        let mut shown = Vec::new();
        output.pump(&mut shown, false).await.unwrap();
        assert_eq!(shown, b"done\n");
        assert!(output.0.is_none());
        assert!(output.pump(&mut shown, false).await.is_err());
    }

    #[test]
    fn programs_get_the_runtime_directory_unless_a_document_replaces_it() -> Result<()> {
        let home = tempfile::tempdir()?;
        let run = Path::new("/run/kleya");
        let mut machine = RemoteMachine::parse(br#"{"version":1}"#)?;
        let runtime_dir = |machine: &RemoteMachine| {
            let settings = Settings::resolve(home.path(), run, machine, None)?;
            Ok::<_, kleya_core::Error>(settings.env.get("KLEYA_RUNTIME_DIR").cloned())
        };
        assert_eq!(runtime_dir(&machine)?.as_deref(), Some("/run/kleya"));
        let other = ("KLEYA_RUNTIME_DIR".into(), "/tmp/other".into());
        machine.env.extend([other]);
        assert_eq!(runtime_dir(&machine)?.as_deref(), Some("/tmp/other"));
        Ok(())
    }

    #[test]
    fn a_runtime_directory_that_is_not_text_is_refused() -> Result<()> {
        use std::os::unix::ffi::OsStrExt as _;
        let home = tempfile::tempdir()?;
        let run = Path::new(std::ffi::OsStr::from_bytes(b"/run/\xff"));
        let machine = RemoteMachine::parse(br#"{"version":1}"#)?;
        let refused = Settings::resolve(home.path(), run, &machine, None);
        let reason = refused.err().map_or_default(|e| e.to_string());
        assert!(reason.contains("invalid runtime directory"), "{reason}");
        Ok(())
    }

    #[test]
    fn group_ignoring_sigterm_is_sigkilled_and_settled() -> Result<()> {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; sleep 20"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let out = child.stdout.take().ok_or_else(protocol)?;
        let mut line = String::new();
        io::BufReader::new(out).read_line(&mut line)?;
        assert_eq!(line.trim(), "ready");

        drop(ProcessGroup::new(Some(child.id()))?);
        assert!(child.try_wait()?.is_none());
        assert!(settle(Duration::from_secs(30)));

        let mut status = None;
        for _ in 0..100 {
            status = child.try_wait()?;
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = status.ok_or_else(protocol)?;
        assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
        Ok(())
    }
}

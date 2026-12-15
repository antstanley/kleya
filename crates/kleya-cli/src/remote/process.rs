//! Supervision for one foreground child. Each channel has independent backpressure.
use super::{
    codec, failure, storage,
    wire::{self, channel_error, protocol, Control, Frame, Size},
};
use iroh::endpoint::{Connection, SendStream};
use kleya_core::{
    remote::{validate_argv, Environment, RemoteJob, RemoteMachine},
    Result,
};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use portable_pty::{CommandBuilder, MasterPty};
use std::{
    io::{self, Read, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
    sync::mpsc,
};

pub struct Settings {
    pub cwd: PathBuf,
    pub env: Environment,
}

impl Settings {
    pub fn resolve(home: &Path, machine: &RemoteMachine, job: Option<&RemoteJob>) -> Result<Self> {
        let cwd = storage::cwd(
            home,
            job.and_then(|j| j.cwd.as_deref())
                .or(machine.cwd.as_deref()),
        )?;
        let root = home
            .to_str()
            .ok_or_else(|| failure("invalid home directory"))?;
        let mut env = Environment::from([
            ("HOME".into(), root.into()),
            (
                "USER".into(),
                std::env::var("USER").unwrap_or_else(|_| "ec2-user".into()),
            ),
            ("LANG".into(), "C.UTF-8".into()),
            (
                "PATH".into(),
                format!("{root}/.local/bin:{root}/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
            ),
        ]);
        env.extend(machine.env.clone());
        if let Some(job) = job {
            env.extend(job.env.clone());
        }
        Ok(Self { cwd, env })
    }
    pub fn configure(&self, cmd: &mut Command) {
        cmd.current_dir(&self.cwd).env_clear().envs(&self.env);
    }
}

// Keep the group alive until all output is drained. Dropping a future (including
// on heartbeat loss) must also terminate the associated processes.
struct Group(Option<Pid>);
impl Group {
    fn new(id: Option<u32>) -> Result<Self> {
        let id = id
            .and_then(|n| i32::try_from(n).ok())
            .filter(|&id| id > 1)
            .ok_or_else(protocol)?;
        Ok(Self(Some(Pid::from_raw(id))))
    }
    fn complete(&mut self) {
        self.0 = None;
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            let _ = killpg(group, Signal::SIGTERM);
            std::thread::spawn(move || {
                for _ in 0..50 {
                    if killpg(group, None).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = killpg(group, Signal::SIGKILL);
            });
        }
    }
}

/// Output gathered into one write to the transport. The transport walks its
/// unacknowledged writes for every packet, so many small ones cost a core.
pub(super) const GATHER: usize = 256 * 1024;

pub(super) async fn output(
    mut reader: impl AsyncRead + Unpin,
    stream: SendStream,
    zstd: bool,
) -> Result<()> {
    let stream = tokio::io::BufWriter::with_capacity(GATHER, stream);
    let mut stream = codec::writer(stream, zstd);
    // The copy flushes whenever the child has nothing more ready to read.
    tokio::io::copy(&mut reader, &mut stream).await?;
    // Ends a compressed frame, then finishes the stream.
    stream.shutdown().await.map_err(channel_error)
}
async fn input(
    mut rx: impl AsyncRead + Unpin,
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

fn spawn(settings: &Settings, argv: &[String], interactive: bool) -> Result<tokio::process::Child> {
    let mut cmd = Command::new(&argv[0]);
    settings.configure(&mut cmd);
    cmd.args(&argv[1..])
        .process_group(0)
        .stdin(if interactive {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => failure("program not found"),
            io::ErrorKind::PermissionDenied => failure("program is not executable"),
            _ => e.into(),
        })
}

/// `begin` is called once the program is about to start, and may refuse.
pub async fn pipes(
    c: &Connection,
    ch: &mut Control,
    settings: &Settings,
    argv: &[String],
    interactive: bool,
    zstd: bool,
    begin: impl FnOnce() -> Result<()>,
) -> Result<i32> {
    validate_argv(argv)?;
    let out = wire::writer(c, wire::OUTPUT).await?;
    let err = wire::writer(c, wire::STDERR).await?;
    // The controller sends this stream once it has read that the service is
    // ready, so nothing is run for a controller that never got that far. The
    // stream is consumed even when a fast child exits before reading.
    let incoming = if interactive {
        Some(wire::reader(c, wire::INPUT).await?)
    } else {
        None
    };
    let mut child = match begin().and_then(|()| spawn(settings, argv, interactive)) {
        Ok(child) => child,
        Err(e) => {
            // End both streams whole, so that this reason is what is reported.
            let nothing = tokio::io::empty;
            let _ = tokio::join!(output(nothing(), out, zstd), output(nothing(), err, zstd));
            return Err(e);
        }
    };
    let mut group = Group::new(child.id())?;
    let stdout = child.stdout.take().ok_or_else(protocol)?;
    let stderr = child.stderr.take().ok_or_else(protocol)?;
    let stdin = child.stdin.take();
    let pump = async {
        if let (Some(stdin), Some(rx)) = (stdin, incoming) {
            input(codec::reader(rx, zstd), stdin).await
        } else {
            std::future::pending().await
        }
    };
    let wait = async {
        let (status, (), ()) = tokio::try_join!(
            async { Ok::<_, kleya_core::Error>(child.wait().await?) },
            output(stdout, out, zstd),
            output(stderr, err, zstd)
        )?;
        Ok::<_, kleya_core::Error>(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        )
    };
    tokio::select! {
    result=wait=>{let code=result?;group.complete();Ok(code)}
    result=pump=>{result?;Err(protocol())}
    _=ch.receive()=>Err(failure("execution cancelled")),
    }
}

const CHUNK: usize = 16 * 1024;
const DRAIN: Duration = Duration::from_millis(500);
const QUEUE: usize = 8;

/// Blocking OS descriptors have dedicated workers, never the async runtime's
/// stdin handle (which otherwise prevents shutdown while a read is pending).
pub async fn source(
    source: impl Read + Send + 'static,
    mut stream: impl AsyncWrite + Unpin,
) -> Result<()> {
    pump(source, &mut stream).await?;
    stream.shutdown().await.map_err(channel_error)
}

/// Copy until end of input, leaving the stream open for the caller to finish.
async fn pump(
    mut source: impl Read + Send + 'static,
    stream: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel(QUEUE);
    std::thread::Builder::new().spawn(move || loop {
        let mut bytes = vec![0; CHUNK];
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
            // A compressing stream holds bytes back until it is flushed.
            stream.flush().await.map_err(channel_error)?;
        }
    }
    Ok(())
}

pub async fn sink(
    mut stream: impl AsyncRead + Unpin,
    mut sink: impl Write + Send + 'static,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    let worker = tokio::task::spawn_blocking(move || {
        while let Some(data) = rx.blocking_recv() {
            sink.write_all(&data)?;
            sink.flush()?;
        }
        Ok::<_, io::Error>(())
    });
    let mut buf = vec![0; CHUNK];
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

struct Terminal {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    group: Group,
}

fn spawn_pty(settings: &Settings, argv: &[String], size: Size) -> Result<Terminal> {
    let pair = portable_pty::native_pty_system()
        .openpty(size.into())
        .map_err(channel_error)?;
    let mut cmd = CommandBuilder::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.env_clear();
    for (key, value) in &settings.env {
        cmd.env(key, value);
    }
    cmd.cwd(&settings.cwd);
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|_| failure("PTY child failed to start"))?;
    let group = Group::new(child.process_id())?;
    Ok(Terminal {
        master: pair.master,
        child,
        group,
    })
}

/// `begin` is called once the program is about to start, and may refuse.
pub async fn pty(
    c: &Connection,
    ch: &mut Control,
    settings: Settings,
    argv: Vec<String>,
    size: Size,
    begin: impl FnOnce() -> Result<()>,
) -> Result<i32> {
    validate_argv(&argv)?;
    let mut output = wire::writer(c, wire::OUTPUT).await?;
    // As for pipes, the program starts only for a controller that has read
    // that the service is ready and sent this stream.
    let input = wire::reader(c, wire::INPUT).await?;
    begin()?;
    let Terminal {
        master,
        child,
        mut group,
    } = tokio::task::spawn_blocking(move || spawn_pty(&settings, &argv, size))
        .await
        .map_err(channel_error)??;
    // portable-pty converts a Unix signal into a localized description and
    // exit code 1. Reap the direct child by PID to preserve shell status.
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
            let copy = pump(reader, &mut output);
            tokio::pin!(copy);
            tokio::select! {
                result = &mut copy => {
                    result?;
                    (&mut wait).await.map_err(channel_error)??
                }
                status = &mut wait => {
                    let status = status.map_err(channel_error)??;
                    // The session ends with its foreground program. A background
                    // job may keep the terminal open indefinitely, so only
                    // collect output that is already on its way.
                    let _ = tokio::time::timeout(DRAIN, &mut copy).await;
                    status
                }
            }
        };
        output.finish().map_err(channel_error)?;
        Ok::<_, kleya_core::Error>(status)
    };
    let feed = async {
        sink(input, writer).await?;
        std::future::pending::<Result<()>>().await
    };
    let control = async {
        loop {
            match ch.receive().await? {
                Frame::Resize(size) => master.resize(size.into()).map_err(channel_error)?,
                _ => return Err(failure("PTY cancelled")),
            }
        }
    };
    tokio::select! {
    result=run=>{let code=result?;group.complete();Ok(code)}
    result=feed=>{result?;Err(protocol())}
    result=control=>result,
    }
}

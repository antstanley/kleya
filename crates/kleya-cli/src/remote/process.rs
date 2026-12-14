//! Supervision for one foreground child. Each channel has independent backpressure.
use super::{
    failure, storage,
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
    sync::{mpsc, Notify},
};

pub struct Settings {
    pub cwd: PathBuf,
    pub env: Environment,
}

/// Measurement only: a machine environment with this variable set to 1
/// restores the relay order in which no output moved before INPUT arrived.
const GATED: &str = "KLEYA_GATED_INPUT";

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
    fn gated(&self) -> bool {
        self.env.get(GATED).is_some_and(|v| v == "1")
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

async fn output(mut reader: impl AsyncRead + Unpin, mut stream: SendStream) -> Result<()> {
    tokio::io::copy(&mut reader, &mut stream).await?;
    stream.finish().map_err(channel_error)
}
async fn input(
    mut rx: iroh::endpoint::RecvStream,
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

/// `opened` is set once a stream exists for this program. A failure from then
/// on may leave a stream the controller never took, so the caller must end
/// the session instead of offering it to another command.
pub async fn pipes(
    c: &Connection,
    ch: &mut Control,
    settings: &Settings,
    argv: &[String],
    interactive: bool,
    opened: &mut bool,
) -> Result<i32> {
    validate_argv(argv)?;
    let mut cmd = Command::new(&argv[0]);
    settings.configure(&mut cmd);
    let mut child = cmd
        .args(&argv[1..])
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
        })?;
    let mut group = Group::new(child.id())?;
    let stdout = child.stdout.take().ok_or_else(protocol)?;
    let stderr = child.stderr.take().ok_or_else(protocol)?;
    let stdin = child.stdin.take();
    // Opening OUTPUT tells the controller that the program started, and it
    // may wait for that before it opens INPUT. Nothing above this line may
    // open a stream: a controller that sees a failure before OUTPUT keeps
    // the session for its next command.
    *opened = true;
    let out = wire::writer(c, wire::OUTPUT).await?;
    let err = wire::writer(c, wire::STDERR).await?;
    let early = if stdin.is_some() && settings.gated() {
        Some(wire::reader(c, wire::INPUT).await?)
    } else {
        None
    };
    // Output is relayed while INPUT is still on its way. The status waits for
    // it, so this command's stream is consumed even when a fast child exits
    // before reading and the next command cannot mistake it for its own.
    let accepted = Notify::new();
    let pump = async {
        let Some(stdin) = stdin else {
            return std::future::pending().await;
        };
        let rx = match early {
            Some(rx) => rx,
            None => wire::reader(c, wire::INPUT).await?,
        };
        accepted.notify_one();
        input(rx, stdin).await
    };
    let wait = async {
        let (status, (), ()) = tokio::try_join!(
            async { Ok::<_, kleya_core::Error>(child.wait().await?) },
            output(stdout, out),
            output(stderr, err)
        )?;
        if interactive {
            accepted.notified().await;
        }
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

pub async fn pty(
    c: &Connection,
    ch: &mut Control,
    settings: Settings,
    argv: Vec<String>,
    size: Size,
    opened: &mut bool,
) -> Result<i32> {
    validate_argv(&argv)?;
    let gated = settings.gated();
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
    // The same start signal and ordering as pipe mode.
    *opened = true;
    let mut output = wire::writer(c, wire::OUTPUT).await?;
    let early = if gated {
        Some(wire::reader(c, wire::INPUT).await?)
    } else {
        None
    };
    let accepted = Notify::new();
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
        accepted.notified().await;
        Ok::<_, kleya_core::Error>(status)
    };
    let feed = async {
        let input = match early {
            Some(rx) => rx,
            None => wire::reader(c, wire::INPUT).await?,
        };
        accepted.notify_one();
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

//! Local session. Only readiness has a startup deadline. Once dispatched,
//! an operation is never automatically repeated.
use super::{
    copy, failure, invalid,
    pairing::Admission,
    process,
    storage::JobInput,
    terminal, trust,
    wire::{self, protocol, ClientControl, Control, Frame, Payload, Request},
};
use iroh::{endpoint::Connection, Endpoint};
use kleya_core::{
    model::instance::InstanceId,
    remote::{validate_argv, FRAME_MAX},
    Error, Result,
};
use std::{
    cell::Cell,
    io::{self, Write},
    time::Duration,
};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

pub enum Action {
    Enroll,
    Configure(Vec<u8>),
    Apply(JobInput),
    Exec(Vec<String>, bool),
    Shell,
    Terminal(Vec<String>),
    Revoke,
    Download(Box<copy::Download>),
    Upload(Box<copy::Upload>),
}

// The service is trusted, but its text still reaches a terminal.
pub(super) fn printable(reason: &str) -> String {
    reason
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

fn response(frame: Frame) -> Result<Frame> {
    match frame {
        Frame::Invalid(reason) => Err(invalid(&format!(
            "remote rejected the request: {}",
            printable(&reason)
        ))),
        Frame::Failed(reason) => Err(Error::Io(io::Error::other(format!(
            "remote execution failed: {}",
            printable(&reason)
        )))),
        other => Ok(other),
    }
}

/// Prefix every line of one job channel, including lines split across reads.
struct Label<W> {
    step: u16,
    channel: &'static str,
    midline: bool,
    out: W,
}
impl<W: Write> Label<W> {
    fn new(step: u16, channel: &'static str, out: W) -> Self {
        Self {
            step,
            channel,
            midline: false,
            out,
        }
    }
}
impl<W: Write> Write for Label<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // One buffer per read keeps a line whole against the other channel.
        let mut text = Vec::with_capacity(bytes.len() + 32);
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if !self.midline {
                write!(text, "[step {} {}] ", self.step, self.channel)?;
            }
            text.extend_from_slice(line);
            self.midline = !line.ends_with(b"\n");
        }
        self.out.write_all(&text)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

// The CLI still owns terminal state, cancellation, enrollment and operation
// ordering. Each payload has its own flow-controlled stream on both transports.
enum Link<'a> {
    Direct(&'a Connection),
    Local(&'a std::path::Path),
}

impl Link<'_> {
    async fn reader(&self, role: u8) -> Result<Box<dyn tokio::io::AsyncRead + Unpin>> {
        match self {
            Self::Direct(c) => Ok(Box::new(wire::reader(c, role).await?)),
            Self::Local(path) => Ok(Box::new(super::broker::stream(path, role).await?)),
        }
    }

    async fn writer(&self, role: u8) -> Result<Box<dyn tokio::io::AsyncWrite + Unpin>> {
        match self {
            Self::Direct(c) => Ok(Box::new(wire::writer(c, role).await?)),
            Self::Local(path) => Ok(Box::new(super::broker::stream(path, role).await?)),
        }
    }

    async fn upload(&self, role: u8, data: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut tx = self.writer(role).await?;
        tx.write_all(data).await?;
        tx.shutdown().await?;
        Ok(())
    }
}

async fn step(conn: &Link<'_>, ch: &mut ClientControl, n: u16) -> Result<()> {
    let drain = async {
        let out = conn.reader(wire::OUTPUT).await?;
        let err = conn.reader(wire::STDERR).await?;
        tokio::try_join!(
            process::sink(out, Label::new(n, "stdout", io::stderr())),
            process::sink(err, Label::new(n, "stderr", io::stderr()))
        )?;
        Ok(())
    };
    let done = async {
        match ch.receive().await? {
            Frame::StepDone => Ok(()),
            Frame::Failed(reason) | Frame::Invalid(reason) => Err(Error::Io(io::Error::other(
                format!("remote step {n} failed: {}", printable(&reason)),
            ))),
            _ => Err(protocol()),
        }
    };
    tokio::try_join!(drain, done)?;
    ch.send(&Frame::Drained).await
}

async fn job(conn: &Link<'_>, ch: &mut ClientControl, job: JobInput) -> Result<i32> {
    conn.upload(wire::JOB, &job.document).await?;
    if let Some(script) = job.script {
        conn.upload(wire::SCRIPT, &script).await?;
    }
    let mut number = 0;
    loop {
        match response(ch.receive().await?)? {
            Frame::Step(n) if n == number + 1 && n <= 65 => {
                number = n;
                step(conn, ch, n).await?;
            }
            Frame::Finished(0) if number != 0 => return Ok(0),
            Frame::Finished(code) => {
                return Err(Error::Io(io::Error::other(format!(
                    "remote step {number} exited with status {code}"
                ))))
            }
            _ => return Err(protocol()),
        }
    }
}

async fn forward_input(
    conn: &Link<'_>,
    tx: &mut (impl tokio::io::AsyncWrite + Unpin),
    pty: bool,
) -> Result<()> {
    let mut changes =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let feed = async {
        let stream = conn.writer(wire::INPUT).await?;
        // A child may stop reading early. Its output and status are still authoritative.
        let _ = process::source(io::stdin(), stream).await;
        std::future::pending::<Result<()>>().await
    };
    let resize = async {
        while changes.recv().await.is_some() {
            if pty {
                wire::send(tx, &Frame::Resize(terminal::dimensions()?)).await?;
            }
        }
        Err(protocol())
    };
    tokio::select! {r=feed=>r,r=resize=>r}
}

async fn foreground(conn: &Link<'_>, ch: &mut ClientControl, pty: bool) -> Result<i32> {
    let _raw = if pty {
        Some(terminal::RawTerminal::enter()?)
    } else {
        None
    };
    let output = async {
        let out = conn.reader(wire::OUTPUT).await?;
        if pty {
            process::sink(out, io::stdout()).await?;
        } else {
            let err = conn.reader(wire::STDERR).await?;
            tokio::try_join!(
                process::sink(out, io::stdout()),
                process::sink(err, io::stderr())
            )?;
        }
        Ok(())
    };
    let status = async {
        match response(wire::receive(&mut ch.rx).await?)? {
            Frame::Finished(code) => Ok(code),
            _ => Err(protocol()),
        }
    };
    tokio::select! {
    result=forward_input(conn,&mut ch.tx,pty)=>{result?;Err(protocol())}
    result=async{tokio::try_join!(output,status)}=>Ok(result?.1),
    }
}

impl Action {
    pub(super) fn validate(&self) -> Result<()> {
        let (Self::Exec(args, _) | Self::Terminal(args)) = self else {
            return Ok(());
        };
        validate_argv(args)?;
        let frame = Frame::Start {
            id: "0".repeat(64),
            request: self.request()?,
        };
        if serde_json::to_vec(&frame).map_err(|_| protocol())?.len() > FRAME_MAX {
            return Err(invalid(
                "remote command exceeds the 64 KiB control frame limit",
            ));
        }
        Ok(())
    }

    /// Local work that waits until the session is admitted and ready.
    async fn prepare(&mut self) -> Result<()> {
        if let Self::Download(copy) = self {
            copy.prepare().await?;
        }
        Ok(())
    }

    fn request(&self) -> Result<Request> {
        let term = || std::env::var("TERM").ok();
        Ok(match self {
            Self::Enroll => return Err(protocol()),
            Self::Configure(bytes) => Request::Configure(Payload::new(bytes)),
            Self::Apply(input) => Request::Apply {
                document: Payload::new(&input.document),
                script: input.script.as_deref().map(Payload::new),
            },
            Self::Exec(args, pty) => Request::Run {
                argv: args.clone(),
                pty: pty.then(terminal::dimensions).transpose()?,
                term: pty.then(term).flatten(),
            },
            Self::Shell => Request::Shell {
                size: terminal::dimensions()?,
                term: term(),
            },
            Self::Terminal(args) => Request::Terminal(args.clone()),
            Self::Revoke => Request::Revoke,
            Self::Download(copy) => copy.request(),
            Self::Upload(copy) => copy.request(),
        })
    }

    async fn finish(self, c: &Link<'_>, ch: &mut ClientControl) -> Result<i32> {
        match self {
            Self::Enroll => return Err(protocol()),
            Self::Apply(input) => return job(c, ch, input).await,
            Self::Configure(input) => c.upload(wire::MACHINE, &input).await?,
            Self::Shell => return foreground(c, ch, true).await,
            Self::Exec(_, pty) => return foreground(c, ch, pty).await,
            Self::Terminal(_) => {
                let Frame::Created(reference) = response(ch.receive().await?)? else {
                    return Err(protocol());
                };
                if reference.trim().is_empty() || reference.chars().any(char::is_control) {
                    return Err(protocol());
                }
                println!("{reference}");
                return Ok(0);
            }
            Self::Revoke => (),
            Self::Download(copy) => return copy.run(ch, c.reader(wire::FETCH)).await,
            Self::Upload(copy) => return copy.run(ch, c.writer(wire::STORE)).await,
        }
        if !matches!(response(ch.receive().await?)?, Frame::Finished(0)) {
            return Err(protocol());
        }
        Ok(0)
    }
}

fn expired(work: bool) -> Error {
    if work {
        Error::CloudInitFailed {
            status: "service readiness deadline exceeded".into(),
        }
    } else {
        failure("trust exchange timed out")
    }
}

async fn admit(endpoint: &Endpoint, a: &mut Admission<'_>) -> Result<(Connection, Control)> {
    loop {
        let incoming = endpoint.accept().await.ok_or_else(protocol)?;
        let Ok(Ok(conn)) = timeout(Duration::from_secs(10), incoming).await else {
            continue;
        };
        if let Some(ch) = a.accept(&conn).await? {
            return Ok((conn, ch));
        }
        conn.close(0u32.into(), b"not selected");
    }
}

// Dropping the operation future on heartbeat loss or cancellation must
// identify work whose completion cannot be established.
struct Unconfirmed<'a> {
    confirmed: bool,
    id: &'a str,
    instance: &'a str,
}
impl Drop for Unconfirmed<'_> {
    fn drop(&mut self) {
        if self.confirmed {
            return;
        }
        eprintln!(
            "outcome unknown for operation {} on {}",
            self.id, self.instance
        );
    }
}

async fn operations(
    c: &Link<'_>,
    ch: &mut ClientControl,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
    work: bool,
    settled: &Cell<Option<i32>>,
) -> Result<i32> {
    if work {
        timeout_at(deadline, async {
            ch.send(&Frame::Check).await?;
            if !matches!(ch.receive().await?, Frame::Ready(true)) {
                return Err(Error::CloudInitFailed {
                    status: "remote cloud-init failed".into(),
                });
            }
            Ok(())
        })
        .await
        .map_err(|_| expired(true))??;
    }
    let mut code = 0;
    for mut action in actions {
        if matches!(action, Action::Enroll) {
            continue;
        }
        action.prepare().await?;
        let revoke = matches!(action, Action::Revoke);
        // A download changes nothing on the box, so its outcome is never in doubt.
        let harmless = matches!(action, Action::Download(_));
        let id = hex::encode(trust::random()?);
        let request = action.request()?;
        ch.send(&Frame::Start {
            id: id.clone(),
            request,
        })
        .await?;
        let mut pending = Unconfirmed {
            confirmed: harmless,
            id: &id,
            instance: &a.record.instance,
        };
        let future = action.finish(c, ch);
        let result = if revoke {
            timeout_at(deadline, future)
                .await
                .map_err(|_| expired(false))?
        } else {
            future.await
        };
        let disconnected = matches!(&result, Err(Error::Io(e)) if matches!(e.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe |
            io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected));
        pending.confirmed = harmless
            || result.is_ok()
            || (!disconnected && !matches!(c, Link::Direct(conn) if conn.close_reason().is_some()));
        drop(pending);
        code = result?;
        if revoke {
            a.record.revoke(a.path)?;
            return Ok(0);
        }
        if code != 0 {
            break;
        }
    }
    // Every requested operation has reported its result. The closing
    // handshake is a courtesy: a command that stops the service or the box
    // must still return its own status.
    settled.set(Some(code));
    let close = async {
        ch.send(&Frame::Close).await?;
        ch.receive().await
    };
    let _ = timeout(Duration::from_secs(5), close).await;
    Ok(code)
}

pub async fn run(
    endpoint: &Endpoint,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<i32> {
    let work = actions
        .iter()
        .any(|op| !matches!(op, Action::Revoke | Action::Enroll))
        || actions.is_empty();
    let instance = InstanceId::new(&a.record.instance)?;
    let (c, ch) = tokio::select! {
    ()=cancel.cancelled()=>return Err(Error::Cancelled{instance}),
    r=timeout_at(deadline,admit(endpoint,a))=>r.map_err(|_|expired(work))??,
    };
    let mut ch = ch.boxed();
    let link = Link::Direct(&c);
    let settled = Cell::new(None);
    tokio::select! {
    biased;
    ()=cancel.cancelled()=>{c.close(1u32.into(),b"cancelled");Err(Error::Cancelled{instance})}
    r=operations(&link,&mut ch,a,actions,deadline,work,&settled)=>r,
    _=wire::heartbeat(&c,true)=>settled.get().ok_or_else(||failure("lost service heartbeat")),
    }
}

pub(super) async fn local(
    root: &std::path::Path,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<i32> {
    let instance = InstanceId::new(&a.record.instance)?;
    let work = actions.is_empty()
        || actions
            .iter()
            .any(|op| !matches!(op, Action::Revoke | Action::Enroll));
    let run = async {
        let mut ch = timeout_at(deadline, super::broker::acquire(root, a))
            .await
            .map_err(|_| expired(work))??;
        operations(
            &Link::Local(root),
            &mut ch,
            a,
            actions,
            deadline,
            work,
            &Cell::new(None),
        )
        .await
    };
    tokio::select! {
        biased;
        ()=cancel.cancelled()=>Err(Error::Cancelled{instance}),
        result=run=>result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_every_line_across_split_reads() -> io::Result<()> {
        let mut label = Label::new(3, "stdout", Vec::new());
        label.write_all(b"one\ntwo\npar")?;
        label.write_all(b"tial\n\xff")?;
        assert_eq!(
            label.out,
            b"[step 3 stdout] one\n[step 3 stdout] two\n[step 3 stdout] partial\n[step 3 stdout] \xff"
        );
        Ok(())
    }
    #[test]
    fn literal_command_limits_include_frame_overhead() -> Result<()> {
        let mut args = vec!["program".into()];
        args.resize(256, String::new());
        Action::Exec(args.clone(), false).validate()?;
        args.push(String::new());
        assert!(matches!(
            Action::Exec(args, false).validate(),
            Err(Error::ConfigInvalid { .. })
        ));
        for action in [
            Action::Exec(vec!["x".repeat(FRAME_MAX)], false),
            Action::Terminal(vec!["\"".repeat(FRAME_MAX / 2)]),
        ] {
            assert!(matches!(
                action.validate(),
                Err(Error::ConfigInvalid { .. })
            ));
        }
        Ok(())
    }
}

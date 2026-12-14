//! Local session. Only readiness has a startup deadline. Once dispatched,
//! an operation is never automatically repeated.
use super::{
    failure, invalid,
    pairing::Admission,
    process,
    storage::JobInput,
    terminal, trust,
    wire::{self, protocol, Control, Frame, Payload, Request},
};
use iroh::{endpoint::Connection, Endpoint};
use kleya_core::{
    model::instance::InstanceId,
    remote::{validate_argv, FRAME_MAX},
    Error, Result,
};
use std::{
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
}

fn response(frame: Frame) -> Result<Frame> {
    match frame {
        Frame::Invalid => Err(invalid(
            "remote input rejected or no terminal adapter configured",
        )),
        Frame::Failed => Err(failure("remote execution failed")),
        other => Ok(other),
    }
}

struct Label(u16, &'static str);
impl Write for Label {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut err = io::stderr().lock();
        write!(err, "[step {} {}] ", self.0, self.1)?;
        err.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

async fn step(conn: &Connection, ch: &mut Control, n: u16) -> Result<()> {
    let drain = async {
        let out = wire::reader(conn, wire::OUTPUT).await?;
        let err = wire::reader(conn, wire::STDERR).await?;
        tokio::try_join!(
            process::sink(out, Label(n, "stdout")),
            process::sink(err, Label(n, "stderr"))
        )?;
        Ok(())
    };
    let done = async {
        match ch.receive().await? {
            Frame::StepDone => Ok(()),
            Frame::Failed => Err(Error::Io(io::Error::other(format!(
                "remote step {n} failed"
            )))),
            _ => Err(protocol()),
        }
    };
    tokio::try_join!(drain, done)?;
    ch.send(&Frame::Drained).await
}

async fn job(conn: &Connection, ch: &mut Control, job: JobInput) -> Result<i32> {
    wire::upload(conn, wire::JOB, &job.document).await?;
    if let Some(script) = job.script {
        wire::upload(conn, wire::SCRIPT, &script).await?;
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
    conn: &Connection,
    tx: &mut iroh::endpoint::SendStream,
    pty: bool,
) -> Result<()> {
    let mut changes =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let feed = async {
        let stream = wire::writer(conn, wire::INPUT).await?;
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

async fn foreground(conn: &Connection, ch: &mut Control, pty: bool) -> Result<i32> {
    let _raw = if pty {
        Some(terminal::RawTerminal::enter()?)
    } else {
        None
    };
    let output = async {
        let out = wire::reader(conn, wire::OUTPUT).await?;
        if pty {
            process::sink(out, io::stdout()).await?;
        } else {
            let err = wire::reader(conn, wire::STDERR).await?;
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
        })
    }

    async fn finish(self, c: &Connection, ch: &mut Control) -> Result<i32> {
        match self {
            Self::Enroll => return Err(protocol()),
            Self::Apply(input) => return job(c, ch, input).await,
            Self::Configure(input) => wire::upload(c, wire::MACHINE, &input).await?,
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
    c: &Connection,
    ch: &mut Control,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
    work: bool,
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
    for action in actions {
        if matches!(action, Action::Enroll) {
            continue;
        }
        let revoke = matches!(action, Action::Revoke);
        let id = hex::encode(trust::random()?);
        let request = action.request()?;
        ch.send(&Frame::Start {
            id: id.clone(),
            request,
        })
        .await?;
        let mut pending = Unconfirmed {
            confirmed: false,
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
        pending.confirmed = result.is_ok() || (!disconnected && c.close_reason().is_none());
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
    let close = async {
        ch.send(&Frame::Close).await?;
        if !matches!(ch.receive().await?, Frame::Closed) {
            return Err(protocol());
        }
        Ok(())
    };
    if work {
        timeout(Duration::from_secs(30), close)
            .await
            .map_err(|_| failure("service close timed out"))??;
    } else {
        timeout_at(deadline, close)
            .await
            .map_err(|_| expired(false))??;
    }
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
    let (c, mut ch) = tokio::select! {
    ()=cancel.cancelled()=>return Err(Error::Cancelled{instance}),
    r=timeout_at(deadline,admit(endpoint,a))=>r.map_err(|_|expired(work))??,
    };
    tokio::select! {
    biased;
    ()=cancel.cancelled()=>{c.close(1u32.into(),b"cancelled");Err(Error::Cancelled{instance})}
    r=operations(&c,&mut ch,a,actions,deadline,work)=>r,
    _=wire::heartbeat(&c,true)=>Err(failure("lost service heartbeat")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

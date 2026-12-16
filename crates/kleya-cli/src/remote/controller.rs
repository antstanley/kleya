//! Local session. Only readiness has a startup deadline. Once dispatched,
//! an operation is never automatically repeated.
use super::{
    codec, copy, failure, invalid,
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
    collections::VecDeque,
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
    zstd: bool,
) -> Result<()> {
    let mut changes =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let feed = async {
        // The compressor writes a block in pieces. One write of each keeps
        // the transport from tracking every piece.
        let stream = conn.writer(wire::INPUT).await?;
        let stream = tokio::io::BufWriter::with_capacity(process::GATHER, stream);
        let stream = codec::writer(stream, zstd);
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

async fn foreground(conn: &Link<'_>, ch: &mut ClientControl, pty: bool, zstd: bool) -> Result<i32> {
    let _raw = if pty {
        Some(terminal::RawTerminal::enter()?)
    } else {
        None
    };
    let output = async {
        let out = codec::reader(conn.reader(wire::OUTPUT).await?, zstd);
        if pty {
            process::sink(out, io::stdout()).await?;
        } else {
            let err = codec::reader(conn.reader(wire::STDERR).await?, zstd);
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
    result=forward_input(conn,&mut ch.tx,pty,zstd)=>{result?;Err(protocol())}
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

    /// Whether the request cannot be written before local work that waits
    /// for a ready session. Such an action is not sent ahead of the answer
    /// to the readiness check.
    fn deferred(&self) -> bool {
        matches!(self, Self::Download(copy) if copy.deferred())
    }

    /// Local work that waits until the session is admitted and ready.
    async fn prepare(&mut self) -> Result<()> {
        if let Self::Download(copy) = self {
            copy.prepare().await?;
        }
        Ok(())
    }

    /// Whether this action's streams are compressed. A terminal's echo is
    /// never held back. Above about 2 Gbit/s the compressor is slower than
    /// the link, so an operator on such a link may turn it off.
    fn zstd(&self) -> bool {
        let pty = !matches!(
            self,
            Self::Exec(_, false) | Self::Download(_) | Self::Upload(_)
        );
        compressed(pty, std::env::var_os("KLEYA_NO_COMPRESSION").as_deref())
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
                zstd: self.zstd(),
            },
            Self::Shell => Request::Shell {
                size: terminal::dimensions()?,
                term: term(),
            },
            Self::Terminal(args) => Request::Terminal(args.clone()),
            Self::Revoke => Request::Revoke,
            Self::Download(copy) => copy.request(self.zstd()),
            Self::Upload(copy) => copy.request(self.zstd()),
        })
    }

    async fn finish(self, c: &Link<'_>, ch: &mut ClientControl) -> Result<i32> {
        let zstd = self.zstd();
        match self {
            Self::Enroll => return Err(protocol()),
            Self::Apply(input) => return job(c, ch, input).await,
            Self::Configure(input) => c.upload(wire::MACHINE, &input).await?,
            Self::Shell => return foreground(c, ch, true, false).await,
            Self::Exec(_, pty) => return foreground(c, ch, pty, zstd).await,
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
            Self::Download(copy) => return copy.run(ch, c.reader(wire::FETCH), zstd).await,
            Self::Upload(copy) => return copy.run(ch, c.writer(wire::STORE), zstd).await,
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
        #[cfg(test)]
        tests::doubt();
        eprintln!(
            "outcome unknown for operation {} on {}",
            self.id, self.instance
        );
    }
}

/// One session as an invocation sees it.
struct Session<'a> {
    link: Link<'a>,
    /// The first operation's ID, the same if it must be sent again.
    first: &'a str,
    /// The local daemon found the parked session dead. Nothing ran on it.
    stale: Cell<bool>,
    settled: Cell<Option<i32>>,
}

/// `opt_out` is the value of `KLEYA_NO_COMPRESSION`. Only `1` turns it off.
fn compressed(pty: bool, opt_out: Option<&std::ffi::OsStr>) -> bool {
    !pty && opt_out.is_none_or(|v| v != "1")
}

fn unready() -> Error {
    Error::CloudInitFailed {
        status: "remote cloud-init failed".into(),
    }
}

/// Run one started operation to its result, noting whether that is certain.
async fn perform(
    s: &Session<'_>,
    ch: &mut ClientControl,
    action: Action,
    deadline: Instant,
    pending: &mut Unconfirmed<'_>,
) -> Result<i32> {
    let revoke = matches!(action, Action::Revoke);
    // A download changes nothing on the box, so its outcome is never in doubt.
    let harmless = matches!(action, Action::Download(_));
    let future = action.finish(&s.link, ch);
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
        || (!disconnected
            && !matches!(s.link, Link::Direct(conn) if conn.close_reason().is_some()));
    result
}

/// Whether the service answered that it is ready. A session the local
/// daemon found dead is noted for the caller.
async fn ready(s: &Session<'_>, ch: &mut ClientControl, deadline: Instant) -> Result<bool> {
    let reply = timeout_at(deadline, ch.receive())
        .await
        .map_err(|_| expired(true))??;
    s.stale.set(matches!(reply, Frame::Stale));
    Ok(matches!(reply, Frame::Ready(true)))
}

/// Do the local work an action needs before its request can be written. It
/// waits for the answer to the readiness check, so a session that is
/// refused, not ready or found dead costs none of it.
async fn prepared(
    s: &Session<'_>,
    ch: &mut ClientControl,
    action: &mut Action,
    deadline: Instant,
    unread: &mut bool,
) -> Result<()> {
    if !action.deferred() {
        return Ok(());
    }
    if std::mem::take(unread) && !ready(s, ch, deadline).await? {
        return Err(unready());
    }
    action.prepare().await
}

/// The readiness check and the first operation leave together, so a ready
/// box starts work one round trip after the session is in hand. The service
/// answers the check before it reads the start, and it runs nothing while
/// not ready. An action stays in `actions` until its start is answered.
async fn operations(
    s: &Session<'_>,
    ch: &mut ClientControl,
    a: &mut Admission<'_>,
    actions: &mut VecDeque<Action>,
    deadline: Instant,
    work: bool,
) -> Result<i32> {
    let mut unread = work;
    if work {
        ch.send(&Frame::Check).await?;
    }
    let mut code = 0;
    let mut id = s.first.to_owned();
    actions.retain(|action| !matches!(action, Action::Enroll));
    while let Some(action) = actions.front_mut() {
        prepared(s, ch, action, deadline, &mut unread).await?;
        let revoke = matches!(action, Action::Revoke);
        let harmless = matches!(action, Action::Download(_));
        let request = action.request()?;
        let start = Frame::Start {
            id: id.clone(),
            request,
        };
        ch.send(&start).await?;
        let mut pending = Unconfirmed {
            confirmed: harmless,
            id: &id,
            instance: &a.record.instance,
        };
        if std::mem::take(&mut unread) && !ready(s, ch, deadline).await? {
            // A service that is not ready runs nothing. After a stale
            // session the caller offers this same operation again.
            pending.confirmed = true;
            return Err(unready());
        }
        let action = actions.pop_front().ok_or_else(protocol)?;
        let result = perform(s, ch, action, deadline, &mut pending).await;
        drop(pending);
        code = result?;
        if revoke {
            a.record.revoke(a.path)?;
            return Ok(0);
        }
        if code != 0 {
            break;
        }
        id = hex::encode(trust::random()?);
    }
    if unread && !ready(s, ch, deadline).await? {
        return Err(unready());
    }
    // Every requested operation has reported its result. The closing
    // handshake is a courtesy: a command that stops the service or the box
    // must still return its own status.
    s.settled.set(Some(code));
    let close = async {
        ch.send(&Frame::Close).await?;
        ch.receive().await
    };
    let _ = timeout(Duration::from_secs(5), close).await;
    Ok(code)
}

fn works(actions: &[Action]) -> bool {
    actions.is_empty()
        || actions
            .iter()
            .any(|op| !matches!(op, Action::Revoke | Action::Enroll))
}

pub async fn run(
    endpoint: &Endpoint,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<i32> {
    let work = works(&actions);
    let instance = InstanceId::new(&a.record.instance)?;
    let (c, ch) = tokio::select! {
    ()=cancel.cancelled()=>return Err(Error::Cancelled{instance}),
    r=timeout_at(deadline,admit(endpoint,a))=>r.map_err(|_|expired(work))??,
    };
    let mut ch = ch.boxed();
    let first = hex::encode(trust::random()?);
    let session = Session {
        link: Link::Direct(&c),
        first: &first,
        stale: Cell::new(false),
        settled: Cell::new(None),
    };
    let mut actions = VecDeque::from(actions);
    tokio::select! {
    biased;
    ()=cancel.cancelled()=>{c.close(1u32.into(),b"cancelled");Err(Error::Cancelled{instance})}
    r=operations(&session,&mut ch,a,&mut actions,deadline,work)=>r,
    _=wire::heartbeat(&c,true)=>session.settled.get().ok_or_else(||failure("lost service heartbeat")),
    }
}

/// Run through the local daemon. A parked session is used without waiting
/// to learn that it still answers. If it does not, the same first operation
/// goes to the session the service dials next. That is safe only because a
/// service refuses a start it has already begun, and only while the
/// service that may have begun it is the one still running. A service does
/// not begin an operation that carries a stream until that stream arrives,
/// and this end sends none on a session it has not heard from, so such an
/// operation is still accepted there. A download sends no stream and
/// changes nothing on the box, so the service never counts it as begun and
/// serves it again, and so does a service that has restarted since.
async fn attempts(
    root: &std::path::Path,
    a: &mut Admission<'_>,
    actions: Vec<Action>,
    deadline: Instant,
) -> Result<i32> {
    let work = works(&actions);
    let first = hex::encode(trust::random()?);
    let mut actions = VecDeque::from(actions);
    let mut stale = None;
    loop {
        let lease = timeout_at(deadline, super::broker::acquire(root, a, work))
            .await
            .map_err(|_| expired(work))??;
        // The silent session was offered the first operation that waits, if
        // any. A download is not in doubt whichever service was offered it:
        // it changed nothing there, and a resumed one was not sent at all.
        let first_up = actions.iter().find(|op| !matches!(op, Action::Enroll));
        let offered = first_up.is_some_and(|op| !matches!(op, Action::Download(_)));
        if offered && stale.is_some_and(|boot| boot != lease.boot) {
            eprintln!(
                "outcome unknown for operation {first} on {}",
                a.record.instance
            );
            return Err(failure(
                "the service restarted while a command was starting",
            ));
        }
        let session = Session {
            link: Link::Local(root),
            first: &first,
            stale: Cell::new(false),
            settled: Cell::new(None),
        };
        let mut ch = lease.ch;
        let result = operations(&session, &mut ch, a, &mut actions, deadline, work).await;
        if !session.stale.get() {
            return result;
        }
        if stale.is_some() {
            return Err(failure("the service session stopped answering twice"));
        }
        stale = Some(lease.boot);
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
    tokio::select! {
        biased;
        ()=cancel.cancelled()=>Err(Error::Cancelled{instance}),
        result=Box::pin(attempts(root,a,actions,deadline))=>result,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    thread_local! {
        /// How many operations this thread reported as of unknown outcome.
        static DOUBTED: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn doubt() {
        DOUBTED.with(|count| count.set(count.get() + 1));
    }
    /// A test's invocations run on its own thread, so the count is its own.
    pub(in crate::remote) fn doubted() -> usize {
        DOUBTED.with(Cell::get)
    }

    #[test]
    fn pipes_are_compressed_unless_the_operator_opts_out() {
        use std::ffi::OsStr;
        assert!(compressed(false, None));
        assert!(!compressed(false, Some(OsStr::new("1"))));
        // Only the documented value turns it off.
        assert!(compressed(false, Some(OsStr::new("0"))));
        assert!(compressed(false, Some(OsStr::new(""))));
        // A terminal's echo must not wait in a compressor.
        assert!(!compressed(true, None));
        assert!(!Action::Shell.zstd());
        assert!(!Action::Exec(vec!["x".into()], true).zstd());
        assert!(!Action::Revoke.zstd());
    }
    #[test]
    fn a_copy_asks_for_the_compression_its_stream_uses_in_both_directions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, dest) = (dir.path().join("source"), dir.path().join("dest"));
        std::fs::write(&source, b"data")?;
        let (source, dest) = (source.to_str(), dest.to_str());
        let (source, dest) = (source.ok_or_else(protocol)?, dest.ok_or_else(protocol)?);
        let opted_out = std::env::var_os("KLEYA_NO_COMPRESSION").is_some_and(|v| v == "1");
        for action in [
            copy::plan(":file", dest, false, false)?,
            copy::plan(source, ":", false, false)?,
        ] {
            // The stream is packed by this answer, and the box by the request.
            assert_eq!(action.zstd(), !opted_out);
            let (Request::Fetch { zstd, .. } | Request::Store { zstd, .. }) = action.request()?
            else {
                return Err(protocol());
            };
            assert_eq!(zstd, action.zstd());
        }
        Ok(())
    }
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

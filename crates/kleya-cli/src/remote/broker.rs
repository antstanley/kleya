//! Per-user endpoint owner. The short-lived CLI authorizes each invocation,
//! performs any enrollment and owns all file and terminal I/O. This process
//! retains only the endpoint and authenticated, idle transport sessions.
use super::{
    failure,
    pairing::Admission,
    registry::Registry,
    revision::{self, Verdict},
    storage,
    trust::{self, Binding, State},
    wire::{self, channel_error, protocol, ClientControl, Control, Frame},
};
use crate::clap_args::DaemonCommand;
use dials::{Held, Places, Plan, Source, WAITING};
use iroh::{
    endpoint::{Connection, Incoming, IncomingAddr},
    Endpoint, EndpointId,
};
use kleya_core::{model::instance::InstanceId, Result};
use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::Notify,
    task::{AbortHandle, JoinHandle, JoinSet},
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;

const SOCKET: &str = "controller.sock";
const DATA: &str = "streams.sock";
const IDLE: Duration = Duration::from_mins(15);
const HELLO: Duration = Duration::from_secs(10);
const HANDOVER: Duration = Duration::from_secs(5);
const PROBE: Duration = Duration::from_secs(3);
// A greeting must be able to outlast its grace, or none would ever give way.
const _: () = assert!(dials::GRACE.as_secs() < HELLO.as_secs());
const FD_SCAN: i32 = 4096;
// A socket address holds the path and its terminating NUL.
const SUN_PATH: usize = if cfg!(target_os = "linux") { 108 } else { 104 };
// Raised with any change to what an invocation and the daemon say to each
// other. Status and stop are unchanged and still understood under the
// earlier greeting, so either release can stop the other's daemon.
const MAGIC: &[u8] = b"kleya/local/2";
const MAGIC_V1: &[u8] = b"kleya/local/1";
const USE: u8 = 1;
const STATUS: u8 = 2;
const STOP: u8 = 3;

fn unavailable() -> kleya_core::Error {
    failure("local daemon unavailable or incompatible, run kleya daemon stop and retry")
}

/// Whether both daemon sockets under this state directory can be bound.
pub(super) fn reachable(root: &Path) -> bool {
    [SOCKET, DATA]
        .iter()
        .all(|name| root.join(name).as_os_str().len() < SUN_PATH)
}

struct Socket {
    listener: UnixListener,
    path: PathBuf,
}
impl Socket {
    // The daemon's exclusive lock is held across stale socket removal and bind.
    fn bind(path: PathBuf) -> Result<Self> {
        match path.symlink_metadata() {
            Ok(meta)
                if meta.file_type().is_socket()
                    && meta.uid() == rustix::process::geteuid().as_raw() =>
            {
                fs::remove_file(&path)?;
            }
            Ok(_) => return Err(failure("unexpected file at daemon socket path")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener, path })
    }
    async fn accept(&self) -> Result<UnixStream> {
        loop {
            let (socket, _) = self.listener.accept().await?;
            // A caller can disappear before peer credentials become available.
            if owner(&socket).is_ok() {
                return Ok(socket);
            }
        }
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn owner(socket: &UnixStream) -> Result<()> {
    if socket.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(failure("unexpected local socket owner"));
    }
    Ok(())
}

async fn connect(root: &Path) -> Result<Option<UnixStream>> {
    match UnixStream::connect(root.join(SOCKET)).await {
        Ok(s) => {
            owner(&s)?;
            Ok(Some(s))
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

async fn start(root: &Path) -> Result<UnixStream> {
    if let Some(s) = connect(root).await? {
        return Ok(s);
    }
    // Do not inherit AWS credentials, launch variables or terminal descriptors.
    // The daemon closes any other descriptor passed down by this CLI's parent.
    let mut child = Command::new(std::env::current_exe()?)
        .args(["daemon", "serve"])
        .env_clear()
        .env("HOME", std::env::var_os("HOME").ok_or_else(unavailable)?)
        .current_dir("/")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(s) = connect(root).await? {
            return Ok(s);
        }
        if child.try_wait()?.is_some() {
            break;
        }
    }
    Err(unavailable())
}

// An exiting daemon removes its socket before its endpoint has closed and the
// lock is released. A successor started in that window waits for the handover.
async fn claim(dir: &Path) -> Result<fs::File> {
    let until = Instant::now() + HANDOVER;
    loop {
        match trust::lock(dir) {
            Ok(file) => return Ok(file),
            Err(e) if Instant::now() >= until => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
}

/// Close every descriptor above standard error that the daemon inherited
/// through the invoking CLI. Call before this process opens anything of its
/// own, including the async runtime.
pub fn close_inherited() {
    // Collect first. The listing holds a descriptor of its own until it ends.
    let listed = fs::read_dir("/dev/fd").ok().map(|dir| {
        dir.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect::<Vec<i32>>()
    });
    for fd in listed.unwrap_or_else(|| (0..FD_SCAN).collect()) {
        if fd > 2 {
            // The listing's own number is already closed again.
            let _ = nix::unistd::close(fd);
        }
    }
}

async fn request(s: &mut UnixStream, op: u8) -> Result<()> {
    s.write_all(MAGIC).await?;
    s.write_u8(op).await?;
    Ok(())
}

/// Ask a running daemon for its session count, or to stop. A daemon of an
/// earlier release hangs up on the current greeting and answers its own.
async fn ask(root: &Path, op: u8) -> Result<Option<u8>> {
    for magic in [MAGIC, MAGIC_V1] {
        let Some(mut socket) = connect(root).await? else {
            return Ok(None);
        };
        let answer = timeout(Duration::from_secs(3), async {
            socket.write_all(magic).await?;
            socket.write_u8(op).await?;
            socket.read_u8().await
        })
        .await;
        if let Ok(Ok(count)) = answer {
            return Ok(Some(count));
        }
    }
    Err(unavailable())
}

async fn host(root: &Path, cancel: CancellationToken) -> Result<i32> {
    storage::private_dir(root)?;
    let _owner = claim(&root.join("daemon")).await?;
    let key = trust::identity(root, false)?;
    let endpoint = wire::endpoint(key, true).await?;
    let shutdown = async {
        let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        signal.recv().await;
        Ok::<_, kleya_core::Error>(())
    };
    let result = tokio::select! {
        ()=cancel.cancelled()=>Ok(()),
        result=shutdown=>result,
        result=serve(root,&endpoint)=>result,
    };
    wire::close(&endpoint).await;
    result.map(|()| 0)
}

pub async fn manage(action: DaemonCommand, cancel: CancellationToken) -> Result<i32> {
    let root = Registry::root()?;
    if !reachable(&root) {
        if matches!(action, DaemonCommand::Serve) {
            return Err(failure("state directory is too long for a Unix socket"));
        }
        println!(
            "disabled: {} is too long for a Unix socket, commands connect directly",
            root.display()
        );
        return Ok(0);
    }
    if matches!(action, DaemonCommand::Serve) {
        return host(&root, cancel).await;
    }
    if !root.try_exists()? {
        println!("stopped");
        return Ok(0);
    }
    storage::private_dir(&root)?;
    if matches!(action, DaemonCommand::Stop) {
        let _guard = trust::lock(&root)?;
        return match halt(&root).await? {
            Halt::Busy => Err(failure("Kleya endpoint is busy")),
            Halt::Absent | Halt::Stopped => {
                println!("stopped");
                Ok(0)
            }
        };
    }
    match ask(&root, STATUS).await? {
        None => println!("stopped"),
        Some(u8::MAX) => println!("running busy"),
        Some(count) => println!("running connections={count}"),
    }
    Ok(0)
}

/// What became of the local daemon when it was asked to stop.
#[derive(Debug, PartialEq, Eq)]
pub enum Halt {
    /// None was running.
    Absent,
    /// It has closed its endpoint and released it.
    Stopped,
    /// A command is using it, and it was left alone.
    Busy,
}

/// Ask the local daemon to stop and wait until its endpoint is free. Call
/// under the state directory's lock, so that no command starts another.
pub(super) async fn halt(root: &Path) -> Result<Halt> {
    let Some(count) = ask(root, STOP).await? else {
        return Ok(Halt::Absent);
    };
    if count == u8::MAX {
        return Ok(Halt::Busy);
    }
    // Wait for endpoint shutdown before the next invocation can rebind.
    timeout(HELLO, async {
        while trust::lock(&root.join("daemon")).is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| unavailable())?;
    Ok(Halt::Stopped)
}

/// Stop the daemon that an executable left running before it was replaced,
/// so that the next command starts the new one. A daemon that could not be
/// asked counts as busy: the next command says what to do about it.
pub async fn retire() -> Halt {
    let Ok(root) = Registry::root() else {
        return Halt::Absent;
    };
    if !root.try_exists().unwrap_or(false) || !reachable(&root) {
        return Halt::Absent;
    }
    let Ok(_guard) = trust::lock(&root) else {
        return Halt::Busy;
    };
    halt(&root).await.unwrap_or(Halt::Busy)
}

/// One IPC connection per unidirectional QUIC stream keeps backpressure
/// independent from control and from the other data channels.
pub(super) async fn stream(root: &Path, role: u8) -> Result<UnixStream> {
    let mut s = UnixStream::connect(root.join(DATA)).await?;
    owner(&s)?;
    s.write_u8(role).await?;
    // Keep even a tiny upload connected until accept has verified peer credentials.
    if s.read_u8().await? != role {
        return Err(protocol());
    }
    Ok(s)
}

/// One invocation's use of a session.
pub(super) struct Lease {
    pub ch: ClientControl,
    /// Names the run of the service at the other end.
    pub boot: [u8; 32],
}

/// What the daemon answers a lease request with before anything else.
const FRESH: u8 = 0;
const CACHED: u8 = 1;
/// The service is built from another revision, which follows.
const OTHER_SERVICE: u8 = 2;
/// The daemon is built from another revision than the command, which follows.
const OTHER_DAEMON: u8 = 3;

fn other_daemon(daemon: &str, local: &str) -> kleya_core::Error {
    kleya_core::Error::Io(io::Error::other(format!(
        "the local daemon is built from revision {daemon} and this kleya from revision {local}: \
         run kleya daemon stop and retry"
    )))
}

/// With `ahead` the caller's first frames follow the daemon's own probe of a
/// parked session without waiting for its answer. A session that proves dead
/// then answers them with [`Frame::Stale`]. Without it the daemon hands over
/// only a session that has already answered.
pub(super) async fn acquire(root: &Path, a: &mut Admission<'_>, ahead: bool) -> Result<Lease> {
    let who = Caller {
        revision: revision::LOCAL,
        allow: revision::allowed(),
    };
    acquire_as(root, a, ahead, &who).await
}

/// The command's own revision, and whether its operator lets it work with a
/// service of another.
struct Caller<'a> {
    revision: &'a str,
    allow: bool,
}

async fn refusal(socket: &mut UnixStream) -> Result<String> {
    let theirs = revision::receive(socket).await?;
    Ok(theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned()))
}

async fn acquire_as(
    root: &Path,
    a: &mut Admission<'_>,
    ahead: bool,
    who: &Caller<'_>,
) -> Result<Lease> {
    let mut socket = start(root).await?;
    request(&mut socket, USE).await?;
    let bytes = serde_json::to_vec(&a.record).map_err(|_| protocol())?;
    socket
        .write_u16(u16::try_from(bytes.len()).map_err(channel_error)?)
        .await?;
    socket.write_all(&bytes).await?;
    socket.write_u8(u8::from(ahead)).await?;
    socket.write_u8(u8::from(who.allow)).await?;
    revision::send(&mut socket, who.revision).await?;
    let cached = socket.read_u8().await.map_err(|_| unavailable())?;
    let instance = a.record.instance.clone();
    match cached {
        OTHER_SERVICE => {
            let theirs = refusal(&mut socket).await?;
            return Err(revision::mismatch(
                &instance,
                &theirs,
                who.revision,
                who.allow,
            ));
        }
        OTHER_DAEMON => return Err(other_daemon(&refusal(&mut socket).await?, who.revision)),
        _ => (),
    }
    let mut key = [0; 32];
    socket.read_exact(&mut key).await?;
    let mut boot = [0; 32];
    socket.read_exact(&mut boot).await?;
    let service = refusal(&mut socket).await?;
    if service != who.revision {
        if !who.allow {
            return Err(revision::mismatch(&instance, &service, who.revision, false));
        }
        revision::warn(&instance, &service, who.revision);
    }
    let peer = EndpointId::from_bytes(&key).map_err(channel_error)?;
    let (rx, tx) = socket.into_split();
    let mut ch: ClientControl = Control {
        tx: Box::new(tx),
        rx: Box::new(rx),
    };
    match cached {
        FRESH => a.verify(peer, &mut ch).await?,
        CACHED
            if a.record.state == State::Paired
                && a.record.service == Some(peer)
                && a.record.service_pqc.is_some()
                && a.record.pairing_key.is_some() => {}
        _ => return Err(protocol()),
    }
    Ok(Lease { ch, boot })
}

struct Session {
    conn: Connection,
    control: Control,
    heartbeat: Option<JoinHandle<()>>,
    target: Binding,
    boot: [u8; 32],
    /// What the service announced, or that it could not be read.
    revision: String,
    /// The greeting frame could be read and names this record. It always
    /// can from a service of this revision.
    greeted: bool,
}
impl Session {
    /// Whether an invocation may use this session: always for a service of
    /// this revision, and for another only on the operator's word.
    fn usable(&self, allow: bool) -> bool {
        self.revision == revision::LOCAL || (allow && self.greeted)
    }
    fn live(&self) -> bool {
        self.conn.close_reason().is_none()
    }
    fn matches(&self, b: &Binding) -> bool {
        self.live()
            && b.state == State::Paired
            && b.service == Some(self.conn.remote_id())
            && b == &self.target
    }
    // A peer lost without a close stays live until its heartbeat expires. A
    // parked service answers Park again without changing any state.
    async fn responsive(&mut self) -> bool {
        let probe = async {
            self.control.send(&Frame::Park).await?;
            self.control.receive().await
        };
        matches!(timeout(PROBE, probe).await, Ok(Ok(Frame::Parked)))
    }
    fn keep_alive(&mut self) {
        let conn = self.conn.clone();
        self.heartbeat = Some(tokio::spawn(async move {
            let _ = wire::heartbeat(&conn, true).await;
            conn.close(1u32.into(), b"heartbeat lost");
        }));
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(task) = self.heartbeat.take() {
            task.abort();
        }
        self.conn.close(0u32.into(), b"finished");
    }
}

/// Greet one dial. A dial from anyone but the service this record waits for
/// is an error here and is passed over, whatever revision it announces. A
/// session of another revision is returned only for that service, see
/// [`revision::verdict`], and the lease then refuses it by name.
async fn hello(incoming: Incoming, b: Binding) -> Result<Session> {
    let conn = incoming.await.map_err(channel_error)?;
    if b.service.is_some_and(|peer| peer != conn.remote_id()) {
        return Err(protocol());
    }
    // The transport authenticated the dialer as the paired service.
    let known = b.service.is_some();
    let mut control = Control::accept(&conn).await?;
    let theirs = revision::receive(&mut control.rx).await?;
    revision::send(&mut control.tx, revision::LOCAL).await?;
    let boot = match control.receive().await {
        Ok(Frame::Hello {
            instance,
            nonce,
            boot,
        }) if instance == b.instance && nonce == b.nonce => Some(boot),
        _ => None,
    };
    let greeted = boot.is_some();
    let local = revision::LOCAL;
    if revision::verdict(theirs.as_deref(), local, known, greeted, true) == Verdict::Ignore {
        return Err(protocol());
    }
    let boot = match boot {
        Some(boot) => trust::nonce_bytes(&boot)?,
        None => [0; 32],
    };
    Ok(Session {
        conn,
        control,
        target: b,
        heartbeat: None,
        boot,
        revision: theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned()),
        greeted,
    })
}

/// Dials that arrived while no invocation wanted them. Nothing is answered
/// here, so a service still sees its dial pending until an invocation takes it.
#[derive(Default)]
struct Waiting {
    held: Mutex<Held<Incoming>>,
    arrived: Notify,
}
impl Waiting {
    fn hold(&self, source: Source, incoming: Incoming) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.hold(Instant::now(), source, incoming);
        drop(held);
        self.arrived.notify_one();
    }
}

// Left in the transport, unanswered dials are kept for the life of the endpoint.
async fn park(endpoint: &Endpoint, waiting: &Waiting) -> Result<()> {
    loop {
        let incoming = endpoint.accept().await.ok_or_else(protocol)?;
        let from = incoming.remote_addr();
        // Anyone can write any address on a datagram. Ask a direct sender to
        // show it receives there before its address counts as a source. A
        // relay has already made its sender prove the identity it reports.
        if matches!(from, IncomingAddr::Ip(_)) && !incoming.remote_addr_validated() {
            if let Err(refused) = incoming.retry() {
                refused.into_incoming().ignore();
            }
        } else {
            waiting.hold(Source::of(&from), incoming);
        }
        // Let a waiting invocation take each dial before the next can push it out.
        tokio::task::yield_now().await;
    }
}

/// Greetings in flight for one invocation.
struct Greeting {
    tasks: JoinSet<std::result::Result<Result<Session>, tokio::time::error::Elapsed>>,
    places: Places<AbortHandle>,
}
impl Greeting {
    /// Greet waiting dials for as long as the plan allows. Returns when a
    /// greeting could next begin without another dial arriving.
    fn admit(&mut self, waiting: &Waiting, b: &Binding) -> Option<Instant> {
        self.places
            .retain(Instant::now(), |task| !task.is_finished());
        loop {
            let now = Instant::now();
            let mut held = waiting.held.lock().unwrap_or_else(PoisonError::into_inner);
            held.prune(now, WAITING);
            let (dial, instead, wanted) = match self.places.plan(&held, b.service.as_ref(), now) {
                Plan::Wait(due) => return due,
                Plan::Start {
                    dial,
                    instead,
                    wanted,
                } => (dial, instead, wanted),
            };
            let next = held.take(dial)?;
            drop(held);
            if let Some(slow) = instead.and_then(|at| self.places.remove(at, now)) {
                slow.abort();
            }
            let task = self
                .tasks
                .spawn(timeout(HELLO, hello(next.dial, b.clone())));
            self.places.begin(next.source, wanted, task, now);
        }
    }
}

// A dial that never answers, abandoned or hostile, must not hold up the ones
// behind it. Dropping the greetings cancels them and closes their connections.
async fn incoming(waiting: &Waiting, b: &Binding) -> Session {
    let mut greeting = Greeting {
        tasks: JoinSet::new(),
        places: Places::new(Instant::now()),
    };
    loop {
        let due = greeting.admit(waiting, b);
        let grace = tokio::time::sleep_until(due.unwrap_or_else(Instant::now));
        tokio::select! {
            () = waiting.arrived.notified() => (),
            Some(done) = greeting.tasks.join_next() => {
                if let Ok(Ok(Ok(session))) = done {
                    return session;
                }
            }
            () = grace, if due.is_some() => (),
        }
    }
}

// Only the CLI sees the fingerprint or the KMS client. The broker forwards
// the sealed challenge and authenticated peer's response on this connection.
async fn enroll(root: &Path, s: &mut UnixStream, session: &mut Session) -> Result<()> {
    let mut frame = wire::receive(s).await?;
    if matches!(frame, Frame::Challenge { .. }) {
        session.control.send(&frame).await?;
        let proof = session.control.receive().await?;
        wire::send(s, &proof).await?;
        frame = wire::receive(s).await?;
    }
    if !matches!(frame, Frame::Commit { .. }) {
        return Err(protocol());
    }
    session.control.send(&frame).await?;
    let paired = session.control.receive().await?;
    if !matches!(paired, Frame::Paired) {
        return Err(protocol());
    }
    let registry = Registry::at(
        root.to_owned(),
        session.target.account.clone(),
        session.target.region.clone(),
    )?;
    session.target = registry
        .read(&InstanceId::new(&session.target.instance)?)?
        .ok_or_else(protocol)?;
    if session.target.state != State::Paired
        || session.target.service != Some(session.conn.remote_id())
        || session.target.service_pqc.is_none()
        || session.target.pairing_key.is_none()
    {
        return Err(protocol());
    }
    session.keep_alive();
    wire::send(s, &paired).await
}

async fn data(socket: &Socket, conn: &Connection) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        let mut stream = tokio::select! {
            result=socket.accept()=>result?,
            Some(result)=tasks.join_next()=>{
                result.map_err(channel_error)??;
                continue;
            }
        };
        if tasks.len() >= 8 {
            return Err(protocol());
        }
        let role = stream.read_u8().await?;
        stream.write_u8(role).await?;
        match role {
            role @ (wire::OUTPUT | wire::STDERR) => {
                let mut rx = wire::reader(conn, role).await?;
                tasks.spawn(async move {
                    tokio::io::copy(&mut rx, &mut stream).await?;
                    stream.shutdown().await?;
                    Ok::<_, kleya_core::Error>(())
                });
            }
            role @ (wire::INPUT | wire::MACHINE | wire::JOB | wire::SCRIPT) => {
                let mut tx = wire::writer(conn, role).await?;
                tasks.spawn(async move {
                    let copy = async {
                        tokio::io::copy(&mut stream, &mut tx).await?;
                        tx.finish().map_err(channel_error)
                    }
                    .await;
                    // The program may close its stdin before exiting.
                    if role == wire::INPUT {
                        Ok(())
                    } else {
                        copy
                    }
                });
            }
            wire::FETCH => {
                let rx = wire::reader(conn, role).await?;
                tasks.spawn(super::copy::relay_down(rx, stream));
            }
            wire::STORE => {
                let tx = wire::writer(conn, role).await?;
                tasks.spawn(super::copy::relay_up(stream, tx));
            }
            _ => return Err(protocol()),
        }
    }
}

/// With `probed` a probe went to the session just before, unanswered so far.
async fn bridge(
    session: &mut Session,
    s: &mut UnixStream,
    socket: &Socket,
    probed: bool,
) -> Result<()> {
    let (mut reader, mut writer) = s.split();
    let tx = &mut session.control.tx;
    let rx = &mut session.control.rx;
    let parking = std::cell::Cell::new(false);
    let forward = async {
        loop {
            let frame = wire::receive(&mut reader).await?;
            if matches!(frame, Frame::Close) {
                parking.set(true);
                wire::send(tx, &Frame::Park).await?;
                // Do not hold the broker indefinitely on a lost park reply.
                tokio::time::sleep(Duration::from_secs(5)).await;
                return Err(protocol());
            }
            wire::send(tx, &frame).await?;
        }
    };
    let back = async {
        if probed {
            // A parked service answers the probe ahead of anything the caller
            // sent behind it, however long that work then takes.
            let answer = timeout(PROBE, wire::receive(rx)).await;
            if !matches!(answer, Ok(Ok(Frame::Parked))) {
                wire::send(&mut writer, &Frame::Stale).await?;
                return Err(protocol());
            }
        }
        loop {
            let frame = wire::receive(rx).await?;
            if matches!(frame, Frame::Parked) {
                if !parking.get() {
                    return Err(protocol());
                }
                wire::send(&mut writer, &Frame::Closed).await?;
                return Ok(());
            }
            wire::send(&mut writer, &frame).await?;
        }
    };
    tokio::select! {
        result=forward=>result,
        result=back=>result,
        result=data(socket,&session.conn)=>result,
    }
}

/// A lease request as it arrives, before the daemon has understood any of
/// it but the revision of the command that sent it.
struct Asked {
    record: Vec<u8>,
    ahead: bool,
    allow: bool,
    revision: String,
}

async fn asked(s: &mut UnixStream) -> Result<Asked> {
    let n = s.read_u16().await?;
    let mut record = vec![0; usize::from(n)];
    s.read_exact(&mut record).await?;
    let ahead = s.read_u8().await? == 1;
    let allow = s.read_u8().await? == 1;
    let revision = revision::receive(s).await?.ok_or_else(protocol)?;
    Ok(Asked {
        record,
        ahead,
        allow,
        revision,
    })
}

/// What an invocation asks of the daemon.
struct Wanted {
    b: Binding,
    ahead: bool,
    /// The operator lets it work with a service of another revision.
    allow: bool,
}

fn target(asked: &Asked, endpoint: &Endpoint, root: &Path) -> Result<Wanted> {
    let b: Binding = serde_json::from_slice(&asked.record).map_err(|_| protocol())?;
    if b.state == State::Revoked || b.controller != endpoint.id() || b.provider != "aws" {
        return Err(protocol());
    }
    let registry = Registry::at(root.to_owned(), b.account.clone(), b.region.clone())?;
    let current = registry
        .read(&InstanceId::new(&b.instance)?)?
        .ok_or_else(protocol)?;
    if current != b {
        return Err(protocol());
    }
    Ok(Wanted {
        b,
        ahead: asked.ahead,
        allow: asked.allow,
    })
}

/// Answer an invocation with the revision that stands in its way.
async fn refuse(s: &mut UnixStream, why: u8, theirs: &str) -> Result<()> {
    s.write_u8(why).await?;
    revision::send(s, theirs).await
}

/// The revision of a parked session that this command may not use, if the
/// session still answers. One that has gone silent says nothing about the
/// service now on the box, which may have been replaced and be dialing. It
/// is dropped, which closes it, and the command goes on to the next dial.
async fn withheld(cache: &mut Vec<Session>, w: &Wanted) -> Option<String> {
    let i = cache.iter().position(|entry| entry.matches(&w.b))?;
    if cache.get(i)?.usable(w.allow) {
        return None;
    }
    let mut entry = cache.swap_remove(i);
    if !entry.responsive().await {
        return None;
    }
    let theirs = entry.revision.clone();
    cache.push(entry);
    Some(theirs)
}

/// A session this record parked earlier, probed or about to be.
async fn reuse(cache: &mut Vec<Session>, w: &Wanted) -> (Option<Session>, bool) {
    let Some(i) = cache.iter().position(|entry| entry.matches(&w.b)) else {
        return (None, false);
    };
    let mut entry = cache.swap_remove(i);
    // Dropping a silent session closes it. The service then dials again.
    if w.ahead {
        // The answer is awaited while the caller's first frames travel
        // behind the probe. The service refuses a start it has begun.
        let probed = entry.control.send(&Frame::Park).await.is_ok();
        return (probed.then_some(entry), probed);
    }
    let alive = entry.responsive().await;
    (alive.then_some(entry), false)
}

async fn lease(
    root: &Path,
    endpoint: &Endpoint,
    waiting: &Waiting,
    s: &mut UnixStream,
    cache: &mut Vec<Session>,
) -> Result<()> {
    let sent = timeout(HELLO, asked(s)).await.map_err(channel_error)??;
    // A daemon outlives the command that started it. One left from before
    // the command was rebuilt hands none of its sessions to the new one. It
    // says so before it reads the record, which another build may write in
    // a form this one cannot read.
    if sent.revision != revision::LOCAL {
        return refuse(s, OTHER_DAEMON, revision::LOCAL).await;
    }
    let w = target(&sent, endpoint, root)?;
    // A session parked on the operator's word is not for a command without it.
    if let Some(theirs) = withheld(cache, &w).await {
        return refuse(s, OTHER_SERVICE, &theirs).await;
    }
    let (parked, probed) = reuse(cache, &w).await;
    let cached = parked.is_some();
    let mut session = if let Some(entry) = parked {
        entry
    } else {
        tokio::select! {
            session=incoming(waiting,&w.b)=>session,
            _=s.read_u8()=>return Err(protocol()),
        }
    };
    if !session.usable(w.allow) {
        // The service logs why its sessions end.
        let local = revision::LOCAL.as_bytes();
        session.conn.close(revision::REFUSED.into(), local);
        return refuse(s, OTHER_SERVICE, &session.revision).await;
    }
    let socket = Socket::bind(root.join(DATA))?;
    s.write_u8(if cached { CACHED } else { FRESH }).await?;
    s.write_all(session.conn.remote_id().as_bytes()).await?;
    s.write_all(&session.boot).await?;
    revision::send(s, &session.revision).await?;
    if !cached {
        timeout(Duration::from_secs(90), enroll(root, s, &mut session))
            .await
            .map_err(channel_error)??;
    }
    bridge(&mut session, s, &socket, probed).await?;
    if cache.len() >= 16 {
        cache.remove(0);
    }
    cache.push(session);
    Ok(())
}

async fn header(s: &mut UnixStream) -> Result<u8> {
    let mut bytes = [0; MAGIC.len()];
    s.read_exact(&mut bytes).await?;
    let op = s.read_u8().await?;
    if bytes == MAGIC || (bytes == MAGIC_V1 && op != USE) {
        Ok(op)
    } else {
        Err(protocol())
    }
}

async fn serve(root: &Path, endpoint: &Endpoint) -> Result<()> {
    let waiting = Waiting::default();
    tokio::select! {
        result=Box::pin(requests(root,endpoint,&waiting))=>result,
        result=park(endpoint,&waiting)=>result,
    }
}

async fn requests(root: &Path, endpoint: &Endpoint, waiting: &Waiting) -> Result<()> {
    let socket = Socket::bind(root.join(SOCKET))?;
    let mut cache = Vec::new();
    let mut until = Instant::now() + IDLE;
    loop {
        let mut s = tokio::select! {
            accepted=socket.accept()=>accepted?,
            ()=tokio::time::sleep_until(until)=>return Ok(()),
        };
        cache.retain(Session::live);
        match timeout(HELLO, header(&mut s)).await {
            Ok(Ok(USE)) => {
                let active = lease(root, endpoint, waiting, &mut s, &mut cache);
                tokio::pin!(active);
                loop {
                    tokio::select! {
                        biased;
                        _=&mut active=>break,
                        accepted=socket.accept()=>{
                            let mut other=accepted?;
                            // Respond to status probes without interrupting the active session.
                            tokio::spawn(async move {
                                if matches!(timeout(HELLO,header(&mut other)).await,Ok(Ok(STATUS|STOP))) {
                                    let _=other.write_u8(u8::MAX).await;
                                }
                            });
                        }
                    }
                }
                until = Instant::now() + IDLE;
            }
            Ok(Ok(STATUS)) => {
                let _ = s.write_u8(u8::try_from(cache.len()).unwrap_or(0)).await;
            }
            Ok(Ok(STOP)) => {
                drop(cache);
                drop(socket);
                let _ = s.write_u8(0).await;
                return Ok(());
            }
            _ => (),
        }
    }
}

mod dials;
#[cfg(test)]
mod idle;
#[cfg(test)]
mod tests;

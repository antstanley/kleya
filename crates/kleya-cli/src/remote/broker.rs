//! Per-user endpoint owner. The short-lived CLI authorizes each invocation,
//! performs any enrollment and owns all file and terminal I/O. This process
//! retains only the endpoint and authenticated, idle transport sessions.
use super::{
    daemon, failure,
    pairing::Admission,
    registry::Registry,
    storage,
    trust::{self, Binding, State},
    wire::{self, channel_error, protocol, ClientControl, Control, Frame},
};
use crate::clap_args::DaemonCommand;
use iroh::{
    endpoint::{Connection, Incoming},
    Endpoint, EndpointId,
};
use kleya_core::{model::instance::InstanceId, Result};
use std::{
    collections::VecDeque,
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
const FD_SCAN: i32 = 4096;
// A socket address holds the path and its terminating NUL.
const SUN_PATH: usize = if cfg!(target_os = "linux") { 108 } else { 104 };
const MAGIC: &[u8] = b"kleya/local/1";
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
    endpoint.close().await;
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
    let stop = matches!(action, DaemonCommand::Stop);
    let _guard = if stop {
        Some(trust::lock(&root)?)
    } else {
        None
    };
    let Some(mut socket) = connect(&root).await? else {
        println!("stopped");
        return Ok(0);
    };
    let count = timeout(Duration::from_secs(3), async {
        request(&mut socket, if stop { STOP } else { STATUS }).await?;
        Ok::<_, kleya_core::Error>(socket.read_u8().await?)
    })
    .await
    .map_err(|_| unavailable())??;
    if count == u8::MAX {
        if stop {
            return Err(failure("Kleya endpoint is busy"));
        }
        println!("running busy");
    } else if stop {
        // Wait for endpoint shutdown before the next invocation can rebind.
        timeout(HELLO, async {
            while trust::lock(&root.join("daemon")).is_err() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| unavailable())?;
        println!("stopped");
    } else {
        println!("running connections={count}");
    }
    Ok(0)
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

pub(super) async fn acquire(root: &Path, a: &mut Admission<'_>) -> Result<ClientControl> {
    let mut socket = start(root).await?;
    request(&mut socket, USE).await?;
    let bytes = serde_json::to_vec(&a.record).map_err(|_| protocol())?;
    socket
        .write_u16(u16::try_from(bytes.len()).map_err(channel_error)?)
        .await?;
    socket.write_all(&bytes).await?;
    let cached = socket.read_u8().await.map_err(|_| unavailable())?;
    super::timing::flag(super::timing::Flag::Warm, cached == 1);
    let mut key = [0; 32];
    socket.read_exact(&mut key).await?;
    let peer = EndpointId::from_bytes(&key).map_err(channel_error)?;
    let (rx, tx) = socket.into_split();
    let mut ch: ClientControl = Control {
        tx: Box::new(tx),
        rx: Box::new(rx),
    };
    match cached {
        0 => a.verify(peer, &mut ch).await?,
        1 if a.record.state == State::Paired && a.record.service == Some(peer) => (),
        _ => return Err(protocol()),
    }
    Ok(ch)
}

struct Session {
    conn: Connection,
    control: Control,
    heartbeat: Option<JoinHandle<()>>,
    target: Binding,
}
impl Session {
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

const GREETING: usize = 64;
// A service abandons a dial after this long. Greeting one held longer can only
// wait out the hello timeout, and enough of them fill every greeting.
const STALE: Duration = daemon::DIAL;
const WAITING: usize = 256;
// The transport rejects a dial it has kept unanswered for its idle timeout.
const _: () = assert!(STALE.as_secs() < 30);
// Once a greeting has run this long a waiting dial may take its place. A live
// service finishes its handshake and hello well inside it, a lost first flight
// included. A dial can wait this long and then be greeted for as long again
// before its service gives up.
const GRACE: Duration = Duration::from_secs(2);
const _: () = assert!(GRACE.as_secs() * 2 < STALE.as_secs() && GRACE.as_secs() < HELLO.as_secs());

async fn hello(incoming: Incoming, b: Binding) -> Result<Session> {
    let conn = incoming.await.map_err(channel_error)?;
    if b.service.is_some_and(|peer| peer != conn.remote_id()) {
        return Err(protocol());
    }
    let mut control = Control::accept(&conn).await?;
    match control.receive().await? {
        Frame::Hello { instance, nonce } if instance == b.instance && nonce == b.nonce => {
            Ok(Session {
                conn,
                control,
                target: b,
                heartbeat: None,
            })
        }
        _ => Err(protocol()),
    }
}

/// Dials that arrived while no invocation wanted them. Nothing is answered
/// here, so a service still sees its dial pending until an invocation takes it.
#[derive(Default)]
struct Waiting {
    held: Mutex<Held>,
    arrived: Notify,
}
impl Waiting {
    fn hold(&self, incoming: Incoming) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.prune(WAITING - 1);
        held.dials.push_back((Instant::now(), incoming));
        if held.dials.len() - held.passed > GREETING {
            held.passed += 1;
        }
        drop(held);
        self.arrived.notify_one();
    }
    fn take(&self) -> Option<Incoming> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.prune(WAITING);
        held.next()
    }
}

/// Unanswered dials, oldest first.
#[derive(Default)]
struct Held {
    dials: VecDeque<(Instant, Incoming)>,
    /// The oldest this many have each seen `GREETING` newer dials arrive.
    passed: usize,
}
impl Held {
    /// Drop the oldest dials without answering until none is stale and at
    /// most `keep` remain.
    fn prune(&mut self, keep: usize) {
        while self.dials.len() > keep
            || self
                .dials
                .front()
                .is_some_and(|(at, _)| at.elapsed() >= STALE)
        {
            let Some((_, old)) = self.dials.pop_front() else {
                break;
            };
            self.passed = self.passed.saturating_sub(1);
            old.ignore();
        }
    }
    /// The oldest dial not yet passed over, so that no number of dials ahead
    /// of a new one delays it by more than `GREETING` places. Then the newest
    /// that was passed over.
    fn next(&mut self) -> Option<Incoming> {
        if self.dials.len() <= self.passed {
            self.passed = self.passed.saturating_sub(1);
        }
        self.dials.remove(self.passed).map(|(_, dial)| dial)
    }
}

// Left in the transport, unanswered dials are kept for the life of the endpoint.
async fn park(endpoint: &Endpoint, waiting: &Waiting) -> Result<()> {
    loop {
        waiting.hold(endpoint.accept().await.ok_or_else(protocol)?);
    }
}

/// Greetings in flight, oldest first.
#[derive(Default)]
struct Greeting {
    tasks: JoinSet<std::result::Result<Result<Session>, tokio::time::error::Elapsed>>,
    began: VecDeque<(Instant, AbortHandle)>,
}
impl Greeting {
    /// Greet waiting dials while a greeting is free or the oldest has had its
    /// grace, which that one then loses. Returns when a dial that arrives
    /// later could next take a place.
    fn admit(&mut self, waiting: &Waiting, b: &Binding) -> Option<Instant> {
        self.began.retain(|(_, task)| !task.is_finished());
        loop {
            let full = self.began.len() >= GREETING;
            if let (true, Some((began, _))) = (full, self.began.front()) {
                if began.elapsed() < GRACE {
                    return Some(*began + GRACE);
                }
            }
            let next = waiting.take()?;
            let slow = if full { self.began.pop_front() } else { None };
            if let Some((_, slow)) = slow {
                slow.abort();
            }
            let task = self.tasks.spawn(timeout(HELLO, hello(next, b.clone())));
            self.began.push_back((Instant::now(), task));
        }
    }
}

// A dial that never answers, abandoned or hostile, must not hold up the ones
// behind it. Dropping the greetings cancels them and closes their connections.
async fn incoming(waiting: &Waiting, b: &Binding) -> Session {
    let mut greeting = Greeting::default();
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
async fn enroll(s: &mut UnixStream, session: &mut Session) -> Result<()> {
    let mut frame = wire::receive(s).await?;
    if matches!(frame, Frame::Challenge { .. }) {
        session.control.send(&frame).await?;
        let proof = session.control.receive().await?;
        wire::send(s, &proof).await?;
        frame = wire::receive(s).await?;
    }
    if !matches!(frame, Frame::Commit(_)) {
        return Err(protocol());
    }
    session.control.send(&frame).await?;
    let paired = session.control.receive().await?;
    if !matches!(paired, Frame::Paired) {
        return Err(protocol());
    }
    session.target.state = State::Paired;
    session.target.service = Some(session.conn.remote_id());
    session.target.delivery_key = None;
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
        match role {
            role @ (wire::OUTPUT | wire::STDERR) => {
                let mut rx = wire::reader(conn, role).await?;
                // The echo tells the client that the service opened this
                // stream, which it does only once the program has started.
                stream.write_u8(role).await?;
                tasks.spawn(async move {
                    tokio::io::copy(&mut rx, &mut stream).await?;
                    stream.shutdown().await?;
                    Ok::<_, kleya_core::Error>(())
                });
            }
            role @ (wire::INPUT | wire::MACHINE | wire::JOB | wire::SCRIPT) => {
                stream.write_u8(role).await?;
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
            _ => return Err(protocol()),
        }
    }
}

async fn bridge(session: &mut Session, s: &mut UnixStream, socket: &Socket) -> Result<()> {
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

async fn target(s: &mut UnixStream, endpoint: &Endpoint, root: &Path) -> Result<Binding> {
    let n = s.read_u16().await?;
    let mut bytes = vec![0; usize::from(n)];
    s.read_exact(&mut bytes).await?;
    let b: Binding = serde_json::from_slice(&bytes).map_err(|_| protocol())?;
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
    Ok(b)
}

async fn lease(
    root: &Path,
    endpoint: &Endpoint,
    waiting: &Waiting,
    s: &mut UnixStream,
    cache: &mut Vec<Session>,
) -> Result<()> {
    let b = timeout(HELLO, target(s, endpoint, root))
        .await
        .map_err(channel_error)??;
    let mut parked = None;
    let found = cache.iter().position(|entry| entry.matches(&b));
    if let Some(i) = found {
        let mut entry = cache.swap_remove(i);
        // Dropping a silent session closes it. The service then dials again.
        if entry.responsive().await {
            parked = Some(entry);
        }
    }
    let cached = parked.is_some();
    let mut session = if let Some(entry) = parked {
        entry
    } else {
        tokio::select! {
            session=incoming(waiting,&b)=>session,
            _=s.read_u8()=>return Err(protocol()),
        }
    };
    let socket = Socket::bind(root.join(DATA))?;
    s.write_u8(u8::from(cached)).await?;
    s.write_all(session.conn.remote_id().as_bytes()).await?;
    if !cached {
        timeout(Duration::from_secs(90), enroll(s, &mut session))
            .await
            .map_err(channel_error)??;
    }
    bridge(&mut session, s, &socket).await?;
    if cache.len() >= 16 {
        cache.remove(0);
    }
    cache.push(session);
    Ok(())
}

async fn header(s: &mut UnixStream) -> Result<u8> {
    let mut bytes = [0; MAGIC.len()];
    s.read_exact(&mut bytes).await?;
    if bytes != MAGIC {
        return Err(protocol());
    }
    Ok(s.read_u8().await?)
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

#[cfg(test)]
mod idle;
#[cfg(test)]
mod tests;

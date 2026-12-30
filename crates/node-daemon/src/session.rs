//! `kleya/node/1` authenticated session loop over `kleyad-streams.sock` bridges.

use crate::{
    channel_error, copy,
    credentials::{RunCredentials, Secrets},
    failure, invalid,
    library_credentials::LibraryCredentials,
    process::{self, Settings},
    programs::{Programs, Session},
    protocol, readiness,
    storage::{JobInput, MachineStore},
    tasks::{Pairing, Tasks},
    terminal, LOCAL_REVISION,
};
use kleya_core::{
    limits::{NODE_REVISION_REFUSAL_SECONDS, REMOTE_REASON_CHARS_MAX},
    remote::MemorySize,
    Error, Result,
};
use kleya_ipc::{
    claim_stream, protocol::REVISION_BYTES_MAX, write_frame, BusClient, BusClientKind, BusHello,
    BusRequest, BusResponse, FrameReader, StreamDirection,
};
use node_core::{
    blake3_hex, validate_argv, NodeFrame, NodeReadinessProbe, NodeRequest, OpReplayRing, Payload,
    RemoteMachine, StreamRole, TerminalSize, FILE_MAX, FRAME_MAX,
};
pub(crate) mod library;
mod tasks;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
};

const MAX_STARTS_PER_SESSION: usize = 3;
const MAX_BUFFERED_UNI_STREAMS: usize = 8;
const REVISION_TIMEOUT: Duration = Duration::from_secs(15);
const REVISION_REFUSAL_LIMIT: Duration = Duration::from_secs(NODE_REVISION_REFUSAL_SECONDS);
const STREAM_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const REVISION_OVERRIDE_ENV: &str = "KLEYA_ALLOW_REVISION_MISMATCH";

/// Framed bidirectional control stream (`kleya/node/1` `NodeFrame`s).
pub struct ControlChannel {
    stream: UnixStream,
    frames: FrameReader,
    /// Whether the controller is of this revision. An older one refuses fields that it does not
    /// know, and an operator can let it connect nevertheless.
    same_revision: bool,
}

impl ControlChannel {
    /// Wrap a claimed bidirectional control `UnixStream`.
    #[must_use]
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            frames: FrameReader::default(),
            same_revision: true,
        }
    }

    /// Exchange and verify the 1-byte length-prefixed ASCII build revision.
    ///
    /// The Node speaks first: `kleya` sends one byte and then waits for this revision.
    ///
    /// # Errors
    ///
    /// Returns an error if the remote revision is malformed or mismatches [`LOCAL_REVISION`]
    /// without `KLEYA_ALLOW_REVISION_MISMATCH=1`.
    pub async fn verify_revision(&mut self) -> Result<()> {
        let allow_mismatch = std::env::var_os(REVISION_OVERRIDE_ENV).is_some_and(|v| v == "1");
        self.verify_revision_as(LOCAL_REVISION, allow_mismatch)
            .await
    }

    async fn verify_revision_as(&mut self, local: &str, allow_mismatch: bool) -> Result<()> {
        let peer = tokio::time::timeout(REVISION_TIMEOUT, async {
            send_revision(&mut self.stream, local).await?;
            recv_revision(&mut self.stream).await
        })
        .await
        .map_err(|_| failure("node revision handshake timed out"))??;
        self.same_revision = peer == local;
        if !self.same_revision && !allow_mismatch {
            self.await_end(REVISION_REFUSAL_LIMIT).await;
            return Err(failure("node revision mismatch"));
        }
        Ok(())
    }

    /// Wait until the controller ends the session, for at most `limit`.
    ///
    /// Ending it here drops what the controller has not received yet.
    async fn await_end(&mut self, limit: Duration) {
        let mut ignored = [0u8; 256];
        let _ = tokio::time::timeout(limit, async {
            while matches!(self.stream.read(&mut ignored).await, Ok(1..)) {}
        })
        .await;
    }

    /// Send one validated [`NodeFrame`].
    ///
    /// A controller of another revision gets the status of a program without its losses, because
    /// it might otherwise lose both.
    ///
    /// # Errors
    ///
    /// Returns framing or I/O errors.
    pub async fn send(&mut self, frame: &NodeFrame) -> Result<()> {
        frame.validate()?;
        match frame {
            NodeFrame::Finished { status, .. } if !self.same_revision => {
                write_frame(&mut self.stream, &NodeFrame::finished(*status)).await
            }
            _ => write_frame(&mut self.stream, frame).await,
        }
    }

    /// Receive and validate the next [`NodeFrame`].
    ///
    /// A process that ends drops the read that waits for the controller beside it. What had
    /// arrived of a frame by then is kept for the next call.
    ///
    /// # Errors
    ///
    /// Returns framing, validation, or EOF errors.
    pub async fn receive(&mut self) -> Result<NodeFrame> {
        let frame: NodeFrame = self.frames.read(&mut self.stream).await?;
        frame.validate()?;
        Ok(frame)
    }

    /// Gracefully shut down the write half of the control stream.
    pub async fn finish(&mut self) {
        let _ = self.stream.shutdown().await;
    }
}

async fn send_revision(stream: &mut UnixStream, rev: &str) -> Result<()> {
    let len = u8::try_from(rev.len()).map_err(|_| protocol())?;
    let mut buf = Vec::with_capacity(1 + rev.len());
    buf.push(len);
    buf.extend_from_slice(rev.as_bytes());
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

async fn recv_revision(stream: &mut UnixStream) -> Result<String> {
    let len = usize::from(stream.read_u8().await?);
    if len == 0 || len > REVISION_BYTES_MAX {
        return Err(protocol());
    }
    let mut bytes = vec![0u8; len];
    stream.read_exact(&mut bytes).await?;
    if !bytes.iter().all(u8::is_ascii_graphic) {
        return Err(protocol());
    }
    String::from_utf8(bytes).map_err(|_| protocol())
}

/// Shared execution context passed to every `kleya/node/1` session task.
pub struct SessionContext {
    /// Path to `kleyad.sock` for opening outbound unidirectional streams.
    pub kleyad_sock: PathBuf,
    /// Path to `kleyad-streams.sock` for claiming bridged streams.
    pub streams_sock: PathBuf,
    /// Runtime directory of this daemon and the `kleyad` it is registered with.
    pub run_dir: PathBuf,
    /// Development user's home directory.
    pub home_dir: PathBuf,
    /// Private state directory for `machine.json` and `machine.lock`.
    pub state_dir: PathBuf,
    /// Configured readiness probe.
    pub readiness: NodeReadinessProbe,
    /// Shared 4,096-entry op-ID replay ring across all connections.
    pub replay_ring: Arc<Mutex<OpReplayRing>>,
    /// How the programs of a session are started.
    pub programs: Programs,
    /// Secrets that wait for the request that names them.
    pub credentials: RunCredentials,
    /// Credentials for the servers of the attached Library.
    pub library_credentials: LibraryCredentials,
    /// Programs that go on without a controller.
    pub tasks: Arc<Tasks>,
    /// Why this Node was not ready at the last `Check`, or `None` if it was.
    pub last_refusal: Mutex<Option<String>>,
}

impl SessionContext {
    /// Log why this Node is not ready, unless that is what was logged last.
    fn log_readiness(&self, refusal: Option<&str>) {
        let last = self.last_refusal.lock();
        let mut last = last.unwrap_or_else(PoisonError::into_inner);
        if last.as_deref() == refusal {
            return;
        }
        if let Some(reason) = refusal {
            tracing::info!(reason, "this Node is not ready");
        } else {
            tracing::info!("this Node is ready");
        }
        *last = refusal.map(str::to_owned);
    }

    fn has_begun(&self, id: &str) -> bool {
        self.replay_ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    fn mark_begun(&self, id: &str) -> Result<()> {
        let inserted = self
            .replay_ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(id)?;
        if inserted {
            Ok(())
        } else {
            Err(protocol())
        }
    }
}

/// Per-session stream bridge opening outbound uni streams via `kleyad.sock` and
/// demultiplexing inbound role-tagged uni streams delivered by the bus event loop.
pub struct SessionStreams {
    session_id: String,
    /// The pairing of the controller, which a revocation ends.
    pairing: Pairing,
    kleyad_sock: PathBuf,
    streams_sock: PathBuf,
    inbound_uni: mpsc::Receiver<(StreamRole, UnixStream)>,
    buffered: HashMap<StreamRole, VecDeque<UnixStream>>,
}

impl SessionStreams {
    /// Construct a new stream bridge for `session_id`, which was opened during `pairing`.
    #[must_use]
    pub fn new(
        session_id: String,
        pairing: Pairing,
        kleyad_sock: PathBuf,
        streams_sock: PathBuf,
        inbound_uni: mpsc::Receiver<(StreamRole, UnixStream)>,
    ) -> Self {
        Self {
            session_id,
            pairing,
            kleyad_sock,
            streams_sock,
            inbound_uni,
            buffered: HashMap::new(),
        }
    }

    /// Open and claim an outbound unidirectional stream tagged with `role`.
    ///
    /// `kleyad` automatically writes the 1-byte `role` header onto the QUIC stream.
    ///
    /// # Errors
    ///
    /// Returns bus or stream-claim errors.
    pub async fn open_uni(&self, role: StreamRole) -> Result<UnixStream> {
        let hello = BusHello {
            ipc_version: kleya_core::IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: LOCAL_REVISION.into(),
        };
        let mut rpc = BusClient::connect(&self.kleyad_sock, &hello).await?;
        let resp = rpc
            .request(&BusRequest::OpenStream {
                session_id: self.session_id.clone(),
                direction: StreamDirection::Uni,
                role: Some(role.as_u8()),
            })
            .await?;
        match resp {
            BusResponse::StreamReady { claim_token, .. } => {
                claim_stream(&self.streams_sock, &claim_token).await
            }
            BusResponse::Error { reason, .. } => Err(failure(&reason)),
            _ => Err(protocol()),
        }
    }

    /// Wait for the next inbound unidirectional stream carrying `expected` role byte.
    ///
    /// # Errors
    ///
    /// Returns channel error if the session ends or times out waiting for the stream.
    pub async fn accept_uni(&mut self, expected: StreamRole) -> Result<UnixStream> {
        if let Some(stream) = self
            .buffered
            .get_mut(&expected)
            .and_then(VecDeque::pop_front)
        {
            return Ok(stream);
        }
        tokio::time::timeout(STREAM_WAIT_TIMEOUT, async {
            while let Some((role, stream)) = self.inbound_uni.recv().await {
                if role == expected {
                    return Ok(stream);
                }
                let buffered_total: usize = self.buffered.values().map(VecDeque::len).sum();
                if buffered_total >= MAX_BUFFERED_UNI_STREAMS {
                    return Err(protocol());
                }
                self.buffered.entry(role).or_default().push_back(stream);
            }
            Err(channel_error(()))
        })
        .await
        .map_err(channel_error)?
    }

    /// Receive a bounded payload stream (`MACHINE`, `JOB`, or `SCRIPT`) and verify
    /// its exact length and BLAKE3 digest against `payload`.
    ///
    /// # Errors
    ///
    /// Returns protocol or digest-mismatch errors.
    pub async fn receive_payload(
        &mut self,
        role: StreamRole,
        payload: &Payload,
    ) -> Result<Vec<u8>> {
        let max = if role == StreamRole::Job {
            FRAME_MAX
        } else {
            FILE_MAX
        };
        payload.validate()?;
        if payload.size > max {
            return Err(protocol());
        }
        self.receive_exact(role, payload.size, &payload.blake3)
            .await?
            .ok_or_else(|| failure("invalid payload digest or length"))
    }

    /// Receive a stream of `size` bytes. Returns none if it has another size or digest.
    async fn receive_exact(
        &mut self,
        role: StreamRole,
        size: usize,
        blake3: &str,
    ) -> Result<Option<Vec<u8>>> {
        let stream = self.accept_uni(role).await?;
        // The sender only says how much it is, so memory is used as the bytes arrive.
        let mut data = Vec::with_capacity(size.min(64 * 1024));
        stream
            .take(size as u64 + 1)
            .read_to_end(&mut data)
            .await
            .map_err(channel_error)?;
        Ok((data.len() == size && blake3_hex(&data) == blake3).then_some(data))
    }

    /// Best-effort close of this session on `kleyad`.
    pub async fn close_session(&self) {
        close_session_on_bus(&self.kleyad_sock, &self.session_id).await;
    }
}

pub(crate) async fn close_session_on_bus(kleyad_sock: &Path, session_id: &str) {
    let hello = BusHello {
        ipc_version: kleya_core::IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: LOCAL_REVISION.into(),
    };
    if let Ok(mut rpc) = BusClient::connect(kleyad_sock, &hello).await {
        let _ = rpc
            .request(&BusRequest::CloseSession {
                session_id: session_id.to_owned(),
            })
            .await;
    }
}

/// What the last `Check` of a session has found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Checked {
    /// No operation may start before the next `Check`.
    Not,
    Ready,
    /// The Node is not ready. The next frame ends the session, unless it ignores that.
    NotReady,
}

impl Checked {
    /// Whether `request` may start.
    fn admits(self, request: &NodeRequest, ignore_readiness: bool) -> bool {
        match self {
            Self::Not => false,
            Self::Ready => true,
            Self::NotReady => ignore_readiness && request.can_ignore_readiness(),
        }
    }
}

/// Evaluate the readiness of this Node and tell the controller.
async fn answer_check(ctx: &SessionContext, control: &mut ControlChannel) -> Result<Checked> {
    let refusal = readiness::evaluate(&ctx.readiness).await.err();
    let refusal = refusal.map(|found| (clean_reason(&found.reason), found.is_final));
    ctx.log_readiness(refusal.as_ref().map(|(reason, _)| reason.as_str()));
    let Some((reason, is_final)) = refusal else {
        control.send(&NodeFrame::ready()).await?;
        return Ok(Checked::Ready);
    };
    let answer = NodeFrame::not_ready(reason, is_final);
    control.send(&answer).await?;
    Ok(Checked::NotReady)
}

/// Receive the next frame, or `None` at the end of the session.
async fn next_frame(control: &mut ControlChannel) -> Result<Option<NodeFrame>> {
    match control.receive().await {
        Ok(frame) => Ok(Some(frame)),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

/// Serve one authenticated `kleya/node/1` session until EOF, error, or protocol rejection.
///
/// # Errors
///
/// Returns protocol, revision, or I/O errors.
pub async fn serve_session(
    ctx: Arc<SessionContext>,
    mut control: ControlChannel,
    mut streams: SessionStreams,
) -> Result<()> {
    control.verify_revision().await?;
    let mut checked = Checked::Not;
    let mut seen: HashSet<String> = HashSet::new();
    let mut starts: usize = 0;
    let mut refused_upload = false;
    let mut had_terminal = false;

    while let Some(frame) = next_frame(&mut control).await? {
        let late = std::mem::take(&mut refused_upload);
        match frame {
            NodeFrame::Sent { .. } if late => {}
            // Sent before the controller knew that the process on the terminal had ended.
            NodeFrame::Resize { .. } if had_terminal => {}
            NodeFrame::Check if checked == Checked::Not => {
                checked = answer_check(&ctx, &mut control).await?;
            }
            NodeFrame::Start {
                id,
                request,
                ignore_readiness,
            } if checked.admits(&request, ignore_readiness) => {
                starts += 1;
                if starts > MAX_STARTS_PER_SESSION || !seen.insert(id.clone()) || ctx.has_begun(&id)
                {
                    return Err(protocol());
                }
                let is_upload = matches!(request, NodeRequest::Store { .. });
                had_terminal = runs_on_terminal(&request);
                // At once, so that the wait for a stream cannot outlive them.
                let secrets = ctx.credentials.claim(&request);
                let operation = Operation {
                    id: &id,
                    request,
                    secrets,
                };
                let response = answer_start(&ctx, &mut control, &mut streams, operation).await;
                let failed = !matches!(
                    response,
                    NodeFrame::Finished { status: 0, .. }
                        | NodeFrame::Created { .. }
                        | NodeFrame::Library { .. }
                );
                control.send(&response).await?;
                if failed {
                    refused_upload = is_upload;
                }
                // Each operation on a Node that is not ready has to ask for that.
                if failed || checked == Checked::NotReady {
                    checked = Checked::Not;
                }
            }
            _ if checked == Checked::NotReady => {
                control.finish().await;
                streams.close_session().await;
                return Ok(());
            }
            _ => return Err(protocol()),
        }
    }
    Ok(())
}

/// A request that may start.
struct Operation<'a> {
    id: &'a str,
    request: NodeRequest,
    /// Refuses the request if they are gone, once the controller listens for the answer.
    secrets: Result<Secrets>,
}

/// Execute a request and turn its failure into an answer.
async fn answer_start(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    operation: Operation<'_>,
) -> NodeFrame {
    match execute(ctx, control, streams, operation).await {
        Ok(response) => response,
        Err(e @ Error::ConfigInvalid { .. }) => NodeFrame::Invalid {
            reason: sanitize_reason(&e),
        },
        Err(e) => NodeFrame::Failed {
            reason: sanitize_reason(&e),
        },
    }
}

/// Whether the process of `request` has a terminal, whose size the controller may change.
const fn runs_on_terminal(request: &NodeRequest) -> bool {
    matches!(
        request,
        NodeRequest::Shell { .. } | NodeRequest::Run { pty: Some(_), .. }
    )
}

pub(crate) fn sanitize_reason(error: &Error) -> String {
    let text = match error {
        Error::ConfigInvalid { reason } => reason.clone(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::Other => e.to_string(),
        Error::Io(e) => e.kind().to_string(),
        _ => "internal error".into(),
    };
    clean_reason(&text)
}

/// Make `text` fit for a frame: no control characters, not too long and not empty. A cut one ends
/// in `…`.
fn clean_reason(text: &str) -> String {
    let mut visible = text.chars().filter(|c| !c.is_control());
    let mut cleaned: String = visible.by_ref().take(REMOTE_REASON_CHARS_MAX).collect();
    if visible.next().is_some() {
        cleaned.pop();
        cleaned.push('…');
    }
    if cleaned.is_empty() {
        "internal error".into()
    } else {
        cleaned
    }
}

async fn with_machine_store<T: Send + 'static>(
    ctx: &SessionContext,
    f: impl FnOnce(&MachineStore<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    with_locked_store(ctx, |_| Ok(library::HomeAccess::Unlocked), f).await
}

/// Run `f` with the lock of the machine settings, and take that of the home directory with
/// `lock_home` before it, so that everybody who takes both does so in this order.
async fn with_locked_store<T: Send + 'static>(
    ctx: &SessionContext,
    lock_home: impl FnOnce(&Path) -> Result<library::HomeAccess> + Send + 'static,
    f: impl FnOnce(&MachineStore<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let home = ctx.home_dir.clone();
    let state = ctx.state_dir.clone();
    tokio::task::spawn_blocking(move || {
        library_store::private_dir(&state)?;
        let access = lock_home(&home)?;
        let gate = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(state.join("machine.lock"))?;
        gate.lock()?;
        library::recover(&home, &state, &access);
        f(&MachineStore {
            home: &home,
            state: &state,
        })
    })
    .await
    .map_err(channel_error)?
}

/// How a program starts that belongs to no job.
async fn machine_settings(ctx: &SessionContext) -> Result<Settings> {
    let run_dir = ctx.run_dir.clone();
    with_machine_store(ctx, move |s| {
        Settings::resolve(s.home, &run_dir, &s.recover()?, None)
    })
    .await
}

async fn execute_terminal(
    ctx: &SessionContext,
    argv: &[String],
    secrets: Result<Secrets>,
    op_id: &str,
) -> Result<NodeFrame> {
    validate_argv(argv)?;
    let secrets = secrets?;
    ctx.mark_begun(op_id)?;
    let run_dir = ctx.run_dir.clone();
    let (adapter, settings) = with_machine_store(ctx, move |s| {
        let machine = s.recover()?;
        let settings = Settings::resolve(s.home, &run_dir, &machine, None)?;
        let adapter = machine
            .terminal
            .ok_or_else(|| invalid("no remote terminal configured"))?;
        Ok((adapter, settings))
    })
    .await?;
    let session = ctx.programs.begin(op_id, settings.memory)?;
    let program = session
        .program(&terminal::command_line(&adapter, argv), secrets)?
        .with_library(library::secrets(ctx).await);
    let launched = terminal::launch(program, &settings, adapter.result).await;
    let reference = launched.map_err(|error| session.failed(error))?;
    Ok(NodeFrame::Created { reference })
}

/// Receive the document of a job and its script, if it has one.
async fn receive_job(
    ctx: &SessionContext,
    streams: &mut SessionStreams,
    document: &Payload,
    script: Option<Payload>,
    op_id: &str,
) -> Result<JobInput> {
    let document = streams.receive_payload(StreamRole::Job, document).await?;
    ctx.mark_begun(op_id)?;
    let script = match script {
        Some(meta) => Some(streams.receive_payload(StreamRole::Script, &meta).await?),
        None => None,
    };
    Ok(JobInput { document, script })
}

async fn execute_configure(
    ctx: &SessionContext,
    streams: &mut SessionStreams,
    document: &Payload,
    op_id: &str,
) -> Result<NodeFrame> {
    let bytes = streams
        .receive_payload(StreamRole::Machine, document)
        .await?;
    ctx.mark_begun(op_id)?;
    let memory = RemoteMachine::parse(&bytes)?.memory;
    ctx.programs.check_limit(memory)?;
    with_machine_store(ctx, move |s| library::configure(s, &bytes)).await?;
    Ok(NodeFrame::finished(0))
}

async fn execute(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    operation: Operation<'_>,
) -> Result<NodeFrame> {
    let Operation {
        id: op_id,
        request,
        secrets,
    } = operation;
    match request {
        NodeRequest::Configure { document } => {
            execute_configure(ctx, streams, &document, op_id).await
        }
        NodeRequest::Apply {
            document,
            script,
            memory,
            ..
        } => {
            let input = receive_job(ctx, streams, &document, script, op_id).await?;
            let secrets = secrets?;
            execute_job(ctx, control, streams, input, memory, secrets, op_id).await
        }
        NodeRequest::Run { .. } | NodeRequest::Shell { .. } => {
            let start = ProgramStart::of(request, secrets)?;
            execute_program(ctx, control, streams, start, op_id).await
        }
        NodeRequest::Terminal { argv, .. } => {
            execute_terminal(ctx, argv.as_slice(), secrets, op_id).await
        }
        NodeRequest::Fetch { path, resume, zstd } => {
            let resolved = locate_copy_path(ctx, &path).await?;
            copy::serve_fetch(control, resolved, resume, zstd, || {
                streams.open_uni(StreamRole::Fetch)
            })
            .await
        }
        NodeRequest::Store {
            path,
            name,
            mode,
            force,
            zstd,
        } => {
            let resolved = locate_copy_path(ctx, &path).await?;
            let upload = copy::IncomingStore {
                path: resolved,
                name,
                mode,
                force,
                zstd,
            };
            copy::serve_store(
                control,
                upload,
                || streams.accept_uni(StreamRole::Store),
                || ctx.mark_begun(op_id),
            )
            .await
        }
        NodeRequest::LibraryAttach { .. }
        | NodeRequest::LibraryDetach { .. }
        | NodeRequest::LibraryStatus => library::execute(ctx, streams, request, op_id).await,
        // It refuses what is not about tasks.
        request => tasks::execute(ctx, control, streams, request, op_id).await,
    }
}

fn resolve_login_shell() -> String {
    for candidate in ["/bin/zsh", "/usr/bin/zsh", "/bin/bash", "/bin/sh"] {
        if Path::new(candidate).exists() {
            return candidate.into();
        }
    }
    "/bin/sh".into()
}

async fn locate_copy_path(ctx: &SessionContext, path: &str) -> Result<PathBuf> {
    let settings = machine_settings(ctx).await?;
    copy::resolve_path(&ctx.home_dir, &settings.cwd, path)
}

/// A foreground program and how it is attached to the controller.
struct ProgramStart {
    argv: Vec<String>,
    pty: Option<TerminalSize>,
    term: Option<String>,
    zstd: bool,
    memory: Option<MemorySize>,
    /// Whether it gets the credentials for the servers of the Library.
    library_env: bool,
    secrets: Result<Secrets>,
}

impl ProgramStart {
    /// The program of a `Run`, or the login shell of a `Shell`.
    fn of(request: NodeRequest, secrets: Result<Secrets>) -> Result<Self> {
        match request {
            NodeRequest::Run {
                argv,
                pty,
                term,
                zstd,
                memory,
                library_env,
                credentials: _,
            } => Ok(Self {
                argv: argv.into_vec(),
                pty,
                term,
                zstd,
                memory,
                library_env,
                secrets,
            }),
            NodeRequest::Shell {
                size, term, memory, ..
            } => Ok(Self {
                argv: vec![resolve_login_shell(), "-l".into()],
                pty: Some(size),
                term,
                zstd: false,
                memory,
                library_env: true,
                secrets,
            }),
            _ => Err(protocol()),
        }
    }
}

async fn execute_program(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    start: ProgramStart,
    op_id: &str,
) -> Result<NodeFrame> {
    validate_argv(&start.argv)?;
    let mut settings = machine_settings(ctx).await?;
    let out = streams.open_uni(StreamRole::Output).await?;
    let err = match start.pty {
        Some(_) => None,
        None => Some(streams.open_uni(StreamRole::Stderr).await?),
    };
    let input = streams.accept_uni(StreamRole::Input).await?;
    // These can refuse the secrets and the limit. A controller of an earlier revision waits for
    // the streams before it reads an answer.
    let secrets = start.secrets?;
    let session = ctx
        .programs
        .begin(op_id, start.memory.or(settings.memory))?;
    let mut program = session.program(&start.argv, secrets)?;
    // Not before, so that the wait for a stream cannot outlive them.
    if start.library_env {
        program = program.with_library(library::secrets(ctx).await);
    }
    let begin = || ctx.mark_begun(op_id);
    let ended = if let Some(size) = start.pty {
        if let Some(term) = start.term {
            settings.env.insert("TERM".into(), term);
        }
        process::run_pty(out, input, control, settings, program, size, begin).await
    } else {
        let attached = process::PipeStreams {
            stdout: out,
            stderr: err.ok_or_else(protocol)?,
            stdin: Some(input),
        };
        process::run_pipes(attached, control, &settings, program, start.zstd, begin).await
    };
    session.end(ended)
}

fn stage_script(state: &Path, script: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut temp = tempfile::NamedTempFile::new_in(state)?;
    temp.write_all(script)?;
    Ok(temp)
}

async fn execute_job(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    input: JobInput,
    memory: Option<MemorySize>,
    secrets: Secrets,
    op_id: &str,
) -> Result<NodeFrame> {
    let run_dir = ctx.run_dir.clone();
    let (settings, steps, _temp) = with_machine_store(ctx, move |s| {
        let job = input.validate()?;
        let settings = Settings::resolve(s.home, &run_dir, &s.recover()?, Some(&job))?;
        let script = input
            .script
            .as_deref()
            .map(|data| stage_script(s.state, data))
            .transpose()?;
        let mut steps = Vec::new();
        if let Some(file) = &script {
            steps.push(vec![
                "/bin/bash".into(),
                "-e".into(),
                file.path().to_str().ok_or_else(protocol)?.to_owned(),
            ]);
        }
        if let Some(cmds) = job.commands {
            steps.extend(cmds.into_iter().map(node_core::RemoteArgv::into_vec));
        }
        Ok((settings, steps, script))
    })
    .await?;

    let session = ctx.programs.begin(op_id, memory.or(settings.memory))?;
    session.end(run_steps(&session, control, streams, &settings, steps, secrets).await)
}

/// Run the steps of a job until one fails, and return the status of the last one.
async fn run_steps(
    session: &Session,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    settings: &Settings,
    steps: Vec<Vec<String>>,
    mut secrets: Secrets,
) -> Result<i32> {
    let last = steps.len().saturating_sub(1);
    for (index, argv) in steps.into_iter().enumerate() {
        let step = u16::try_from(index + 1).map_err(channel_error)?;
        validate_argv(&argv)?;
        // The last step takes them along, so that none is left here while it runs.
        let secrets = if index == last {
            secrets.take()
        } else {
            secrets.clone()
        };
        let program = session.program(&argv, secrets)?;
        control.send(&NodeFrame::Step { step }).await?;
        let out = streams.open_uni(StreamRole::Output).await?;
        let err = streams.open_uni(StreamRole::Stderr).await?;
        let code = process::run_pipes::<_, _, tokio::io::Empty>(
            process::PipeStreams {
                stdout: out,
                stderr: err,
                stdin: None,
            },
            control,
            settings,
            program,
            false,
            || Ok(()),
        )
        .await?;
        control.send(&NodeFrame::StepDone).await?;
        if !matches!(control.receive().await?, NodeFrame::Drained) {
            return Err(protocol());
        }
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::{MemoryShortage, ShortageScope};

    #[tokio::test]
    async fn a_controller_of_another_revision_gets_no_field_that_it_may_not_know() -> Result<()> {
        let memory = Some(MemoryShortage {
            ended: 1,
            scope: ShortageScope::Machine,
            limit_bytes: None,
        });
        let last = NodeFrame::Finished { status: 3, memory };
        for (revision, sent) in [
            (LOCAL_REVISION, last.clone()),
            ("older", NodeFrame::finished(3)),
        ] {
            let (node, mut controller) = UnixStream::pair()?;
            let mut control = ControlChannel::new(node);
            send_revision(&mut controller, revision).await?;
            // An operator has allowed another one.
            control.verify_revision_as(LOCAL_REVISION, true).await?;
            recv_revision(&mut controller).await?;
            control.send(&last).await?;
            let read: NodeFrame = kleya_ipc::read_frame(&mut controller).await?;
            assert_eq!(read, sent, "{revision}");
        }
        Ok(())
    }

    #[test]
    fn a_reason_for_the_controller_is_always_valid() {
        let long = "é\n".repeat(REMOTE_REASON_CHARS_MAX + 1);
        let exact = "é".repeat(REMOTE_REASON_CHARS_MAX);
        for (reason, sent) in [
            (long.as_str(), "é".repeat(REMOTE_REASON_CHARS_MAX - 1) + "…"),
            (&exact, exact.clone()),
            ("", "internal error".to_owned()),
            ("\u{1b}\n\u{9b}", "internal error".to_owned()),
            ("disk\u{1b}[2J full", "disk[2J full".to_owned()),
        ] {
            let invalid = Error::ConfigInvalid {
                reason: reason.to_owned(),
            };
            assert_eq!(clean_reason(reason), sent);
            assert!(NodeFrame::not_ready(sent.clone(), true).validate().is_ok());
            for error in [invalid, Error::Io(std::io::Error::other(reason))] {
                let reason = sanitize_reason(&error);
                assert_eq!(reason, sent);
                assert!(NodeFrame::Failed { reason }.validate().is_ok());
            }
        }
    }

    #[test]
    fn a_long_error_of_cloud_init_is_cut_to_the_limit() {
        for (chars, sent) in [
            (REMOTE_REASON_CHARS_MAX - 1, REMOTE_REASON_CHARS_MAX - 1),
            (REMOTE_REASON_CHARS_MAX, REMOTE_REASON_CHARS_MAX),
            (REMOTE_REASON_CHARS_MAX + 1, REMOTE_REASON_CHARS_MAX),
        ] {
            let reason = clean_reason(&"é".repeat(chars));
            assert_eq!(reason.chars().count(), sent, "{chars}");
            assert!(NodeFrame::not_ready(reason, true).validate().is_ok());
        }
    }

    #[test]
    fn only_what_examines_a_node_starts_while_it_is_not_ready() {
        let argv = || node_core::RemoteArgv::new(vec!["x".into()]).unwrap();
        let run = NodeRequest::Run {
            argv: argv(),
            pty: None,
            term: None,
            zstd: false,
            memory: None,
            credentials: None,
            library_env: false,
        };
        let size = TerminalSize { rows: 1, cols: 1 };
        let shell = NodeRequest::Shell {
            size,
            term: None,
            memory: None,
            credentials: None,
        };
        let terminal = NodeRequest::Terminal {
            argv: argv(),
            credentials: None,
        };
        let task = || node_core::TaskId::new("3fa91c02").unwrap();
        let start = NodeRequest::TaskStart {
            argv: argv(),
            input: Payload::from_bytes(b"").unwrap(),
            memory: None,
            library_env: false,
            note: crate::tasks::record::tests::note(),
        };
        let until = node_core::TaskUntil::Now;
        let log = NodeRequest::TaskLog {
            task: task(),
            until,
        };
        for (request, examines) in [
            (run, true),
            (shell, true),
            (terminal, false),
            (start, false),
            (NodeRequest::TaskList {}, true),
            (log, true),
            (NodeRequest::TaskStop { task: task() }, true),
            (NodeRequest::TaskRemove { task: task() }, true),
        ] {
            assert_eq!(Checked::NotReady.admits(&request, true), examines);
            assert!(!Checked::NotReady.admits(&request, false));
            assert!(Checked::Ready.admits(&request, false));
            assert!(!Checked::Not.admits(&request, true));
        }
    }
}

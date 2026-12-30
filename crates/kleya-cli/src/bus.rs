//! Local `kleyad.sock`, `kleyad-streams.sock`, and `caps/<cap>/<instance>.sock` IPC client.
//!
//! `kleya` links zero `iroh` crates and delegates all mesh transport to `kleyad`.

use crate::{
    bindings::{is_manual, BindingStore},
    caller::Kleya,
    daemon_env::pass_on,
    output,
    plugin::build_provider_config,
};
use kleya_core::{
    limits::NODE_WAIT_HINT_SECONDS, remote::Enrollment, AlpnName, Blake3Digest, Error, IpcVersion,
    IrohEndpointId, ParsedConfig, PluginName, Result,
};
use kleya_ipc::{
    claim_stream, connect_verified, is_system_runtime_dir, resolve_runtime_dir,
    verify_trusted_bin_dir, verify_trusted_executable, write_frame, BusClientKind, BusErrorCode,
    BusHello, BusRequest, BusResponse, CapabilityDescriptor, CoreFrame, FrameReader, HostBinding,
    HostBindingState, RemoteCoreOptions, StreamClaimToken, StreamDirection, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME, PAIRING_NOT_PREPARED,
};
use rustix::process::{kill_process, Pid, Signal};
use serde::de::DeserializeOwned;
use space_core::model::{SpaceIpcRequest, SpaceIpcResponse};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

/// Build revision compiled into this `kleya` executable.
pub const LOCAL_REVISION: &str = env!("KLEYA_REVISION");

/// Maximum time to wait for an auto-started local `kleyad` to accept connections.
const AUTOSTART_TIMEOUT: Duration = Duration::from_secs(5);
const AUTOSTART_POLL: Duration = Duration::from_millis(50);
const NODE_WAIT_HINT: Duration = Duration::from_secs(NODE_WAIT_HINT_SECONDS);
/// Maximum time to wait for systemd to start the `kleyad` of a Node again (`RestartSec` is 5 s).
const SERVICE_RESTART_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const INBOUND_STREAM_TIMEOUT: Duration = Duration::from_secs(30);
const INBOUND_UNI_STREAM_ID_MIN: u64 = 1_000_000;
const MAX_BUFFERED_UNI_CLAIMS: usize = 32;
const MAX_CLAIMED_UNI_STREAMS: usize = 16;

/// Resolved runtime directory and socket paths for `kleyad`.
#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub runtime_dir: PathBuf,
    pub kleyad_sock: PathBuf,
    pub streams_sock: PathBuf,
}

/// Host identity reported by `kleyad` in response to `BusRequest::HostInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHostInfo {
    pub endpoint_id: IrohEndpointId,
    pub pqc_digest: Blake3Digest,
    pub fingerprint: Blake3Digest,
    pub revision: String,
}

/// Session handle returned by `BusRequest::DialPeer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedSession {
    pub session_id: String,
    pub peer: IrohEndpointId,
    pub channel_binding: Blake3Digest,
    pub verified_peer_pqc: Option<Blake3Digest>,
}

/// Answer of a remote `kleyad`, forwarded by the local one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAnswer {
    /// Trust record after the exchange.
    pub binding: Option<HostBinding>,
    /// Frame the Node answered with.
    pub frame: CoreFrame,
    /// Build revision the Node's `kleyad` announced.
    pub node_revision: String,
}

/// Refusal of a request by the local `kleyad`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusFailure {
    /// Kind of failure. For a remote request it tells whether the Node may have acted.
    pub code: BusErrorCode,
    /// Reason in words.
    pub reason: String,
}

impl From<BusFailure> for Error {
    fn from(failure: BusFailure) -> Self {
        map_bus_error(failure.code, &failure.reason)
    }
}

/// A frame or reply that `sender` got wrong. The message does not repeat any of it.
///
/// What `serde_json` and the validators say can quote the input, so it is left out.
pub(crate) fn invalid_reply(sender: &str, what: &str) -> Error {
    let message = format!("{sender} sent an invalid {what}");
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// Whether the error is that of [`invalid_reply`], and not that there is no answer.
pub(crate) fn is_invalid_reply(error: &Error) -> bool {
    matches!(error, Error::Io(e) if e.kind() == io::ErrorKind::InvalidData)
}

/// How [`invalid_reply`] names the daemon of a Space on this host, one on a Node, and its answer.
pub(crate) const SPACED: &str = "kleya-spaced";
pub(crate) const NODE_SPACED: &str = "the Node's kleya-spaced";
pub(crate) const SPACE_REPLY: &str = "SpaceIpcResponse";

/// Whether the error is that the daemon of a Space has sent an answer that cannot be read.
pub(crate) fn is_invalid_space_reply(error: &Error) -> bool {
    let is_from = |sender| error.to_string() == invalid_reply(sender, SPACE_REPLY).to_string();
    is_invalid_reply(error) && [SPACED, NODE_SPACED].into_iter().any(is_from)
}

/// Read a frame and name its sender if it is too large or not a `what`.
pub(crate) async fn read_frame_from<T: DeserializeOwned>(
    stream: &mut UnixStream,
    sender: &str,
    what: &str,
) -> Result<T> {
    read_next_frame_from(&mut FrameReader::default(), stream, sender, what).await
}

/// [`read_frame_from`] for a read that may be dropped before its end. `frames` keeps the part of
/// the frame that has arrived for the next read.
pub(crate) async fn read_next_frame_from<T: DeserializeOwned>(
    frames: &mut FrameReader,
    stream: &mut UnixStream,
    sender: &str,
    what: &str,
) -> Result<T> {
    frames.read(stream).await.map_err(|e| {
        if is_invalid_reply(&e) {
            invalid_reply(sender, what)
        } else {
            e
        }
    })
}

async fn read_response(stream: &mut UnixStream) -> Result<BusResponse> {
    let response: BusResponse = read_frame_from(stream, "the local kleyad", "BusResponse").await?;
    if let BusResponse::RemoteCoreReply { frame, .. } = &response {
        let valid = frame.validate();
        valid.map_err(|_| invalid_reply("the Node's kleyad", "CoreFrame"))?;
    }
    let valid = response.validate();
    valid.map_err(|_| invalid_reply("the local kleyad", "BusResponse"))?;
    Ok(response)
}

/// Outcome of asking a running local `kleyad` to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonHalt {
    Stopped,
    Absent,
    Busy,
    /// It is a service of this Node and was not asked to stop: systemd would not start it again,
    /// and nobody could reach the Node.
    Service,
}

/// Resolve the trusted binary directory for `kleyad`, capability daemons, and plugins.
pub fn resolve_bin_dir(cfg: &ParsedConfig) -> Result<PathBuf> {
    if let Some(dir) = &cfg.bin_dir {
        return Ok(dir.clone());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(canon) = exe.canonicalize() {
            if let Some(parent) = canon.parent() {
                if parent.is_dir() {
                    return Ok(parent.to_path_buf());
                }
            }
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Error::ConfigInvalid {
            reason: "cannot determine capabilities.bin_dir (HOME is unset)".into(),
        })?;
    Ok(home.join(".local/bin"))
}

/// Resolve `kleyad.sock` and `kleyad-streams.sock` using `KLEYA_RUNTIME_DIR` if set,
/// otherwise `kleya_ipc::resolve_runtime_dir` (including automatic `SUN_LEN` fallback).
pub fn resolve_runtime_paths() -> Result<RuntimePaths> {
    let env_override = std::env::var_os("KLEYA_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let runtime_dir = resolve_runtime_dir(env_override.as_deref(), false)?;
    let kleyad_sock = runtime_dir.join(KLEYAD_SOCKET_NAME);
    let streams_sock = runtime_dir.join(KLEYAD_STREAMS_SOCKET_NAME);
    Ok(RuntimePaths {
        runtime_dir,
        kleyad_sock,
        streams_sock,
    })
}

/// Parse optional `KLEYA_PEER_DIRECT_ADDRS` comma-separated `host:port` hints (for LAN/loopback tests).
#[must_use]
pub fn direct_addrs_from_env() -> Vec<String> {
    std::env::var("KLEYA_PEER_DIRECT_ADDRS").map_or_else(
        |_| Vec::new(),
        |raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        },
    )
}

/// Connected client speaking `BusHello` / `BusRequest` / `BusResponse` over `kleyad.sock`.
pub struct KleyadBus {
    stream: UnixStream,
    paths: RuntimePaths,
    pending_uni_claims: VecDeque<(String, StreamClaimToken)>,
    claimed_uni_roles: HashMap<u8, VecDeque<UnixStream>>,
    /// Whether a request to a Node that takes long says so, and names a Node that does not
    /// answer. A caller that waits for its Node turns this off and says so itself.
    pub(crate) announces_waits: bool,
    /// The configuration of this command, from which `kleyad` gets that of the provider when it
    /// has to pair a Node first.
    config: Option<Box<ParsedConfig>>,
}

impl KleyadBus {
    /// Connect to an already-running `kleyad` without auto-starting it.
    pub async fn connect_existing(paths: &RuntimePaths) -> Result<Option<Self>> {
        if !paths.kleyad_sock.exists() {
            return Ok(None);
        }
        let Ok(mut stream) = connect_verified(&paths.kleyad_sock).await else {
            return Ok(None);
        };
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Cli,
            revision: LOCAL_REVISION.to_owned(),
        };
        hello.validate()?;
        write_frame(&mut stream, &hello).await?;
        Ok(Some(Self {
            stream,
            paths: paths.clone(),
            pending_uni_claims: VecDeque::new(),
            claimed_uni_roles: HashMap::new(),
            announces_waits: true,
            config: None,
        }))
    }

    /// Connect to `kleyad`, auto-starting a trusted `kleyad` binary from `bin_dir` if absent.
    ///
    /// On a Node only systemd starts it. Another one would replace its sockets, with an identity
    /// that the controller does not know.
    pub async fn connect_or_start(cfg: &ParsedConfig, paths: &RuntimePaths) -> Result<Self> {
        let mut bus = Self::connect_or_spawn(cfg, paths).await?;
        bus.config = Some(Box::new(cfg.clone()));
        Ok(bus)
    }

    async fn connect_or_spawn(cfg: &ParsedConfig, paths: &RuntimePaths) -> Result<Self> {
        if let Some(bus) = Self::connect_existing(paths).await? {
            return Ok(bus);
        }
        if is_system_runtime_dir(&paths.runtime_dir) {
            return Self::wait_for_service(paths).await;
        }
        let bin_dir = resolve_bin_dir(cfg)?;
        let kleyad = find_trusted_kleyad(&bin_dir)?;
        let mut child = spawn_detached_kleyad(&kleyad, &paths.runtime_dir, &bin_dir)?;

        // An early exit does not end the wait: another `kleya` may have started the `kleyad`
        // that made this one exit.
        let deadline = Instant::now() + AUTOSTART_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(bus) = Self::connect_existing(paths).await? {
                return Ok(bus);
            }
            tokio::time::sleep(AUTOSTART_POLL).await;
        }
        let exited = match child.try_wait() {
            Ok(Some(status)) => format!(" (it exited with {status})"),
            Ok(None) | Err(_) => String::new(),
        };
        Err(Error::Io(std::io::Error::other(format!(
            "local kleyad did not become ready at {} within {}s{exited}; \
             to see the reason, run: kleyad serve",
            paths.kleyad_sock.display(),
            AUTOSTART_TIMEOUT.as_secs()
        ))))
    }

    /// Wait for the `kleyad` of this Node, which may be restarting.
    async fn wait_for_service(paths: &RuntimePaths) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + SERVICE_RESTART_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(AUTOSTART_POLL).await;
            if let Some(bus) = Self::connect_existing(paths).await? {
                return Ok(bus);
            }
        }
        Err(Error::Io(io::Error::other(format!(
            "the kleyad of this Node does not answer at {}; to see the reason, run: \
             systemctl status kleyad",
            paths.kleyad_sock.display()
        ))))
    }

    /// Borrow the peer's Unix process ID (`SO_PEERCRED` / `LOCAL_PEERCRED`).
    pub fn peer_pid(&self) -> Result<Option<i32>> {
        Ok(self.stream.peer_cred()?.pid())
    }

    /// Borrow the runtime paths used by this bus client.
    #[must_use]
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// Send one `BusRequest` and return the matching `BusResponse`, buffering any asynchronous
    /// inbound unidirectional `StreamReady` notifications emitted by active sessions.
    pub async fn request(&mut self, req: &BusRequest) -> Result<BusResponse> {
        Ok(self.try_request(req).await??)
    }

    /// Like [`Self::request`], but keep the code of a refusal by `kleyad`. The outer error means
    /// that `kleyad` itself could not be asked.
    async fn try_request(
        &mut self,
        req: &BusRequest,
    ) -> Result<std::result::Result<BusResponse, BusFailure>> {
        req.validate()?;
        write_frame(&mut self.stream, req).await?;
        loop {
            match read_response(&mut self.stream).await? {
                BusResponse::StreamReady {
                    session_id,
                    stream_id,
                    direction: StreamDirection::Uni,
                    role: None,
                    claim_token,
                } if stream_id >= INBOUND_UNI_STREAM_ID_MIN => {
                    if self.pending_uni_claims.len() >= MAX_BUFFERED_UNI_CLAIMS {
                        return Err(Error::Io(std::io::Error::other(
                            "inbound unidirectional stream queue overflow",
                        )));
                    }
                    self.pending_uni_claims.push_back((session_id, claim_token));
                }
                BusResponse::Error { code, reason } => {
                    return Ok(Err(BusFailure { code, reason }));
                }
                other => return Ok(Ok(other)),
            }
        }
    }

    /// Accept and claim the next inbound unidirectional stream carrying `expected_role`
    /// on `expected_session_id`.
    pub async fn accept_uni_stream(
        &mut self,
        expected_session_id: &str,
        expected_role: u8,
    ) -> Result<UnixStream> {
        if let Some(stream) = self
            .claimed_uni_roles
            .get_mut(&expected_role)
            .and_then(VecDeque::pop_front)
        {
            return Ok(stream);
        }
        tokio::time::timeout(INBOUND_STREAM_TIMEOUT, async {
            loop {
                let (sess_id, token) = if let Some(queued) = self.pending_uni_claims.pop_front() {
                    queued
                } else {
                    match read_response(&mut self.stream).await? {
                        BusResponse::StreamReady {
                            session_id,
                            direction: StreamDirection::Uni,
                            claim_token,
                            ..
                        } => (session_id, claim_token),
                        BusResponse::Error { code, reason } => {
                            return Err(map_bus_error(code, &reason));
                        }
                        _ => continue,
                    }
                };
                if sess_id != expected_session_id {
                    continue;
                }
                let mut stream = claim_stream(&self.paths.streams_sock, &token).await?;
                let role_byte = stream.read_u8().await?;
                if role_byte == expected_role {
                    return Ok(stream);
                }
                let total: usize = self.claimed_uni_roles.values().map(VecDeque::len).sum();
                if total >= MAX_CLAIMED_UNI_STREAMS {
                    return Err(Error::Io(std::io::Error::other(
                        "buffered inbound role stream limit exceeded",
                    )));
                }
                self.claimed_uni_roles
                    .entry(role_byte)
                    .or_default()
                    .push_back(stream);
            }
        })
        .await
        .map_err(|_| {
            Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for inbound capability stream",
            ))
        })?
    }

    /// Query local `kleyad` identity and revision.
    pub async fn host_info(&mut self) -> Result<LocalHostInfo> {
        match self.request(&BusRequest::HostInfo).await? {
            BusResponse::HostInfo {
                endpoint_id,
                pqc_digest,
                fingerprint,
                revision,
                ..
            } => Ok(LocalHostInfo {
                endpoint_id,
                pqc_digest,
                fingerprint,
                revision,
            }),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected reply to HostInfo",
            ))),
        }
    }

    /// Refuse a local `kleyad` of another build, which would refuse the Nodes of this one.
    pub(crate) async fn require_own_revision(&mut self) -> Result<LocalHostInfo> {
        let info = self.host_info().await?;
        if info.revision == LOCAL_REVISION {
            return Ok(info);
        }
        Err(Error::Io(io::Error::other(format!(
            "the local kleyad runs revision {}, but this kleya is {LOCAL_REVISION}; \
             run: {Kleya} daemon stop",
            info.revision
        ))))
    }

    /// Query capabilities currently registered with `kleyad`.
    pub async fn list_capabilities(&mut self) -> Result<Vec<CapabilityDescriptor>> {
        match self.request(&BusRequest::ListCapabilities).await? {
            BusResponse::Capabilities { capabilities } => Ok(capabilities),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected reply to ListCapabilities",
            ))),
        }
    }

    /// Open a peer session over a capability ALPN.
    pub async fn dial_peer(
        &mut self,
        peer: IrohEndpointId,
        alpn: AlpnName,
        route_key: Option<Blake3Digest>,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<OpenedSession> {
        match self
            .request(&BusRequest::DialPeer {
                peer,
                alpn,
                route_key,
                relay_url,
                direct_addrs,
            })
            .await?
        {
            BusResponse::SessionOpened {
                session_id,
                peer,
                channel_binding,
                verified_peer_pqc,
            } => Ok(OpenedSession {
                session_id,
                peer,
                channel_binding,
                verified_peer_pqc,
            }),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected reply to DialPeer",
            ))),
        }
    }

    /// Open a bridged QUIC stream on an active session and claim it on `kleyad-streams.sock`.
    pub async fn open_and_claim_stream(
        &mut self,
        session_id: &str,
        direction: StreamDirection,
        role: Option<u8>,
    ) -> Result<(u64, StreamClaimToken, UnixStream)> {
        let resp = self
            .request(&BusRequest::OpenStream {
                session_id: session_id.to_owned(),
                direction,
                role,
            })
            .await?;
        let BusResponse::StreamReady {
            stream_id,
            claim_token,
            ..
        } = resp
        else {
            return Err(Error::Io(std::io::Error::other(
                "unexpected reply to OpenStream",
            )));
        };
        let stream = claim_stream(&self.paths.streams_sock, &claim_token).await?;
        Ok((stream_id, claim_token, stream))
    }

    /// Close an active peer session cleanly.
    pub async fn close_session(&mut self, session_id: &str) -> Result<()> {
        let _ = self
            .request(&BusRequest::CloseSession {
                session_id: session_id.to_owned(),
            })
            .await?;
        Ok(())
    }

    /// Revoke a Node in the local `kleyad`, which does not contact the Node. Return the stored
    /// binding and the number of connections closed, or the refusal.
    pub async fn revoke_host(
        &mut self,
        binding: HostBinding,
    ) -> Result<std::result::Result<(HostBinding, u64), BusFailure>> {
        let request = BusRequest::RevokeHost {
            binding: Box::new(binding),
        };
        match self.try_request(&request).await? {
            Ok(BusResponse::HostRevoked {
                binding,
                closed_sessions,
            }) => Ok(Ok((*binding, closed_sessions))),
            Err(failure) => Ok(Err(failure)),
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected reply to RevokeHost",
            ))),
        }
    }

    /// Send a `kleya/core/1` control frame to a remote `kleyad` via local `kleyad`.
    pub async fn remote_core(
        &mut self,
        binding: HostBinding,
        frame: CoreFrame,
    ) -> Result<CoreFrame> {
        let options = RemoteCoreOptions {
            direct_addrs: direct_addrs_from_env(),
            ..RemoteCoreOptions::default()
        };
        let (_updated, reply) = self
            .remote_core_with_options(binding, frame, options)
            .await?;
        Ok(reply)
    }

    /// Send a `kleya/core/1` control frame with explicit options and return `(updated_binding, reply)`.
    pub async fn remote_core_with_options(
        &mut self,
        binding: HostBinding,
        frame: CoreFrame,
        options: RemoteCoreOptions,
    ) -> Result<(Option<HostBinding>, CoreFrame)> {
        let answer = self.try_remote_core(binding, frame, options).await??;
        Ok((answer.binding, answer.frame))
    }

    /// The configuration with which the provider of `binding` seals the secret of a Node that is
    /// not paired yet. `kleyad` pairs such a Node before it sends any frame.
    fn config_to_pair(&self, binding: &HostBinding) -> Option<serde_json::Value> {
        let config = self.config.as_deref().filter(|_| is_sealed(binding))?;
        Some(build_provider_config(config, &binding.provider))
    }

    /// Send a `kleya/core/1` control frame and return the whole answer, or the failure with the
    /// code that tells whether the Node may have acted on the frame.
    pub async fn try_remote_core(
        &mut self,
        binding: HostBinding,
        frame: CoreFrame,
        mut options: RemoteCoreOptions,
    ) -> Result<std::result::Result<RemoteAnswer, BusFailure>> {
        if options.direct_addrs.is_empty() {
            options.direct_addrs = direct_addrs_from_env();
        }
        if options.provider_config.is_none() {
            options.provider_config = self.config_to_pair(&binding);
        }
        let (node, provider) = (binding.host_id.clone(), binding.provider.clone());
        // A binary takes its time. Its Node has answered before.
        let hints = self.announces_waits && !frame.carries_binary();
        let request = BusRequest::RemoteCoreRequest {
            binding: Box::new(binding),
            frame,
            options: Box::new(options),
        };
        let named = self.announces_waits;
        let asked = tokio::time::Instant::now();
        let hint = || {
            let node = name_of_node(&node);
            output::hint(format_args!("waiting for Node '{node}' to answer"));
        };
        let answer = hint_if_slow(self.try_request(&request), hints, hint).await?;
        match answer {
            Ok(BusResponse::RemoteCoreReply {
                frame,
                node_revision,
                binding,
            }) => Ok(Ok(RemoteAnswer {
                binding: binding.map(|b| *b),
                frame,
                node_revision,
            })),
            Err(mut failure) => {
                if named && failure.code == BusErrorCode::NoAnswer {
                    failure.reason = no_answer(&name_of_node(&node), &provider, asked.elapsed());
                }
                let is_unprepared = failure.reason.starts_with(PAIRING_NOT_PREPARED);
                if named && is_unprepared && failure.code == BusErrorCode::Invalid {
                    failure.reason = not_paired(&failure.reason, &provider);
                }
                Ok(Err(failure))
            }
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected reply to RemoteCoreRequest",
            ))),
        }
    }
}

/// Wait for `answer`, and call `hint` once if it takes [`NODE_WAIT_HINT`] and `hints` is set.
async fn hint_if_slow<T>(answer: impl Future<Output = T>, hints: bool, hint: impl FnOnce()) -> T {
    let mut answer = std::pin::pin!(answer);
    if hints {
        tokio::select! {
            biased;
            () = tokio::time::sleep(NODE_WAIT_HINT) => hint(),
            answer = &mut answer => return answer,
        }
    }
    answer.await
}

/// How the operator names the Node `host_id`.
pub(crate) fn name_of_node(host_id: &str) -> String {
    let store = BindingStore::open_default();
    let name = store.and_then(|store| store.name_of(host_id));
    name.ok().flatten().unwrap_or_else(|| host_id.to_owned())
}

/// Whether the provider on this host has to seal a secret before `kleyad` can reach the Node.
fn is_sealed(binding: &HostBinding) -> bool {
    binding.state == HostBindingState::Pending && binding.enrollment == Enrollment::Secret
}

/// What to do if this host could not prepare the pairing with a Node that a launch left pending.
fn not_paired(reason: &str, provider: &PluginName) -> String {
    format!(
        "{reason}. A launch has left this Node pending, so pairing needs access to the account of \
         the provider: repeat the command with the --profile and --region of the launch, or set \
         them as profile and region in [providers.{provider}]"
    )
}

fn no_answer(node: &str, provider: &PluginName, waited: Duration) -> String {
    let seconds = waited.as_secs();
    let text = format!(
        "Node '{node}' did not answer within {seconds} s. It may be starting, stopped or without \
         a network"
    );
    // No provider lists a Node that was enrolled by hand.
    if is_manual(provider) {
        return text;
    }
    format!("{text}. {}", state_at(provider))
}

/// Where the state of a Node of `provider` can be seen.
pub(crate) fn state_at(provider: &PluginName) -> String {
    format!("'{Kleya} list --provider {provider}' shows its state")
}

/// Send one framed request to the control socket of a Space on this host.
pub(crate) async fn ask_space(
    socket: &Path,
    request: &SpaceIpcRequest,
) -> Result<SpaceIpcResponse> {
    let mut stream = connect_verified(socket).await?;
    write_frame(&mut stream, request).await?;
    let (sender, what) = (SPACED, SPACE_REPLY);
    let response: SpaceIpcResponse = read_frame_from(&mut stream, sender, what).await?;
    let valid = response.validate();
    valid.map_err(|_| invalid_reply(sender, what))?;
    Ok(response)
}

/// Stop the running local `kleyad` daemon cleanly.
///
/// When `only_if_idle` is `true` (used by `kleya update`), refuses to stop `kleyad` if any
/// capability daemons are currently registered and returns [`DaemonHalt::Busy`]. Never stops the
/// `kleyad` of a Node.
pub async fn stop_local_kleyad(paths: &RuntimePaths, only_if_idle: bool) -> Result<DaemonHalt> {
    let Some(mut bus) = KleyadBus::connect_existing(paths).await? else {
        return Ok(DaemonHalt::Absent);
    };
    if is_system_runtime_dir(&paths.runtime_dir) {
        return Ok(DaemonHalt::Service);
    }
    if only_if_idle && !bus.list_capabilities().await?.is_empty() {
        return Ok(DaemonHalt::Busy);
    }
    let Some(raw_pid) = bus.peer_pid()? else {
        return Err(Error::Io(std::io::Error::other(
            "cannot determine local kleyad PID from socket peer credentials",
        )));
    };
    let pid = Pid::from_raw(raw_pid).ok_or_else(|| {
        Error::Io(std::io::Error::other(
            "invalid peer PID reported by local kleyad",
        ))
    })?;
    drop(bus);

    kill_process(pid, Signal::TERM)
        .map_err(|e| Error::Io(std::io::Error::other(format!("SIGTERM kleyad failed: {e}"))))?;

    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if KleyadBus::connect_existing(paths).await?.is_none() {
            return Ok(DaemonHalt::Stopped);
        }
        tokio::time::sleep(AUTOSTART_POLL).await;
    }
    Ok(DaemonHalt::Busy)
}

/// Locate and trust-verify `kleyad` inside `bin_dir`.
pub fn find_trusted_kleyad(bin_dir: &Path) -> Result<PathBuf> {
    verify_trusted_bin_dir(bin_dir)?;
    let candidate = bin_dir.join("kleyad");
    if !candidate.exists() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "kleyad binary not found in {}; install it there from the kleya-daemon archive \
                 of the release kleya came from",
                bin_dir.display()
            ),
        });
    }
    verify_trusted_executable(bin_dir, "kleyad")
}

fn spawn_detached_kleyad(kleyad: &Path, run_dir: &Path, bin_dir: &Path) -> Result<Child> {
    let mut cmd = Command::new(kleyad);
    cmd.arg("serve")
        .arg("--run-dir")
        .arg(run_dir)
        .arg("--bin-dir")
        .arg(bin_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    pass_on(&mut cmd, std::env::vars_os());
    cmd.spawn().map_err(|e| {
        Error::Io(std::io::Error::other(format!(
            "failed to auto-start {}: {e}",
            kleyad.display()
        )))
    })
}

fn map_bus_error(code: BusErrorCode, reason: &str) -> Error {
    match code {
        BusErrorCode::Invalid => Error::ConfigInvalid {
            reason: reason.to_owned(),
        },
        BusErrorCode::NotFound => Error::ConfigInvalid {
            reason: format!("not found on kleyad bus: {reason}"),
        },
        BusErrorCode::Unauthorized => Error::ConfigInvalid {
            reason: format!("unauthorized on kleyad bus: {reason}"),
        },
        BusErrorCode::RevisionMismatch => Error::RevisionMismatch {
            reason: reason.to_owned(),
        },
        BusErrorCode::NoAnswer => Error::Io(io::Error::other(reason.to_owned())),
        BusErrorCode::Busy | BusErrorCode::Stale | BusErrorCode::Io => {
            Error::Io(std::io::Error::other(format!("kleyad bus error: {reason}")))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_ipc::read_frame;
    use kleya_ipc::PrivateUnixListener;

    #[test]
    fn a_node_without_an_answer_is_looked_up_at_its_own_provider() {
        let told = |provider| {
            let provider = PluginName::new(provider).unwrap();
            no_answer("dev", &provider, Duration::from_secs(30))
        };
        assert!(told("hetzner").ends_with(". 'kleya list --provider hetzner' shows its state"));
        let by_hand = told("manual");
        assert!(by_hand.ends_with("or without a network"), "{by_hand}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_answer_gets_one_hint() {
        let seconds = Duration::from_secs;
        assert_eq!(NODE_WAIT_HINT, seconds(3));
        for (delay, hints, expected) in [
            (0, true, 0),
            (2, true, 0),
            (3, true, 1),
            (4, true, 1),
            (60, true, 1),
            (60, false, 0),
        ] {
            let mut shown = 0;
            let answer = async {
                tokio::time::sleep(seconds(delay)).await;
                delay
            };
            assert_eq!(hint_if_slow(answer, hints, || shown += 1).await, delay);
            assert_eq!(shown, expected, "{delay} s, {hints}");
        }
    }

    /// The Node could have said why all the time, so nobody waits longer for its reason.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_does_not_come_is_waited_for_once() {
        let (control, _node) = UnixStream::pair().unwrap();
        let mut control = crate::node_control::Control::new(control, "box-1", true);
        let (stream, _kleyad) = UnixStream::pair().unwrap();
        let mut bus = KleyadBus {
            stream,
            paths: RuntimePaths {
                runtime_dir: PathBuf::new(),
                kleyad_sock: PathBuf::new(),
                streams_sock: PathBuf::new(),
            },
            pending_uni_claims: VecDeque::new(),
            claimed_uni_roles: HashMap::new(),
            announces_waits: false,
            config: None,
        };
        let started = tokio::time::Instant::now();
        let waited = control.beside(bus.accept_uni_stream("s1", 2)).await;
        assert!(waited.unwrap_err().to_string().contains("timed out"));
        assert_eq!(started.elapsed(), INBOUND_STREAM_TIMEOUT);
    }

    #[tokio::test]
    async fn bus_client_connects_and_queries_mock_kleyad() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let run_dir = tmp.path().join("run");
        let sock = run_dir.join(KLEYAD_SOCKET_NAME);
        let streams_sock = run_dir.join(KLEYAD_STREAMS_SOCKET_NAME);
        let listener = PrivateUnixListener::bind(sock.clone())?;
        let paths = RuntimePaths {
            runtime_dir: run_dir,
            kleyad_sock: sock,
            streams_sock,
        };

        let ep = IrohEndpointId::new("a".repeat(64))?;
        let pqc = Blake3Digest::new("b".repeat(64))?;
        let fp = Blake3Digest::new("c".repeat(64))?;
        let ep_srv = ep.clone();
        let pqc_srv = pqc.clone();
        let fp_srv = fp.clone();

        let server = tokio::spawn(async move {
            let mut s = listener.accept().await;
            let hello: BusHello = read_frame(&mut s).await?;
            assert_eq!(hello.ipc_version, IpcVersion::V1);
            assert_eq!(hello.client_kind, BusClientKind::Cli);

            let req: BusRequest = read_frame(&mut s).await?;
            assert_eq!(req, BusRequest::HostInfo);
            write_frame(
                &mut s,
                &BusResponse::HostInfo {
                    endpoint_id: ep_srv,
                    pqc_digest: pqc_srv,
                    fingerprint: fp_srv,
                    revision: "rev123".into(),
                    relay_url: None,
                    direct_addrs: Vec::new(),
                },
            )
            .await?;

            let req2: BusRequest = read_frame(&mut s).await?;
            assert_eq!(req2, BusRequest::ListCapabilities);
            write_frame(
                &mut s,
                &BusResponse::Capabilities {
                    capabilities: vec![],
                },
            )
            .await?;
            Ok::<_, Error>(())
        });

        let mut client = KleyadBus::connect_existing(&paths)
            .await?
            .expect("connected");
        let info = client.host_info().await?;
        assert_eq!(info.endpoint_id, ep);
        assert_eq!(info.pqc_digest, pqc);
        assert_eq!(info.fingerprint, fp);
        assert_eq!(info.revision, "rev123");
        assert_eq!(client.list_capabilities().await?, Vec::new());
        server.await.unwrap()?;
        Ok(())
    }

    /// Paths of the services of a Node, with sockets in `dir`, and a `kleyad` that leaves a mark.
    fn node_with_a_kleyad(dir: &Path) -> (RuntimePaths, ParsedConfig, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let (bin_dir, started) = (dir.join("bin"), dir.join("started"));
        kleya_ipc::ensure_private_dir(&bin_dir).unwrap();
        let kleyad = bin_dir.join("kleyad");
        let script = format!("#!/bin/sh\n: >'{}'\n", started.display());
        std::fs::write(&kleyad, script).unwrap();
        std::fs::set_permissions(&kleyad, std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths {
            runtime_dir: PathBuf::from("/run/kleya"),
            kleyad_sock: dir.join("run").join(KLEYAD_SOCKET_NAME),
            streams_sock: dir.join("run").join(KLEYAD_STREAMS_SOCKET_NAME),
        };
        let mut cfg = kleya_core::Config::default().parse().unwrap();
        cfg.bin_dir = Some(bin_dir);
        (paths, cfg, started)
    }

    #[tokio::test(start_paused = true)]
    async fn a_kleyad_of_its_own_never_takes_the_place_of_the_service_on_a_node() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let (paths, cfg, started) = node_with_a_kleyad(tmp.path());
        let refused = KleyadBus::connect_or_start(&cfg, &paths).await.err();
        assert!(!started.exists(), "kleya started a kleyad in /run/kleya");
        let said = refused.unwrap().to_string();
        assert!(said.contains("systemctl status kleyad"), "{said}");
    }

    #[tokio::test]
    async fn the_service_on_a_node_is_used_once_it_is_back_and_is_never_stopped() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let (paths, cfg, started) = node_with_a_kleyad(tmp.path());
        let absent = stop_local_kleyad(&paths, false).await.unwrap();
        assert_eq!(absent, DaemonHalt::Absent);

        let restart = async {
            tokio::time::sleep(AUTOSTART_POLL * 3).await;
            PrivateUnixListener::bind(paths.kleyad_sock.clone()).unwrap()
        };
        let (bus, _listener) = tokio::join!(KleyadBus::connect_or_start(&cfg, &paths), restart);
        // The peer is this process, which a signal would end.
        let own_pid = i32::try_from(std::process::id()).unwrap();
        assert_eq!(bus.unwrap().peer_pid().unwrap(), Some(own_pid));
        for only_if_idle in [false, true] {
            let halt = tokio::time::timeout(STOP_TIMEOUT, stop_local_kleyad(&paths, only_if_idle));
            assert_eq!(halt.await.unwrap().unwrap(), DaemonHalt::Service);
        }
        assert!(!started.exists());
    }
}

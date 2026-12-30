//! Canonical protocol messages for the `v1` Unix-socket capability bus,
//! `kleya/core/1` control frames, `HostBinding` trust records, and `enroll-provider/v1`.

use crate::paths::socket_path_fits;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    limits::{HEX_DIGEST_BYTES, REMOTE_REASON_CHARS_MAX},
    remote::Enrollment,
    AlpnName, Blake3Digest, CapabilityName, Error, IpcVersion, IrohEndpointId, PluginName, Result,
};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use zeroize::{Zeroize, Zeroizing};

/// Protocol version identifier for one-shot workload enrollment helpers.
pub const ENROLL_PROVIDER_PROTOCOL_V1: &str = "enroll-provider/v1";

/// Maximum byte length of a capability instance identifier.
pub const INSTANCE_ID_BYTES_MAX: usize = 63;

/// Maximum revision string length in bytes.
pub const REVISION_BYTES_MAX: usize = 64;

/// Maximum binary size of `CoreFrame::InstallCore` and `CoreFrame::InstallCapability` (256 MiB).
pub const CAPABILITY_BINARY_BYTES_MAX: u64 = 256 * 1024 * 1024;

/// Maximum byte length of a host identifier (`ProviderNodeId` bound).
pub const HOST_ID_BYTES_MAX: usize = 128;

/// Maximum byte length of a provider scope identifier.
pub const SCOPE_BYTES_MAX: usize = 256;

const _: () = assert!(INSTANCE_ID_BYTES_MAX == 63);
const _: () = assert!(REVISION_BYTES_MAX == 64);
const _: () = assert!(CAPABILITY_BINARY_BYTES_MAX == 268_435_456);
const _: () = assert!(HOST_ID_BYTES_MAX == 128 && SCOPE_BYTES_MAX == 256);

// Constant regex literal verified by protocol unit tests.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static INSTANCE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,62}$").expect("static regex compiles"));

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn nullable<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

/// Validate a capability instance identifier (`^[a-z0-9][a-z0-9_-]{0,62}$`).
pub fn validate_instance_id(instance: &str) -> Result<()> {
    if instance.is_empty() || instance.len() > INSTANCE_ID_BYTES_MAX {
        return Err(invalid(format!(
            "instance id must be 1..={INSTANCE_ID_BYTES_MAX} bytes"
        )));
    }
    if !INSTANCE_ID_RE.is_match(instance) {
        return Err(invalid(format!(
            "instance id '{instance}' must match ^[a-z0-9][a-z0-9_-]{{0,62}}$"
        )));
    }
    Ok(())
}

/// Validate a host identifier (`1..=128` printable ASCII bytes, free of path separators or `..`).
pub fn validate_host_id(host_id: &str) -> Result<()> {
    if host_id.is_empty()
        || host_id.len() > HOST_ID_BYTES_MAX
        || host_id == "."
        || host_id == ".."
        || host_id.contains('/')
        || host_id.contains('\\')
        || !host_id.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(invalid(
            "host_id must be 1..=128 printable path-safe ASCII characters",
        ));
    }
    Ok(())
}

/// Validate a provider/operator scope identifier (`1..=256` non-control UTF-8 bytes).
pub fn validate_scope(scope: &str) -> Result<()> {
    if scope.is_empty() || scope.len() > SCOPE_BYTES_MAX || scope.chars().any(char::is_control) {
        return Err(invalid("scope must be 1..=256 non-control characters"));
    }
    Ok(())
}

/// Validate a revision string (`1..=64` printable ASCII bytes).
pub fn validate_revision(revision: &str) -> Result<()> {
    if revision.is_empty()
        || revision.len() > REVISION_BYTES_MAX
        || !revision.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(invalid(
            "revision must be 1..=64 printable ASCII characters",
        ));
    }
    Ok(())
}

pub use kleya_core::remote::NodeKind;

/// Peer authorization policy for a registered capability ALPN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapabilityAuthPolicy {
    /// Only peers with an active, post-quantum-authenticated `kleya/core/1` session
    /// for a paired [`HostBinding`] may reach this capability.
    PairedControllerOnly,
    /// `kleyad` accepts/dials arbitrary peers and exports a TLS 1.3 `channel_binding`
    /// so the capability executes its own end-to-end authentication.
    CapabilityE2e,
}

/// Lifecycle state of a [`HostBinding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostBindingState {
    /// Launch recorded; awaiting initial post-quantum enrollment.
    Pending,
    /// Mutually authenticated and pinned with Ed25519 + ML-DSA-65 + pairing key.
    Paired,
    /// Permanently revoked; no further sessions accepted.
    Revoked,
}

/// Provider-neutral trust record binding a controller endpoint to a Node host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostBinding {
    /// Compute environment class.
    pub node_kind: NodeKind,
    /// Compute/enrollment plugin name (e.g. `aws`, `manual`).
    pub provider: PluginName,
    /// Provider account/region or operator scope identifier.
    pub scope: String,
    /// Provider resource ID or operator-assigned host identifier.
    pub host_id: String,
    /// Public 32-byte launch correlation nonce (64 lowercase hex).
    pub nonce: Blake3Digest,
    /// Optional delivery key identifier (required when pending with secret enrollment).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_key: Option<String>,
    /// Controller `iroh` endpoint identifier.
    pub controller: IrohEndpointId,
    /// Pinned Node `iroh` endpoint identifier (`null` while `Pending`).
    #[serde(deserialize_with = "nullable")]
    pub node_endpoint: Option<IrohEndpointId>,
    /// Lowercase 64-hex BLAKE3 digest of the Node's durable ML-DSA-65 public key.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub node_pqc: Option<Blake3Digest>,
    /// 32-byte symmetric pairing key derived from the post-quantum enrollment handshake.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pairing_key: Option<Blake3Digest>,
    /// Trust ceremony method (`secret` or `fingerprint`).
    pub enrollment: Enrollment,
    /// Current binding lifecycle state.
    pub state: HostBindingState,
    /// Controller record only: the Node answered `CoreFrame::Revoke` with `Ok`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revoke_acknowledged: bool,
}

impl HostBinding {
    /// Verify all schema invariants on this trust record.
    pub fn validate(&self) -> Result<()> {
        validate_scope(&self.scope)?;
        validate_host_id(&self.host_id)?;
        if self
            .delivery_key
            .as_ref()
            .is_some_and(|k| k.is_empty() || k.chars().any(char::is_control))
        {
            return Err(invalid(
                "host binding delivery_key must be non-empty and free of control characters",
            ));
        }
        if self.node_pqc.is_some() != self.pairing_key.is_some() {
            return Err(invalid(
                "host binding node_pqc and pairing_key must appear together",
            ));
        }
        if self.revoke_acknowledged && self.state != HostBindingState::Revoked {
            return Err(invalid(
                "only a revoked host binding can be marked as acknowledged",
            ));
        }
        match self.state {
            HostBindingState::Pending => {
                if self.node_endpoint.is_some()
                    || self.node_pqc.is_some()
                    || self.pairing_key.is_some()
                {
                    return Err(invalid(
                        "pending host binding must not pin node_endpoint, node_pqc, or pairing_key",
                    ));
                }
                if self.enrollment == Enrollment::Secret && self.delivery_key.is_none() {
                    return Err(invalid("pending secret host binding requires delivery_key"));
                }
            }
            HostBindingState::Paired | HostBindingState::Revoked => {
                if self.node_endpoint.is_none()
                    || self.node_pqc.is_none()
                    || self.pairing_key.is_none()
                {
                    return Err(invalid(
                        "paired or revoked host binding requires node_endpoint, node_pqc, and pairing_key",
                    ));
                }
            }
        }
        debug_assert_eq!(self.node_pqc.is_some(), self.pairing_key.is_some());
        Ok(())
    }
}

/// One-shot stdin JSON-RPC request from `kleyad` to `kleya-enroll-<provider>` on first boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollOpenRequest {
    /// Must be [`ENROLL_PROVIDER_PROTOCOL_V1`] (`"enroll-provider/v1"`).
    pub protocol: String,
    /// Provider delivery key identifier (e.g. KMS key ARN).
    pub delivery_key: String,
    /// Target host identifier verified against workload metadata.
    pub host_id: String,
    /// Public 32-byte launch correlation nonce.
    pub nonce: Blake3Digest,
    /// Controller endpoint identifier bound in encryption context.
    pub controller: IrohEndpointId,
    /// Node endpoint identifier bound in encryption context.
    pub node_endpoint: IrohEndpointId,
    /// Base64-encoded ciphertext envelope sealed by the controller.
    pub envelope_b64: String,
}

impl EnrollOpenRequest {
    /// Validate protocol tag and required non-empty fields.
    pub fn validate(&self) -> Result<()> {
        if self.protocol != ENROLL_PROVIDER_PROTOCOL_V1 {
            return Err(invalid(format!(
                "expected protocol '{ENROLL_PROVIDER_PROTOCOL_V1}'"
            )));
        }
        validate_host_id(&self.host_id)?;
        if self.delivery_key.is_empty()
            || self.delivery_key.chars().any(char::is_control)
            || self.envelope_b64.is_empty()
        {
            return Err(invalid("enroll-open request fields must be non-empty"));
        }
        Ok(())
    }
}

/// One-shot stdout JSON-RPC reply from `kleya-enroll-<provider>` to `kleyad`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum EnrollOpenResponse {
    /// Decrypted 32-byte secret encoded as 44-character standard base64.
    Secret {
        /// Standard base64 encoding of the 32-byte secret (zeroized on drop).
        secret_b64: String,
    },
    /// Helper refused or failed to open the envelope.
    Error {
        /// Sanitized failure reason.
        reason: String,
    },
}

impl Drop for EnrollOpenResponse {
    fn drop(&mut self) {
        if let Self::Secret { secret_b64 } = self {
            secret_b64.zeroize();
        }
    }
}

impl EnrollOpenResponse {
    /// Validate reply invariants and decode the 32-byte secret in `Zeroizing` memory when `Secret`.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Secret { secret_b64 } => {
                if secret_b64.len() != 44 {
                    return Err(invalid("enroll secret_b64 must be 44 base64 characters"));
                }
                let decoded = Zeroizing::new(
                    STANDARD
                        .decode(secret_b64)
                        .map_err(|_| invalid("enroll secret_b64 is not valid base64"))?,
                );
                if decoded.len() != 32 {
                    return Err(invalid("enroll secret_b64 must decode to 32 bytes"));
                }
                Ok(())
            }
            Self::Error { reason } => {
                if reason.is_empty() {
                    return Err(invalid("enroll error reason must be non-empty"));
                }
                Ok(())
            }
        }
    }
}

/// Descriptor registered by a Tier 1 capability daemon over `kleyad.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityDescriptor {
    /// Validated capability name (e.g. `nodes`, `spaces`).
    pub capability: CapabilityName,
    /// Instance identifier (`default` for single-instance capabilities, or `<space>`).
    pub instance: String,
    /// QUIC ALPN handled by this capability.
    pub alpn: AlpnName,
    /// Optional 32-byte opaque routing key for multi-instance ALPN multiplexing.
    #[serde(default)]
    pub route_key: Option<Blake3Digest>,
    /// Peer authorization policy enforced by `kleyad`.
    pub auth_policy: CapabilityAuthPolicy,
    /// Owner-only `0600` control socket path owned by the capability daemon.
    pub control_socket: String,
    /// Capability binary revision.
    pub revision: String,
    /// Capability bus IPC version.
    pub ipc_version: IpcVersion,
}

impl CapabilityDescriptor {
    /// Validate all fields of a capability registration descriptor.
    pub fn validate(&self) -> Result<()> {
        validate_instance_id(&self.instance)?;
        validate_revision(&self.revision)?;
        let sock_path = Path::new(&self.control_socket);
        if self.control_socket.is_empty()
            || self.control_socket.contains('\0')
            || !sock_path.is_absolute()
            || !socket_path_fits(sock_path)
        {
            return Err(invalid(
                "control_socket must be a non-empty NUL-free absolute path fitting SUN_LEN",
            ));
        }
        Ok(())
    }

    /// Validate a descriptor that describes a capability on another host.
    ///
    /// The bound on its socket path belongs to the platform of that host, so it is not checked.
    fn validate_remote(&self) -> Result<()> {
        validate_instance_id(&self.instance)?;
        validate_revision(&self.revision)?;
        if self.control_socket.is_empty() || self.control_socket.contains('\0') {
            return Err(invalid(
                "remote control_socket must be a non-empty NUL-free path",
            ));
        }
        Ok(())
    }
}

/// Single-use 32-byte random hex token claiming one bridged QUIC stream on `kleyad-streams.sock`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StreamClaimToken(String);

impl StreamClaimToken {
    /// Validate a 64-character lowercase hex stream claim token.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if raw.len() != HEX_DIGEST_BYTES
            || !raw
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid(
                "stream claim token must be 64 lowercase hexadecimal characters",
            ));
        }
        assert_eq!(raw.len(), HEX_DIGEST_BYTES);
        Ok(Self(raw))
    }

    /// Encode 32 random bytes into a [`StreamClaimToken`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let digest = Blake3Digest::from_bytes(bytes);
        Self(digest.into())
    }

    /// Decode the claim token back to 32 raw bytes.
    pub fn to_bytes(&self) -> Result<[u8; 32]> {
        Blake3Digest::new(self.0.clone())?.to_bytes()
    }

    /// Borrow the lowercase hex token string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StreamClaimToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for StreamClaimToken {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for StreamClaimToken {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<StreamClaimToken> for String {
    fn from(value: StreamClaimToken) -> Self {
        value.0
    }
}

/// Role of a local client connecting to `kleyad.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusClientKind {
    /// Interactive `kleya` CLI process.
    Cli,
    /// Long-running Tier 1 capability daemon (`kleya-noded`, `kleya-spaced`, ...).
    Capability,
}

/// Opening handshake sent first by every client connecting to `kleyad.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusHello {
    /// Requested IPC bus protocol version (`1`).
    pub ipc_version: IpcVersion,
    /// Client category (`cli` or `capability`).
    pub client_kind: BusClientKind,
    /// Client binary revision string.
    pub revision: String,
}

impl BusHello {
    /// Validate hello fields.
    pub fn validate(&self) -> Result<()> {
        validate_revision(&self.revision)?;
        Ok(())
    }
}

/// Optional controller parameters attached to a [`BusRequest::RemoteCoreRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteCoreOptions {
    /// Expected composite host fingerprint (for pending `fingerprint` enrollment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Blake3Digest>,
    /// Target `EndpointId` to dial when `binding.node_endpoint` is still `None` (manual `--endpoint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_endpoint: Option<IrohEndpointId>,
    /// Provider configuration JSON object forwarded to `kleya-node-<provider>` during `secret` sealing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_config: Option<serde_json::Value>,
    /// Local binary path to stream on a unidirectional QUIC stream for `CoreFrame::InstallCore`
    /// or `CoreFrame::InstallCapability`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_binary_path: Option<String>,
    /// Admit a paired Node of another build revision (`Park` and `InstallCore` only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_revision_mismatch: bool,
    /// Direct socket address hints (e.g. `127.0.0.1:12345`) for LAN/loopback dialing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_addrs: Vec<String>,
}

impl RemoteCoreOptions {
    /// Return `true` if no options are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fingerprint.is_none()
            && self.target_endpoint.is_none()
            && self.provider_config.is_none()
            && self.install_binary_path.is_none()
            && !self.allow_revision_mismatch
            && self.direct_addrs.is_empty()
    }

    /// Validate optional fields.
    pub fn validate(&self) -> Result<()> {
        if let Some(cfg) = &self.provider_config {
            if !cfg.is_object() {
                return Err(invalid("provider_config must be a JSON object"));
            }
        }
        if let Some(path) = &self.install_binary_path {
            if path.is_empty() || path.contains('\0') || !Path::new(path).is_absolute() {
                return Err(invalid(
                    "install_binary_path must be a non-empty NUL-free absolute path",
                ));
            }
        }
        if self.direct_addrs.iter().any(String::is_empty) {
            return Err(invalid("direct_addrs entries must be non-empty"));
        }
        Ok(())
    }
}

/// Direction of a bridged QUIC stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamDirection {
    /// Bidirectional QUIC stream.
    Bi,
    /// Unidirectional QUIC stream.
    Uni,
}

/// Requests sent from a CLI or capability daemon to `kleyad` over `kleyad.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BusRequest {
    /// Register a capability daemon and bind its ALPN (and optional `route_key`).
    RegisterCapability {
        /// Capability registration descriptor.
        descriptor: CapabilityDescriptor,
    },
    /// Unregister a previously registered capability instance.
    UnregisterCapability {
        /// Capability name.
        capability: CapabilityName,
        /// Instance identifier.
        instance: String,
    },
    /// Query all active registered capabilities.
    ListCapabilities,
    /// Query local `kleyad` identity, PQC digest, fingerprint, and revision.
    HostInfo,
    /// Dial a remote peer over a capability ALPN with optional address hints.
    DialPeer {
        /// Remote peer `EndpointId`.
        peer: IrohEndpointId,
        /// Capability ALPN to connect with.
        alpn: AlpnName,
        /// Optional opaque 32-byte routing key prefixed inside the encrypted 1-RTT stream.
        #[serde(default)]
        route_key: Option<Blake3Digest>,
        /// Optional relay URL hint to bypass pkarr lookup latency.
        #[serde(default)]
        relay_url: Option<String>,
        /// Optional direct socket address hints (e.g. `127.0.0.1:12345`).
        #[serde(default)]
        direct_addrs: Vec<String>,
    },
    /// Close an active session.
    CloseSession {
        /// Session identifier returned by `SessionOpened`.
        session_id: String,
    },
    /// Report that the capability has authenticated the peer of an incoming `capability-e2e`
    /// session, so that `kleyad` raises the receive limits of its connection.
    SessionAuthenticated {
        /// Session identifier from `SessionOpened`.
        session_id: String,
    },
    /// Open a new stream on an active session and receive a [`StreamClaimToken`].
    OpenStream {
        /// Active session identifier.
        session_id: String,
        /// Stream direction (`bi` or `uni`).
        direction: StreamDirection,
        /// Optional 1-byte application role tag for unidirectional streams.
        #[serde(default)]
        role: Option<u8>,
    },
    /// Execute a `kleya/core/1` control frame against a remote `kleyad`.
    RemoteCoreRequest {
        /// Host binding identifying the remote Node.
        binding: Box<HostBinding>,
        /// Core control frame to send over `kleya/core/1`.
        frame: CoreFrame,
        /// Optional enrollment, address-hint, and binary-stream parameters.
        #[serde(default, skip_serializing_if = "RemoteCoreOptions::is_empty")]
        options: Box<RemoteCoreOptions>,
    },
    /// Revoke a Node on this host and close every session with it, without contacting it.
    RevokeHost {
        /// Host binding identifying the Node.
        binding: Box<HostBinding>,
    },
}

/// Structured error code returned on the local capability bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BusErrorCode {
    /// Malformed request or failed validation.
    Invalid,
    /// Resource or slot currently busy.
    Busy,
    /// Peer or caller unauthorized.
    Unauthorized,
    /// Capability, session, or claim token not found.
    NotFound,
    /// A remote Node had the whole request but did not answer, and may have acted on it.
    Stale,
    /// The remote `kleyad` has another build revision, so it was not asked.
    RevisionMismatch,
    /// No connection with the remote Node was reached in time, so it has not acted.
    NoAnswer,
    /// Transport or local I/O error.
    Io,
}

/// Responses and asynchronous notifications emitted by `kleyad` over `kleyad.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BusResponse {
    /// Generic success acknowledgement.
    Ok,
    /// Active capability descriptors.
    Capabilities {
        /// Registered capability list.
        capabilities: Vec<CapabilityDescriptor>,
    },
    /// Local host identity and revision details.
    HostInfo {
        /// Local `iroh` `EndpointId`.
        endpoint_id: IrohEndpointId,
        /// BLAKE3 digest of the durable ML-DSA-65 public key.
        pqc_digest: Blake3Digest,
        /// Composite BLAKE3 host fingerprint (`kleya 2026-12-21 host fingerprint v3`).
        fingerprint: Blake3Digest,
        /// Running `kleyad` revision.
        revision: String,
        /// Relay through which this host can be reached now, if any.
        relay_url: Option<String>,
        /// Socket addresses at which this host may be reached.
        direct_addrs: Vec<String>,
    },
    /// A peer QUIC session is ready for stream creation/accepting.
    SessionOpened {
        /// Local session handle.
        session_id: String,
        /// Authenticated remote peer `EndpointId`.
        peer: IrohEndpointId,
        /// 32-byte TLS 1.3 exporter value (`EXPORTER-kleya-cap-v1`).
        channel_binding: Blake3Digest,
        /// Pinned `node_pqc` of a peer that is this host's Node, else null.
        #[serde(default)]
        verified_peer_pqc: Option<Blake3Digest>,
    },
    /// A QUIC stream is waiting to be claimed on `kleyad-streams.sock`.
    StreamReady {
        /// Owning session handle.
        session_id: String,
        /// Monotonic stream identifier within the session.
        stream_id: u64,
        /// Stream direction (`bi` or `uni`).
        direction: StreamDirection,
        /// Optional 1-byte application role tag.
        #[serde(default)]
        role: Option<u8>,
        /// Single-use 32-byte claim token valid for 10 seconds.
        claim_token: StreamClaimToken,
    },
    /// Reply from a remote `kleyad` to a [`BusRequest::RemoteCoreRequest`].
    RemoteCoreReply {
        /// Returned `CoreFrame`.
        frame: CoreFrame,
        /// Revision the Node's `kleyad` announced on that session, or `unknown`.
        node_revision: String,
        /// Updated `HostBinding` after enrollment, rekey, or revocation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<Box<HostBinding>>,
    },
    /// The Node of a [`BusRequest::RevokeHost`] is revoked on this host.
    HostRevoked {
        /// The binding as stored, in the state `revoked`.
        binding: Box<HostBinding>,
        /// Connections to the Node that the request closed.
        closed_sessions: u64,
    },
    /// The controller of this host has revoked it. Only a registered capability with the policy
    /// `paired-controller-only` gets this, and nobody answers it.
    ControllerRevoked,
    /// Error response on the bus.
    Error {
        /// Machine-readable category.
        code: BusErrorCode,
        /// Sanitized diagnostic string.
        reason: String,
    },
}

/// Mode reported in `CoreFrame::Proof` during `kleya/core/1` handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreProofMode {
    /// Initial enrollment or lost-commit recovery.
    Pending,
    /// Reconnect using persisted `pairing_key`.
    Paired,
}

/// Structured error code returned over `kleya/core/1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoreErrorCode {
    /// Invalid frame or argument.
    Invalid,
    /// Authentication or policy check failed.
    Unauthorized,
    /// Target capability or instance not found.
    NotFound,
    /// Local I/O or supervision error.
    Io,
}

/// Restart policy when installing a capability binary via `CoreFrame::InstallCapability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartMode {
    /// Atomically swap and restart the capability unit with 15-second rollback probation.
    RestartUnit,
    /// Atomically swap the binary on disk without restarting active running units.
    StageOnly,
}

/// Control frames exchanged over ALPN `kleya/core/1` between a controller `kleyad` and Node `kleyad`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum CoreFrame {
    /// Node greeting naming its host ID, launch nonce, and ephemeral boot ID.
    Hello {
        /// Host identifier.
        host_id: String,
        /// Launch correlation nonce.
        nonce: Blake3Digest,
        /// Ephemeral per-boot identifier.
        boot: String,
    },
    /// Controller ML-KEM-768 encapsulation key, optional sealed envelope, and 32-byte challenge.
    Challenge {
        /// Standard base64-encoded 1,184-byte ML-KEM-768 encapsulation key.
        kem_pub: String,
        /// Optional hex/base64-encoded sealed secret envelope (for `--enrollment secret`).
        #[serde(default)]
        envelope: Option<String>,
        /// Random 32-byte challenge.
        challenge: Blake3Digest,
    },
    /// Node ML-KEM-768 ciphertext, ML-DSA-65 public key & transcript signature, mode, and MAC tag.
    Proof {
        /// Standard base64-encoded 1,088-byte ML-KEM-768 ciphertext.
        kem_ct: String,
        /// Standard base64-encoded 1,952-byte ML-DSA-65 public key.
        pqc_pub: String,
        /// Standard base64-encoded 3,309-byte ML-DSA-65 signature over the canonical transcript.
        pqc_sig: String,
        /// Handshake mode (`pending` or `paired`).
        mode: CoreProofMode,
        /// 32-byte `blake3::keyed_hash(node_proof_key, transcript)`.
        tag: Blake3Digest,
    },
    /// Controller confirmation after persisting the binding.
    Commit {
        /// Confirmed enrollment method.
        method: Enrollment,
        /// 32-byte `blake3::keyed_hash(controller_ack_key, transcript)`.
        tag: Blake3Digest,
    },
    /// Node confirmation that the binding is persisted and session is active.
    Paired,
    /// Request list of active capabilities registered on the Node.
    ListCapabilities,
    /// Response listing active capabilities on the Node.
    Capabilities {
        /// Registered capabilities.
        capabilities: Vec<CapabilityDescriptor>,
    },
    /// Opaque control request forwarded verbatim to a capability's `0600` control socket.
    CapabilityControl {
        /// Target capability name.
        capability: CapabilityName,
        /// Target instance identifier.
        instance: String,
        /// Standard base64-encoded opaque capability request bytes.
        payload_b64: String,
    },
    /// Opaque control reply returned verbatim from a capability's `0600` control socket.
    CapabilityControlReply {
        /// Standard base64-encoded opaque capability reply bytes.
        payload_b64: String,
    },
    /// Generic success acknowledgement.
    Ok,
    /// Structured Core error.
    Error {
        /// Machine-readable error code.
        code: CoreErrorCode,
        /// Sanitized reason.
        reason: String,
    },
    /// Push a verified capability binary over a dedicated unidirectional stream.
    InstallCapability {
        /// Target capability name.
        capability: CapabilityName,
        /// Exact binary byte length (`1..=268_435_456`).
        size: u64,
        /// Expected `BLAKE3` digest of the binary.
        blake3: Blake3Digest,
        /// Expected revision reported by the binary.
        revision: String,
        /// Whether to restart the service unit or stage on disk only.
        restart_mode: RestartMode,
    },
    /// Replace the Node's `kleyad` with a binary sent over a dedicated unidirectional stream.
    InstallCore {
        /// Exact binary byte length (`1..=268_435_456`).
        size: u64,
        /// Expected `BLAKE3` digest of the binary.
        blake3: Blake3Digest,
        /// Expected output of the binary's `revision` command.
        revision: String,
    },
    /// Enable a capability instance unit.
    EnableCapability {
        /// Capability name.
        capability: CapabilityName,
        /// Instance identifier.
        instance: String,
    },
    /// Disable a capability instance unit.
    DisableCapability {
        /// Capability name.
        capability: CapabilityName,
        /// Instance identifier.
        instance: String,
    },
    /// Park the authenticated session for reuse (or probe liveness).
    Park,
    /// Confirm the session is parked and responsive.
    Parked,
    /// Permanently revoke this controller's `HostBinding`.
    Revoke,
}

impl BusRequest {
    /// Validate schema constraints on a local capability bus request.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::RegisterCapability { descriptor } => descriptor.validate(),
            Self::UnregisterCapability { instance, .. } => validate_instance_id(instance),
            Self::ListCapabilities | Self::HostInfo => Ok(()),
            Self::RevokeHost { binding } => binding.validate(),
            Self::DialPeer {
                relay_url,
                direct_addrs,
                ..
            } => validate_address_hints(relay_url.as_deref(), direct_addrs),
            Self::CloseSession { session_id }
            | Self::SessionAuthenticated { session_id }
            | Self::OpenStream { session_id, .. } => {
                if session_id.is_empty() {
                    return Err(invalid("session_id must be non-empty"));
                }
                Ok(())
            }
            Self::RemoteCoreRequest {
                binding,
                frame,
                options,
            } => {
                binding.validate()?;
                options.validate()?;
                if options.allow_revision_mismatch && !frame.admits_revision_mismatch() {
                    return Err(invalid(
                        "allow_revision_mismatch is valid only with park and install-core",
                    ));
                }
                frame.validate()
            }
        }
    }
}

fn validate_address_hints(relay_url: Option<&str>, direct_addrs: &[String]) -> Result<()> {
    if relay_url.is_some_and(str::is_empty) {
        return Err(invalid("relay_url must not be empty when present"));
    }
    if direct_addrs.iter().any(String::is_empty) {
        return Err(invalid("direct_addrs entries must be non-empty"));
    }
    Ok(())
}

impl BusResponse {
    /// Validate schema constraints on a reply of the local `kleyad`, and on the [`CoreFrame`]
    /// that a remote one wrote.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Capabilities { capabilities } => capabilities
                .iter()
                .try_for_each(CapabilityDescriptor::validate),
            Self::HostInfo {
                revision,
                relay_url,
                direct_addrs,
                ..
            } => {
                validate_address_hints(relay_url.as_deref(), direct_addrs)?;
                validate_revision(revision)
            }
            Self::SessionOpened { session_id, .. } | Self::StreamReady { session_id, .. } => {
                if session_id.is_empty() {
                    return Err(invalid("session_id must be non-empty"));
                }
                Ok(())
            }
            Self::RemoteCoreReply {
                frame,
                node_revision,
                binding,
            } => {
                frame.validate()?;
                validate_revision(node_revision)?;
                binding.as_ref().map_or(Ok(()), |b| b.validate())
            }
            Self::HostRevoked { binding, .. } => binding.validate(),
            // The code of an error says what failed, also without a reason.
            Self::Ok | Self::ControllerRevoked | Self::Error { .. } => Ok(()),
        }
    }
}

/// How the reason of `kleyad` begins if the provider on this host did not seal the secret for a
/// Node that is not paired yet. `kleya` then says what to do about it.
pub const PAIRING_NOT_PREPARED: &str = "this host could not prepare the pairing with Node";

fn validate_remote_reason(reason: &str) -> Result<()> {
    let chars = reason.chars().count();
    if chars == 0 || chars > REMOTE_REASON_CHARS_MAX || reason.chars().any(char::is_control) {
        return Err(invalid(format!(
            "core error reason must be 1..={REMOTE_REASON_CHARS_MAX} non-control characters"
        )));
    }
    Ok(())
}

fn validate_binary_size(size: u64) -> Result<()> {
    if size == 0 || size > CAPABILITY_BINARY_BYTES_MAX {
        return Err(invalid("pushed binary size out of bounds"));
    }
    Ok(())
}

impl CoreFrame {
    /// Whether the frame announces a binary that follows on its own stream.
    #[must_use]
    pub const fn carries_binary(&self) -> bool {
        matches!(
            self,
            Self::InstallCore { .. } | Self::InstallCapability { .. }
        )
    }

    /// Whether the frame only asks, so that nothing is left half done if nobody waits for the
    /// answer. For an opaque [`Self::CapabilityControl`] that is not known.
    #[must_use]
    pub const fn only_asks(&self) -> bool {
        matches!(self, Self::Park | Self::ListCapabilities)
    }

    /// Whether a controller may send the frame to a Node of another build revision.
    #[must_use]
    pub const fn admits_revision_mismatch(&self) -> bool {
        matches!(self, Self::Park | Self::InstallCore { .. })
    }

    /// Validate schema constraints on a `kleya/core/1` control frame.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Hello { host_id, boot, .. } => {
                validate_host_id(host_id)?;
                if boot.is_empty() || boot.len() > HOST_ID_BYTES_MAX {
                    return Err(invalid("hello boot identifier must be 1..=128 bytes"));
                }
                Ok(())
            }
            Self::Challenge {
                kem_pub, envelope, ..
            } => {
                if kem_pub.is_empty() || envelope.as_ref().is_some_and(String::is_empty) {
                    return Err(invalid("challenge kem_pub and envelope must be non-empty"));
                }
                Ok(())
            }
            Self::Proof {
                kem_ct,
                pqc_pub,
                pqc_sig,
                ..
            } => {
                if kem_ct.is_empty() || pqc_pub.is_empty() || pqc_sig.is_empty() {
                    return Err(invalid("proof fields must be non-empty"));
                }
                Ok(())
            }
            Self::CapabilityControl {
                instance,
                payload_b64,
                ..
            } => {
                validate_instance_id(instance)?;
                if payload_b64.is_empty() {
                    return Err(invalid("capability-control payload_b64 must be non-empty"));
                }
                Ok(())
            }
            Self::CapabilityControlReply { payload_b64 } => {
                if payload_b64.is_empty() {
                    return Err(invalid(
                        "capability-control-reply payload_b64 must be non-empty",
                    ));
                }
                Ok(())
            }
            Self::Error { reason, .. } => validate_remote_reason(reason),
            Self::Capabilities { capabilities } => capabilities
                .iter()
                .try_for_each(CapabilityDescriptor::validate_remote),
            Self::InstallCore { size, revision, .. }
            | Self::InstallCapability { size, revision, .. } => {
                validate_binary_size(*size)?;
                validate_revision(revision)
            }
            Self::EnableCapability { instance, .. } | Self::DisableCapability { instance, .. } => {
                validate_instance_id(instance)
            }
            Self::Commit { .. }
            | Self::Paired
            | Self::ListCapabilities
            | Self::Ok
            | Self::Park
            | Self::Parked
            | Self::Revoke => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex64(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    #[test]
    fn host_info_carries_address_hints_that_are_not_empty() {
        let info = |relay: Option<&str>, addrs: &[&str]| BusResponse::HostInfo {
            endpoint_id: IrohEndpointId::new(hex64('1')).unwrap(),
            pqc_digest: Blake3Digest::new(hex64('b')).unwrap(),
            fingerprint: Blake3Digest::new(hex64('c')).unwrap(),
            revision: "rev".into(),
            relay_url: relay.map(str::to_owned),
            direct_addrs: addrs.iter().map(|addr| (*addr).to_owned()).collect(),
        };
        let full = info(Some("https://relay.example/"), &["192.0.2.1:4433"]);
        for valid in [info(None, &[]), full] {
            valid.validate().unwrap();
            let json = serde_json::to_string(&valid).unwrap();
            assert_eq!(serde_json::from_str::<BusResponse>(&json).unwrap(), valid);
        }
        assert!(info(Some(""), &[]).validate().is_err());
        assert!(info(None, &["192.0.2.1:4433", ""]).validate().is_err());
    }

    #[test]
    fn host_binding_enforces_schema_invariants() {
        let controller = IrohEndpointId::new(hex64('1')).unwrap();
        let node = IrohEndpointId::new(hex64('2')).unwrap();
        let nonce = Blake3Digest::new(hex64('a')).unwrap();
        let pqc = Blake3Digest::new(hex64('b')).unwrap();
        let pk = Blake3Digest::new(hex64('c')).unwrap();

        let pending_fp = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: nonce.clone(),
            delivery_key: None,
            controller: controller.clone(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };
        assert!(pending_fp.validate().is_ok());
        let json = serde_json::to_string(&pending_fp).unwrap();
        let roundtrip: HostBinding = serde_json::from_str(&json).unwrap();
        assert_eq!(pending_fp, roundtrip);

        // Pending secret requires delivery_key
        let mut pending_secret = pending_fp.clone();
        pending_secret.enrollment = Enrollment::Secret;
        assert!(pending_secret.validate().is_err());
        pending_secret.delivery_key = Some("arn:aws:kms:eu-west-1:123456789012:key/abc".into());
        assert!(pending_secret.validate().is_ok());

        // Paired requires node_endpoint, node_pqc, pairing_key
        let mut paired = pending_fp.clone();
        paired.state = HostBindingState::Paired;
        assert!(paired.validate().is_err());
        paired.node_endpoint = Some(node.clone());
        paired.node_pqc = Some(pqc.clone());
        assert!(paired.validate().is_err()); // missing pairing_key
        paired.pairing_key = Some(pk.clone());
        assert!(paired.validate().is_ok());

        // Explicit null on optional fields must be rejected
        let explicit_null = serde_json::json!({
            "node_kind": "aws-ec2",
            "provider": "aws",
            "scope": "123456789012/eu-west-1",
            "host_id": "i-01234567",
            "nonce": hex64('a'),
            "controller": hex64('1'),
            "node_endpoint": null,
            "delivery_key": null,
            "enrollment": "fingerprint",
            "state": "pending"
        });
        assert!(serde_json::from_value::<HostBinding>(explicit_null).is_err());
    }

    /// Only a revoked record can be acknowledged, and the flag is written only when set.
    #[test]
    fn revocation_messages_and_the_acknowledged_flag() {
        let paired = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::new(hex64('a')).unwrap(),
            delivery_key: None,
            controller: IrohEndpointId::new(hex64('1')).unwrap(),
            node_endpoint: Some(IrohEndpointId::new(hex64('2')).unwrap()),
            node_pqc: Some(Blake3Digest::new(hex64('b')).unwrap()),
            pairing_key: Some(Blake3Digest::new(hex64('c')).unwrap()),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        };
        let pending = HostBinding {
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            state: HostBindingState::Pending,
            ..paired.clone()
        };
        let mut revoked = paired.clone();
        revoked.state = HostBindingState::Revoked;
        for (record, valid) in [(&pending, false), (&paired, false), (&revoked, true)] {
            let mut acknowledged = record.clone();
            acknowledged.revoke_acknowledged = true;
            assert_eq!(acknowledged.validate().is_ok(), valid, "{:?}", record.state);
            let wire = serde_json::to_value(&acknowledged).unwrap();
            assert_eq!(wire["revoke_acknowledged"], true);
            let wire = serde_json::to_value(record).unwrap();
            assert!(wire.get("revoke_acknowledged").is_none());
            assert_eq!(
                &serde_json::from_value::<HostBinding>(wire).unwrap(),
                record
            );
        }
        let request = BusRequest::RevokeHost {
            binding: Box::new(paired.clone()),
        };
        assert!(request.validate().is_ok());
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["kind"], "revoke-host");
        assert_eq!(serde_json::from_value::<BusRequest>(wire).unwrap(), request);
        let done = BusResponse::HostRevoked {
            binding: Box::new(revoked),
            closed_sessions: 2,
        };
        let wire = serde_json::to_value(&done).unwrap();
        assert_eq!(wire["kind"], "host-revoked");
        assert_eq!(wire["closed_sessions"], 2);
        assert_eq!(serde_json::from_value::<BusResponse>(wire).unwrap(), done);
        let notice = serde_json::to_string(&BusResponse::ControllerRevoked).unwrap();
        assert_eq!(notice, r#"{"kind":"controller-revoked"}"#);
    }

    #[test]
    fn session_authenticated_names_a_session() {
        let request = BusRequest::SessionAuthenticated {
            session_id: "sess-1".into(),
        };
        assert!(request.validate().is_ok());
        let wire = serde_json::json!({"kind": "session-authenticated", "session_id": "sess-1"});
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        assert_eq!(serde_json::from_value::<BusRequest>(wire).unwrap(), request);

        let unnamed = BusRequest::SessionAuthenticated {
            session_id: String::new(),
        };
        assert!(unnamed.validate().is_err());
        let extra = serde_json::json!(
            {"kind": "session-authenticated", "session_id": "sess-1", "peer": "x"}
        );
        assert!(serde_json::from_value::<BusRequest>(extra).is_err());
    }

    #[test]
    fn bus_and_core_frames_serialize_with_kebab_case_kind_tags() {
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: "0123456789ab".into(),
        };
        assert!(hello.validate().is_ok());
        let v = serde_json::to_value(&hello).unwrap();
        assert_eq!(v["ipc_version"], 1);
        assert_eq!(v["client_kind"], "capability");

        let req = BusRequest::DialPeer {
            peer: IrohEndpointId::new(hex64('3')).unwrap(),
            alpn: AlpnName::space_v1(),
            route_key: Some(Blake3Digest::new(hex64('d')).unwrap()),
            relay_url: Some("https://relay.example.com".into()),
            direct_addrs: vec!["127.0.0.1:4433".into()],
        };
        let rv = serde_json::to_value(&req).unwrap();
        assert_eq!(rv["kind"], "dial-peer");
        assert_eq!(serde_json::from_value::<BusRequest>(rv).unwrap(), req);

        let cap_ctrl = CoreFrame::CapabilityControl {
            capability: CapabilityName::new("spaces").unwrap(),
            instance: "default".into(),
            payload_b64: STANDARD.encode(b"opaque"),
        };
        let cv = serde_json::to_value(&cap_ctrl).unwrap();
        assert_eq!(cv["kind"], "capability-control");
        assert_eq!(serde_json::from_value::<CoreFrame>(cv).unwrap(), cap_ctrl);
    }

    #[test]
    fn enroll_open_request_and_response_validate() {
        let req = EnrollOpenRequest {
            protocol: ENROLL_PROVIDER_PROTOCOL_V1.into(),
            delivery_key: "arn:aws:kms:eu-west-1:012345678901:key/test".into(),
            host_id: "i-01234567".into(),
            nonce: Blake3Digest::new(hex64('a')).unwrap(),
            controller: IrohEndpointId::new(hex64('1')).unwrap(),
            node_endpoint: IrohEndpointId::new(hex64('2')).unwrap(),
            envelope_b64: STANDARD.encode(b"ciphertext"),
        };
        assert!(req.validate().is_ok());

        let ok = EnrollOpenResponse::Secret {
            secret_b64: STANDARD.encode([0x42u8; 32]),
        };
        assert!(ok.validate().is_ok());

        let bad_len = EnrollOpenResponse::Secret {
            secret_b64: STANDARD.encode([0x42u8; 16]),
        };
        assert!(bad_len.validate().is_err());

        let err = EnrollOpenResponse::Error {
            reason: "access denied".into(),
        };
        assert!(err.validate().is_ok());

        // Path traversal host_id and invalid control_socket / frame sizes rejected
        let mut bad_req = req;
        bad_req.host_id = "../escape".into();
        assert!(bad_req.validate().is_err());

        assert!(CoreFrame::Hello {
            host_id: "box-1".into(),
            nonce: Blake3Digest::new(hex64('a')).unwrap(),
            boot: String::new(),
        }
        .validate()
        .is_err());

        assert!(CoreFrame::InstallCapability {
            capability: CapabilityName::new("nodes").unwrap(),
            size: 0,
            blake3: Blake3Digest::new(hex64('b')).unwrap(),
            revision: "rev1".into(),
            restart_mode: RestartMode::RestartUnit,
        }
        .validate()
        .is_err());

        assert!(BusRequest::OpenStream {
            session_id: String::new(),
            direction: StreamDirection::Bi,
            role: None,
        }
        .validate()
        .is_err());
    }

    fn install_core(size: u64, revision: &str) -> CoreFrame {
        CoreFrame::InstallCore {
            size,
            blake3: Blake3Digest::new(hex64('b')).unwrap(),
            revision: revision.into(),
        }
    }

    #[test]
    fn install_core_bounds_size_and_revision() {
        for size in [
            1,
            CAPABILITY_BINARY_BYTES_MAX - 1,
            CAPABILITY_BINARY_BYTES_MAX,
        ] {
            assert!(install_core(size, "rev1").validate().is_ok(), "{size}");
        }
        for size in [0, CAPABILITY_BINARY_BYTES_MAX + 1] {
            assert!(install_core(size, "rev1").validate().is_err(), "{size}");
        }
        for len in [1, REVISION_BYTES_MAX - 1, REVISION_BYTES_MAX] {
            assert!(install_core(1, &"r".repeat(len)).validate().is_ok());
        }
        for len in [0, REVISION_BYTES_MAX + 1] {
            assert!(install_core(1, &"r".repeat(len)).validate().is_err());
        }
        assert_eq!(CAPABILITY_BINARY_BYTES_MAX, 268_435_456);
        assert_eq!(REVISION_BYTES_MAX, 64);

        let frame = install_core(7, "rev1");
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["kind"], "install-core");
        assert_eq!(serde_json::from_value::<CoreFrame>(wire).unwrap(), frame);
    }

    #[test]
    fn revision_mismatch_option_is_limited_to_park_and_install_core() {
        let binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::new(hex64('a')).unwrap(),
            delivery_key: None,
            controller: IrohEndpointId::new(hex64('1')).unwrap(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };
        let request = |frame, allow_revision_mismatch| BusRequest::RemoteCoreRequest {
            binding: Box::new(binding.clone()),
            frame,
            options: Box::new(RemoteCoreOptions {
                allow_revision_mismatch,
                ..RemoteCoreOptions::default()
            }),
        };
        let install_capability = CoreFrame::InstallCapability {
            capability: CapabilityName::new("nodes").unwrap(),
            size: 1,
            blake3: Blake3Digest::new(hex64('b')).unwrap(),
            revision: "rev1".into(),
            restart_mode: RestartMode::RestartUnit,
        };
        for frame in [CoreFrame::Park, install_core(1, "rev1")] {
            assert!(request(frame.clone(), true).validate().is_ok());
            assert!(request(frame, false).validate().is_ok());
        }
        for frame in [
            CoreFrame::ListCapabilities,
            install_capability,
            CoreFrame::Revoke,
        ] {
            assert!(request(frame.clone(), true).validate().is_err());
            assert!(request(frame, false).validate().is_ok());
        }

        // The option survives the wire, and its absence means a refusal of other revisions.
        let sent = request(CoreFrame::Park, true);
        let wire = serde_json::to_value(&sent).unwrap();
        assert_eq!(wire["options"]["allow_revision_mismatch"], true);
        assert_eq!(serde_json::from_value::<BusRequest>(wire).unwrap(), sent);
        assert!(!RemoteCoreOptions::default().allow_revision_mismatch);
    }

    fn core_error(reason: &str) -> CoreFrame {
        CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn only_requests_without_an_effect_only_ask() {
        assert!(CoreFrame::Park.only_asks());
        assert!(CoreFrame::ListCapabilities.only_asks());
        let control = CoreFrame::CapabilityControl {
            capability: "nodes".parse().unwrap(),
            instance: "default".into(),
            payload_b64: String::new(),
        };
        for frame in [CoreFrame::Revoke, CoreFrame::Ok, control] {
            assert!(!frame.only_asks(), "{frame:?}");
        }
    }

    #[test]
    fn a_core_reason_is_short_and_free_of_control_characters() {
        for character in ["x", "\u{1f980}"] {
            for (chars, valid) in [
                (0, false),
                (1, true),
                (199, true),
                (200, true),
                (201, false),
            ] {
                let frame = core_error(&character.repeat(chars));
                assert_eq!(frame.validate().is_ok(), valid, "{chars} of {character}");
            }
        }
        for control in [
            "\0", "\t", "\n", "\r", "\u{1b}", "\u{7f}", "\u{80}", "\u{9f}",
        ] {
            let frame = core_error(&format!("a{control}b"));
            assert!(frame.validate().is_err(), "{control:?}");
        }
        // Not a control character. It is escaped where it is printed.
        assert!(core_error("a\u{202e}b\u{2028}c").validate().is_ok());
    }

    fn descriptor(control_socket: String, revision: &str) -> CapabilityDescriptor {
        CapabilityDescriptor {
            capability: CapabilityName::new("nodes").unwrap(),
            instance: "default".into(),
            alpn: AlpnName::new("kleya/node/1").unwrap(),
            route_key: None,
            auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
            control_socket,
            revision: revision.into(),
            ipc_version: IpcVersion::V1,
        }
    }

    /// The frame of a remote `kleyad`, as the local one passes it on.
    fn passed_on(frame: CoreFrame) -> BusResponse {
        BusResponse::RemoteCoreReply {
            frame,
            node_revision: "unknown".into(),
            binding: None,
        }
    }

    fn listed_remotely(descriptor: CapabilityDescriptor) -> BusResponse {
        passed_on(CoreFrame::Capabilities {
            capabilities: vec![descriptor],
        })
    }

    #[test]
    fn a_remote_descriptor_is_not_held_to_the_local_path_length() {
        let longest_on_linux = format!("/{}", "s".repeat(106));
        assert_eq!(longest_on_linux.len(), 107);
        for (path, valid) in [
            (longest_on_linux, true),
            (format!("/{}", "s".repeat(300)), true),
            (String::new(), false),
            ("/run/a\0b".to_owned(), false),
        ] {
            let response = listed_remotely(descriptor(path, "rev1"));
            assert_eq!(response.validate().is_ok(), valid, "{response:?}");
        }
        let local = BusResponse::Capabilities {
            capabilities: vec![descriptor(format!("/{}", "s".repeat(300)), "rev1")],
        };
        assert!(local.validate().is_err());
    }

    #[test]
    fn a_bus_response_is_valid_only_with_all_its_parts() {
        let malformed = ["", "a b", "a\u{1b}[2J", &"r".repeat(REVISION_BYTES_MAX + 1)];
        for revision in malformed {
            let socket = "/run/nodes.sock".to_owned();
            assert!(listed_remotely(descriptor(socket, revision))
                .validate()
                .is_err());
            let reply = BusResponse::RemoteCoreReply {
                frame: CoreFrame::Ok,
                node_revision: revision.into(),
                binding: None,
            };
            assert!(reply.validate().is_err(), "{revision:?}");
        }
        assert!(passed_on(CoreFrame::Parked).validate().is_ok());
        assert!(passed_on(core_error("a\nb")).validate().is_err());

        let refused = |reason: &str| BusResponse::Error {
            code: BusErrorCode::Io,
            reason: reason.into(),
        };
        assert!(refused("").validate().is_ok());
        // The local `kleyad` may quote more, and in several lines.
        assert!(refused(&"a\n".repeat(200)).validate().is_ok());
    }
}

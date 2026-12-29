//! Out-of-process compute provider plugin (`node-provider/v1`) stdio JSON-RPC types.

use crate::{
    backend::{BackendName, NodeProviderInfo, UnreadBackend, BACKENDS_MAX},
    config_invalid, is_lower_hex_64, is_valid_node_name, is_valid_slug,
    setup::{validate_step_id, SetupPlan, SetupSpec, SetupStepOutcome},
    FRAME_MAX,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    limits::INSTANCE_NAME_BYTES_MAX,
    model::market::MarketKind,
    remote::{Enrollment, NodeKind},
    Result,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// Protocol version string for stdio JSON-RPC compute provider plugins.
pub const NODE_PROVIDER_PROTOCOL: &str = "node-provider/v1";

/// Maximum length of a [`ProviderNodeId`] in bytes.
pub const PROVIDER_NODE_ID_MAX: usize = 128;

/// Maximum `timeout_seconds` accepted by `wait-running` RPCs.
pub const WAIT_RUNNING_TIMEOUT_MAX_SECONDS: u32 = 3600;

/// Maximum length of the URL of a release binary in bytes.
pub const ARTIFACT_URL_BYTES_MAX: usize = 2048;

/// Maximum number of release binaries in one request.
pub const RELEASE_ARTIFACTS_MAX: usize = 16;

/// Maximum length of the name of a release binary in bytes.
pub const ARTIFACT_BINARY_BYTES_MAX: usize = 36;

const _: () = assert!(ARTIFACT_BINARY_BYTES_MAX == "kleya".len() + 31);
const _: () = assert!(RELEASE_ARTIFACTS_MAX * ARTIFACT_URL_BYTES_MAX < FRAME_MAX);

/// Largest root disk that a launch may ask any provider for, in GiB. Each provider sets its own
/// narrower range.
pub const NODE_DISK_GIB_MAX: u32 = 65_536;

/// Maximum length of the size of a Node (`instance_type`) in bytes.
pub const INSTANCE_TYPE_BYTES_MAX: usize = 64;

const _: () = assert!(PROVIDER_NODE_ID_MAX == 128);
const _: () = assert!(WAIT_RUNNING_TIMEOUT_MAX_SECONDS == 3600);

/// Provider-neutral immutable compute resource identifier
/// (for example EC2 `i-...`, Hetzner server ID, or container ID).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderNodeId(String);

impl ProviderNodeId {
    /// Construct a validated [`ProviderNodeId`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if empty, longer than
    /// [`PROVIDER_NODE_ID_MAX`] bytes, or containing control characters.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if raw.is_empty() || raw.len() > PROVIDER_NODE_ID_MAX || raw.chars().any(char::is_control) {
            return Err(config_invalid(
                "provider node id must be 1..=128 non-control bytes",
            ));
        }
        debug_assert!((1..=PROVIDER_NODE_ID_MAX).contains(&raw.len()));
        Ok(Self(raw))
    }

    /// Borrow the identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderNodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ProviderNodeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ProviderNodeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Lifecycle state reported by a compute provider plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderNodeState {
    /// Node creation is in progress.
    Pending,
    /// Node is running and reachable over the network.
    Running,
    /// Node is being stopped, and can come back.
    Stopping,
    /// Node is stopped, and can come back.
    Stopped,
    /// Node is being terminated, and never runs again.
    Terminating,
    /// Node has been permanently terminated.
    Terminated,
    /// Provider reported an unrecognized or transitional state.
    Unknown,
}

impl ProviderNodeState {
    /// Whether the Node never runs again. Its name is then free for another one.
    #[must_use]
    pub const fn has_ended(self) -> bool {
        match self {
            Self::Terminating | Self::Terminated => true,
            Self::Pending | Self::Running | Self::Stopping | Self::Stopped | Self::Unknown => false,
        }
    }
}

/// Provider-neutral summary of a compute Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderNode {
    /// Validated plugin identifier (for example `"aws"`).
    pub provider: String,
    /// Provider account/region or operator scope identifier.
    pub scope: String,
    /// Immutable compute resource identifier.
    pub node_id: ProviderNodeId,
    /// Optional human-readable Node name (`1..=63` chars).
    #[serde(default)]
    pub name: Option<String>,
    /// The backend that runs it.
    pub backend: BackendName,
    /// What it runs on.
    pub node_kind: NodeKind,
    /// Current lifecycle state.
    pub state: ProviderNodeState,
    /// `true` when tagged/owned as a Kleya-managed Node.
    pub managed: bool,
    /// Its size, in the form that the backend uses (`1..=`[`INSTANCE_TYPE_BYTES_MAX`] bytes).
    #[serde(default)]
    pub instance_type: Option<String>,
    /// The market that it was bought in, if the backend has markets.
    #[serde(default)]
    pub market: Option<MarketKind>,
    /// When it was started (RFC 3339).
    #[serde(default)]
    pub started_at: Option<String>,
    /// When the provider will end it by itself (RFC 3339).
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Whether the provider has stopped or ended it because it needed its spot capacity. It is
    /// sent only if that is so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reclaimed: bool,
    /// Optional operator-facing single-line summary (e.g. instance type / AZ).
    #[serde(default)]
    pub summary: Option<String>,
}

impl ProviderNode {
    /// Validate invariants of a [`ProviderNode`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `provider`, `scope`, `name`, the size, or a
    /// time is invalid.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_slug(&self.provider) {
            return Err(config_invalid("invalid provider plugin name"));
        }
        if self.scope.is_empty() || self.scope.contains('\0') {
            return Err(config_invalid("provider node scope must be nonempty"));
        }
        if let Some(name) = &self.name {
            if !is_node_name(name) {
                return Err(config_invalid("provider node name must be 1..=63 chars"));
            }
        }
        check_instance_type(self.instance_type.as_deref())?;
        for time in [&self.started_at, &self.expires_at].into_iter().flatten() {
            if OffsetDateTime::parse(time, &Rfc3339).is_err() {
                return Err(config_invalid("a time of a provider node must be RFC 3339"));
            }
        }
        Ok(())
    }
}

/// Whether a record of a Node, or a request for a list, can carry `name`: 1 to
/// [`INSTANCE_NAME_BYTES_MAX`] bytes without control characters. `kleya launch` takes fewer.
#[must_use]
pub fn is_node_name(name: &str) -> bool {
    (1..=INSTANCE_NAME_BYTES_MAX).contains(&name.len()) && !name.chars().any(char::is_control)
}

/// Check the size of a Node, if one is given.
fn check_instance_type(size: Option<&str>) -> Result<()> {
    let valid = |size: &str| {
        (1..=INSTANCE_TYPE_BYTES_MAX).contains(&size.len()) && !size.chars().any(char::is_control)
    };
    if size.is_none_or(valid) {
        return Ok(());
    }
    Err(config_invalid(
        "instance_type must be 1..=64 bytes without control characters",
    ))
}

/// A Linux target that release binaries for Nodes are built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactTarget {
    /// 64-bit ARM.
    #[serde(rename = "aarch64-unknown-linux-gnu")]
    Aarch64,
    /// 64-bit x86.
    #[serde(rename = "x86_64-unknown-linux-gnu")]
    X86_64,
}

impl ArtifactTarget {
    /// Every target, in the order in which a request lists them.
    pub const ALL: [Self; 2] = [Self::Aarch64, Self::X86_64];

    /// The target triple, as it ends the name of a release binary.
    #[must_use]
    pub const fn triple(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64-unknown-linux-gnu",
            Self::X86_64 => "x86_64-unknown-linux-gnu",
        }
    }
}

/// A binary of the release of `kleya` that a Node downloads on first boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseArtifact {
    /// Name of the executable (`^kleya[a-z-]{0,31}$`).
    pub binary: String,
    /// The target it is built for.
    pub target: ArtifactTarget,
    /// Where it is downloaded from (`https://`).
    pub url: String,
    /// Its SHA-256 digest, 64 lowercase hex characters.
    pub sha256: String,
}

impl ReleaseArtifact {
    /// Validate the name, the URL and the digest.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any of them is malformed.
    pub fn validate(&self) -> Result<()> {
        let named = self.binary.len() <= ARTIFACT_BINARY_BYTES_MAX
            && self
                .binary
                .strip_prefix("kleya")
                .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'));
        if !named {
            return Err(config_invalid(
                "release artifact binary must match ^kleya[a-z-]{0,31}$",
            ));
        }
        if !self.url.starts_with("https://") || self.url.len() > ARTIFACT_URL_BYTES_MAX {
            return Err(config_invalid(
                "release artifact url must be https:// and at most 2048 bytes",
            ));
        }
        if !is_lower_hex_64(&self.sha256) {
            return Err(config_invalid(
                "release artifact sha256 must be 64 lowercase hex chars",
            ));
        }
        Ok(())
    }
}

/// Validate the release binaries of one request, of which each may be named once.
pub(crate) fn validate_release_artifacts(all: &[ReleaseArtifact]) -> Result<()> {
    if all.len() > RELEASE_ARTIFACTS_MAX {
        return Err(config_invalid("release_artifacts has more than 16 items"));
    }
    for (index, artifact) in all.iter().enumerate() {
        artifact.validate()?;
        let same = |a: &ReleaseArtifact| a.binary == artifact.binary && a.target == artifact.target;
        if all[..index].iter().any(same) {
            return Err(config_invalid(
                "release_artifacts names a binary twice for one target",
            ));
        }
    }
    Ok(())
}

/// Public launch inputs passed to a compute provider plugin's `launch` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeLaunchSpec {
    /// Validated Node name (`^[a-z0-9][a-z0-9-]{0,62}$`).
    pub name: String,
    /// 64-hex launch idempotency and correlation nonce.
    pub launch_nonce: String,
    /// Controller's 64-hex `iroh::EndpointId`.
    pub controller: String,
    /// The backend to run it on: the one that the preflight has settled.
    ///
    /// `kleya` always sets it. Without it the request comes from a `kleya` from before backends,
    /// which cannot read a Node in the reply, so a plugin can refuse it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendName>,
    /// Selected trust ceremony (`secret` or `fingerprint`).
    pub enrollment: Enrollment,
    /// Public delivery key identifier (required for `secret`, absent for `fingerprint`).
    #[serde(default)]
    pub delivery_key: Option<String>,
    /// Optional provider instance-type override.
    #[serde(default)]
    pub instance_type: Option<String>,
    /// Optional capacity market override (`spot` or `on-demand`).
    #[serde(default)]
    pub market: Option<MarketKind>,
    /// Optional size of the root disk in GiB (`1..=`[`NODE_DISK_GIB_MAX`]).
    ///
    /// Left out when it is not set, so that a plugin may do without disk sizes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u32>,
    /// Enabled capabilities to install on first boot (e.g. `["nodes", "spaces"]`).
    pub enabled_capabilities: Vec<String>,
    /// Binaries of the release of `kleya` for each Linux target. Empty for a development
    /// build, which needs artifacts in `provider_config`.
    pub release_artifacts: Vec<ReleaseArtifact>,
    /// When `true`, plan and validate without provisioning cloud resources.
    pub dry_run: bool,
    /// Opaque provider-specific configuration object (from `[providers.<name>]`).
    pub provider_config: serde_json::Value,
}

impl NodeLaunchSpec {
    /// Validate public launch parameters before provider dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any field fails contract validation.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_node_name(&self.name) {
            return Err(config_invalid(
                "node name must match ^[a-z0-9][a-z0-9-]{0,62}$",
            ));
        }
        if !is_lower_hex_64(&self.launch_nonce) {
            return Err(config_invalid(
                "launch_nonce must be 64 lowercase hex chars",
            ));
        }
        if !is_lower_hex_64(&self.controller) {
            return Err(config_invalid("controller must be 64 lowercase hex chars"));
        }
        check_delivery_key(self.enrollment, self.delivery_key.as_deref())?;
        check_instance_type(self.instance_type.as_deref())?;
        if self
            .disk_gib
            .is_some_and(|gib| !(1..=NODE_DISK_GIB_MAX).contains(&gib))
        {
            return Err(config_invalid(format!(
                "disk_gib must be in 1..={NODE_DISK_GIB_MAX}"
            )));
        }
        for cap in &self.enabled_capabilities {
            if !is_valid_slug(cap) {
                return Err(config_invalid("invalid capability name in launch spec"));
            }
        }
        validate_release_artifacts(&self.release_artifacts)?;
        if !self.provider_config.is_object() {
            return Err(config_invalid("provider_config must be a JSON object"));
        }
        Ok(())
    }
}

/// A delivery key belongs to `secret` enrollment and to no other.
fn check_delivery_key(enrollment: Enrollment, key: Option<&str>) -> Result<()> {
    match (enrollment, key) {
        (Enrollment::Secret, None | Some("")) => Err(config_invalid(
            "secret enrollment requires a nonempty delivery_key",
        )),
        (Enrollment::Fingerprint, Some(_)) => Err(config_invalid(
            "fingerprint enrollment must not carry a delivery_key",
        )),
        (Enrollment::Secret, Some(_)) | (Enrollment::Fingerprint, None) => Ok(()),
    }
}

/// Line-delimited UTF-8 JSON-RPC request from `kleya` CLI to `kleya-node-<provider>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeProviderRequest {
    /// Query provider identity and its backends.
    DescribeProvider {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
    },
    /// Settle the backend and the enrollment mode of a launch, and verify what both need.
    EnrollmentPreflight {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// The backend that was asked for. The plugin uses its configured one without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<BackendName>,
        /// The mode that was asked for. The plugin uses the first one of the backend without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enrollment: Option<Enrollment>,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Launch a Node (or validate a dry-run launch plan).
    Launch {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Public launch specification.
        spec: NodeLaunchSpec,
    },
    /// Poll a Node until it reaches [`ProviderNodeState::Running`].
    WaitRunning {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Immutable provider Node identifier.
        node_id: ProviderNodeId,
        /// Maximum poll duration in seconds (`1..=3600`).
        timeout_seconds: u32,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// List Kleya-managed Nodes in the resolved scope.
    List {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Optional exact Node name filter.
        #[serde(default)]
        name: Option<String>,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Describe one Node by its immutable provider ID.
    Describe {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Immutable provider Node identifier.
        node_id: ProviderNodeId,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Recover Nodes launched with a given idempotency `launch_nonce`.
    FindByNonce {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// 64-hex launch nonce.
        launch_nonce: String,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Authoritatively terminate a Node.
    Terminate {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Immutable provider Node identifier.
        node_id: ProviderNodeId,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Seal a 32-byte enrollment secret for a specific workload identity.
    EnrollmentSeal {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// Pinned delivery key identifier (e.g. KMS key ARN).
        delivery_key: String,
        /// Target workload host ID (e.g. EC2 instance ID).
        host_id: ProviderNodeId,
        /// 64-hex launch nonce.
        nonce: String,
        /// Controller 64-hex `iroh::EndpointId`.
        controller: String,
        /// Node 64-hex `iroh::EndpointId`.
        node_endpoint: String,
        /// Standard base64 encoding of the 32-byte enrollment secret (44 chars).
        secret_b64: String,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Read what exists in the account, and plan a setup or teardown. Changes nothing.
    SetupPlan {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// What to plan.
        spec: SetupSpec,
        /// Provider configuration object.
        provider_config: serde_json::Value,
    },
    /// Carry out one step of the plan that this process returned last.
    SetupStep {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
        /// ID of the step.
        step: String,
    },
    /// Abort an in-flight `wait-running` or API poll before EOF teardown.
    Cancel {
        /// Monotonic request ID (`>= 1`).
        id: u64,
        /// Must equal [`NODE_PROVIDER_PROTOCOL`].
        protocol: String,
    },
}

impl NodeProviderRequest {
    /// Request correlation ID.
    #[must_use]
    pub const fn id(&self) -> u64 {
        match self {
            Self::DescribeProvider { id, .. }
            | Self::EnrollmentPreflight { id, .. }
            | Self::Launch { id, .. }
            | Self::WaitRunning { id, .. }
            | Self::List { id, .. }
            | Self::Describe { id, .. }
            | Self::FindByNonce { id, .. }
            | Self::Terminate { id, .. }
            | Self::EnrollmentSeal { id, .. }
            | Self::SetupPlan { id, .. }
            | Self::SetupStep { id, .. }
            | Self::Cancel { id, .. } => *id,
        }
    }

    /// Declared protocol string.
    #[must_use]
    pub fn protocol(&self) -> &str {
        match self {
            Self::DescribeProvider { protocol, .. }
            | Self::EnrollmentPreflight { protocol, .. }
            | Self::Launch { protocol, .. }
            | Self::WaitRunning { protocol, .. }
            | Self::List { protocol, .. }
            | Self::Describe { protocol, .. }
            | Self::FindByNonce { protocol, .. }
            | Self::Terminate { protocol, .. }
            | Self::EnrollmentSeal { protocol, .. }
            | Self::SetupPlan { protocol, .. }
            | Self::SetupStep { protocol, .. }
            | Self::Cancel { protocol, .. } => protocol,
        }
    }

    /// Validate common envelope and variant-specific invariants.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `id == 0`, protocol mismatches,
    /// or any payload field fails schema validation.
    pub fn validate(&self) -> Result<()> {
        if self.id() == 0 {
            return Err(config_invalid("request id must be >= 1"));
        }
        if self.protocol() != NODE_PROVIDER_PROTOCOL {
            return Err(config_invalid(format!(
                "expected protocol {NODE_PROVIDER_PROTOCOL}"
            )));
        }
        match self {
            Self::DescribeProvider { .. } | Self::Cancel { .. } => Ok(()),
            Self::EnrollmentPreflight {
                provider_config, ..
            }
            | Self::Describe {
                provider_config, ..
            }
            | Self::Terminate {
                provider_config, ..
            } => require_object(provider_config),
            Self::List {
                name,
                provider_config,
                ..
            } => {
                if let Some(n) = name {
                    if !is_node_name(n) {
                        return Err(config_invalid(
                            "list name filter must be 1..=63 non-control chars",
                        ));
                    }
                }
                require_object(provider_config)
            }
            Self::Launch { spec, .. } => spec.validate(),
            Self::SetupPlan {
                spec,
                provider_config,
                ..
            } => {
                spec.validate()?;
                require_object(provider_config)
            }
            Self::SetupStep { step, .. } => validate_step_id(step),
            Self::WaitRunning {
                timeout_seconds,
                provider_config,
                ..
            } => {
                if !(1..=WAIT_RUNNING_TIMEOUT_MAX_SECONDS).contains(timeout_seconds) {
                    return Err(config_invalid("timeout_seconds must be in 1..=3600"));
                }
                require_object(provider_config)
            }
            Self::FindByNonce {
                launch_nonce,
                provider_config,
                ..
            } => {
                if !is_lower_hex_64(launch_nonce) {
                    return Err(config_invalid(
                        "launch_nonce must be 64 lowercase hex chars",
                    ));
                }
                require_object(provider_config)
            }
            Self::EnrollmentSeal {
                delivery_key,
                nonce,
                controller,
                node_endpoint,
                secret_b64,
                provider_config,
                ..
            } => {
                if delivery_key.is_empty() {
                    return Err(config_invalid("delivery_key must be nonempty"));
                }
                if !is_lower_hex_64(nonce)
                    || !is_lower_hex_64(controller)
                    || !is_lower_hex_64(node_endpoint)
                {
                    return Err(config_invalid(
                        "nonce, controller, and node_endpoint must be 64 lowercase hex chars",
                    ));
                }
                if secret_b64.len() != 44 || !B64.decode(secret_b64).is_ok_and(|b| b.len() == 32) {
                    return Err(config_invalid(
                        "secret_b64 must be a 44-character standard base64 32-byte secret",
                    ));
                }
                require_object(provider_config)
            }
        }
    }
}

fn require_object(value: &serde_json::Value) -> Result<()> {
    if value.is_object() {
        Ok(())
    } else {
        Err(config_invalid("provider_config must be a JSON object"))
    }
}

/// Structured error category returned by compute provider plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderErrorCode {
    /// Invalid configuration or request parameters.
    ConfigInvalid,
    /// Target resource does not exist.
    NotFound,
    /// Wait budget expired.
    Timeout,
    /// Resource is not managed by Kleya.
    Unmanaged,
    /// Upstream cloud provider error.
    Provider,
    /// The provider has no room for this request now. Nothing was started.
    Capacity,
    /// A limit of the account is reached. Nothing was started.
    Quota,
    /// Operation cancelled by caller or signal.
    Cancelled,
    /// A setup step no longer matches the plan that was shown. It changed nothing.
    Conflict,
}

/// Line-delimited UTF-8 JSON-RPC response from `kleya-node-<provider>` to `kleya` CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeProviderResponse {
    /// Generic acknowledgement (`terminate`, `cancel`).
    Ok {
        /// Matching request ID.
        id: u64,
    },
    /// Reply to `describe-provider`.
    ProviderInfo {
        /// Matching request ID.
        id: u64,
        /// Provider metadata.
        info: NodeProviderInfo,
    },
    /// Reply to `enrollment-preflight`.
    Preflight {
        /// Matching request ID.
        id: u64,
        /// Verified account/region scope string.
        scope: String,
        /// The backend that the launch will use.
        backend: BackendName,
        /// The enrollment mode that the launch will use.
        enrollment: Enrollment,
        /// Pinned delivery key identifier, for `secret` and for nothing else.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_key: Option<String>,
    },
    /// Reply to `launch` (either `dry_run_summary` or live `node`).
    Launched {
        /// Matching request ID.
        id: u64,
        /// Non-null human-readable plan summary when `dry_run == true`.
        dry_run_summary: Option<String>,
        /// Created Node when `dry_run == false`.
        #[serde(default)]
        node: Option<ProviderNode>,
    },
    /// Reply to `describe` or `wait-running`.
    Node {
        /// Matching request ID.
        id: u64,
        /// Single Node record.
        node: ProviderNode,
    },
    /// Reply to `list` or `find-by-nonce`.
    Nodes {
        /// Matching request ID.
        id: u64,
        /// Matching Node records.
        nodes: Vec<ProviderNode>,
        /// Backends whose Nodes are missing here, because access to them was denied.
        unread: Vec<UnreadBackend>,
    },
    /// Reply to `enrollment-seal`.
    Sealed {
        /// Matching request ID.
        id: u64,
        /// Base64-encoded ciphertext envelope.
        envelope_b64: String,
    },
    /// Reply to `setup-plan`.
    SetupPlan {
        /// Matching request ID.
        id: u64,
        /// The plan.
        plan: SetupPlan,
    },
    /// Reply to `setup-step`.
    SetupStep {
        /// Matching request ID.
        id: u64,
        /// What became of the step.
        outcome: SetupStepOutcome,
    },
    /// Structured error response.
    Error {
        /// Matching request ID (or `0` when the request ID could not be parsed).
        id: u64,
        /// Stable error category.
        code: ProviderErrorCode,
        /// Operator-facing diagnostic message.
        message: String,
        /// Only with `not-found` for `describe`: the verified scope in which no machine has the
        /// ID. `kleya` may then remove the record of the Node with its key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
}

impl NodeProviderResponse {
    /// Response correlation ID.
    #[must_use]
    pub const fn id(&self) -> u64 {
        match self {
            Self::Ok { id }
            | Self::ProviderInfo { id, .. }
            | Self::Preflight { id, .. }
            | Self::Launched { id, .. }
            | Self::Node { id, .. }
            | Self::Nodes { id, .. }
            | Self::Sealed { id, .. }
            | Self::SetupPlan { id, .. }
            | Self::SetupStep { id, .. }
            | Self::Error { id, .. } => *id,
        }
    }

    /// Validate response shape invariants.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if nested structures fail validation.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Ok { .. } => Ok(()),
            Self::ProviderInfo { info, .. } => info.validate(),
            Self::Preflight {
                scope,
                enrollment,
                delivery_key,
                ..
            } => {
                if scope.is_empty() {
                    return Err(config_invalid("preflight scope must be nonempty"));
                }
                check_delivery_key(*enrollment, delivery_key.as_deref())
            }
            Self::Launched {
                dry_run_summary,
                node,
                ..
            } => {
                if dry_run_summary.is_some() == node.is_some() {
                    return Err(config_invalid(
                        "launched response must set exactly one of dry_run_summary or node",
                    ));
                }
                if dry_run_summary.as_deref().is_some_and(str::is_empty) {
                    return Err(config_invalid("dry_run_summary must be nonempty when set"));
                }
                if let Some(node) = node {
                    node.validate()?;
                }
                Ok(())
            }
            Self::Node { node, .. } => node.validate(),
            Self::Nodes { nodes, unread, .. } => {
                if unread.len() > BACKENDS_MAX {
                    return Err(config_invalid("unread names more than 8 backends"));
                }
                for backend in unread {
                    backend.validate()?;
                }
                for node in nodes {
                    node.validate()?;
                }
                Ok(())
            }
            Self::Sealed { envelope_b64, .. } => {
                if envelope_b64.is_empty() {
                    return Err(config_invalid("sealed envelope_b64 must be nonempty"));
                }
                Ok(())
            }
            Self::SetupPlan { plan, .. } => plan.validate(),
            Self::SetupStep { outcome, .. } => outcome.validate_reply(),
            Self::Error { message, scope, .. } => {
                if message.is_empty() {
                    return Err(config_invalid("error message must be nonempty"));
                }
                if scope.as_deref().is_some_and(str::is_empty) {
                    return Err(config_invalid("error scope must be nonempty when set"));
                }
                Ok(())
            }
        }
    }
}

/// Encode a `node-provider/v1` JSON-RPC message as one UTF-8 line (`<= FRAME_MAX`, no trailing newline).
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if serialization fails, contains newlines,
/// or exceeds [`FRAME_MAX`].
pub fn encode_rpc_line<T: Serialize>(value: &T) -> Result<String> {
    let line =
        serde_json::to_string(value).map_err(|_| config_invalid("failed to serialize rpc line"))?;
    if line.len() > FRAME_MAX {
        return Err(config_invalid("rpc line exceeds FRAME_MAX"));
    }
    if line.contains('\n') || line.contains('\r') {
        return Err(config_invalid("rpc line must not contain line breaks"));
    }
    debug_assert!(line.len() <= FRAME_MAX);
    Ok(line)
}

/// Decode one line-delimited UTF-8 `node-provider/v1` JSON-RPC message (`<= FRAME_MAX`).
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if `line` is empty, exceeds [`FRAME_MAX`],
/// or fails JSON deserialization.
pub fn decode_rpc_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(config_invalid("empty rpc line"));
    }
    if trimmed.len() > FRAME_MAX {
        return Err(config_invalid("rpc line exceeds FRAME_MAX"));
    }
    serde_json::from_str(trimmed)
        .map_err(|e| config_invalid(format!("invalid rpc JSON at column {}: {}", e.column(), e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_node_name_has_bounds_and_no_control_characters() {
        for (length, valid) in [
            (0, false),
            (1, true),
            (INSTANCE_NAME_BYTES_MAX - 1, true),
            (INSTANCE_NAME_BYTES_MAX, true),
            (INSTANCE_NAME_BYTES_MAX + 1, false),
        ] {
            assert_eq!(is_node_name(&"n".repeat(length)), valid, "{length}");
        }
        assert!(is_node_name("My Box, 2*"));
        assert!(!is_node_name("dev\nbox"));
    }

    #[test]
    fn only_a_state_from_which_no_node_returns_is_an_end() {
        use ProviderNodeState as State;
        for (state, name, ended) in [
            (State::Pending, "pending", false),
            (State::Running, "running", false),
            (State::Stopping, "stopping", false),
            (State::Stopped, "stopped", false),
            (State::Terminating, "terminating", true),
            (State::Terminated, "terminated", true),
            (State::Unknown, "unknown", false),
        ] {
            assert_eq!(state.has_ended(), ended, "{name}");
            assert_eq!(serde_json::to_value(state).unwrap(), name);
            let read: ProviderNodeState = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(read, state);
        }
    }

    #[test]
    fn provider_node_id_bounds() {
        assert!(ProviderNodeId::new("").is_err());
        assert!(ProviderNodeId::new("bad\nid").is_err());
        assert!(ProviderNodeId::new("a".repeat(PROVIDER_NODE_ID_MAX)).is_ok());
        assert!(ProviderNodeId::new("a".repeat(PROVIDER_NODE_ID_MAX + 1)).is_err());
    }

    #[test]
    fn provider_requests_roundtrip_and_validate() {
        let hex64 = "a".repeat(64);
        let secret_b64 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert_eq!(secret_b64.len(), 44);

        let requests = vec![
            NodeProviderRequest::DescribeProvider {
                id: 1,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
            },
            NodeProviderRequest::EnrollmentPreflight {
                id: 2,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                backend: Some(BackendName::new("ec2").unwrap()),
                enrollment: Some(Enrollment::Secret),
                provider_config: json!({"region": "eu-west-1"}),
            },
            NodeProviderRequest::Launch {
                id: 3,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                spec: NodeLaunchSpec {
                    name: "devbox-1".into(),
                    launch_nonce: hex64.clone(),
                    controller: hex64.clone(),
                    backend: Some(BackendName::new("ec2").unwrap()),
                    enrollment: Enrollment::Fingerprint,
                    delivery_key: None,
                    instance_type: Some("m8g.xlarge".into()),
                    market: Some(MarketKind::Spot),
                    disk_gib: Some(200),
                    enabled_capabilities: vec!["nodes".into(), "spaces".into()],
                    release_artifacts: Vec::new(),
                    dry_run: true,
                    provider_config: json!({"region": "eu-west-1"}),
                },
            },
            NodeProviderRequest::WaitRunning {
                id: 4,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                timeout_seconds: 600,
                provider_config: json!({}),
            },
            NodeProviderRequest::List {
                id: 5,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                name: Some("devbox-1".into()),
                provider_config: json!({}),
            },
            NodeProviderRequest::Describe {
                id: 6,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                provider_config: json!({}),
            },
            NodeProviderRequest::FindByNonce {
                id: 7,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                launch_nonce: hex64.clone(),
                provider_config: json!({}),
            },
            NodeProviderRequest::Terminate {
                id: 8,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                provider_config: json!({}),
            },
            NodeProviderRequest::EnrollmentSeal {
                id: 9,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                delivery_key: "arn:aws:kms:eu-west-1:123456789012:key/abc".into(),
                host_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                nonce: hex64.clone(),
                controller: hex64.clone(),
                node_endpoint: hex64,
                secret_b64: secret_b64.into(),
                provider_config: json!({}),
            },
            NodeProviderRequest::Cancel {
                id: 10,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
            },
        ];

        for req in requests {
            req.validate().unwrap();
            let line = encode_rpc_line(&req).unwrap();
            let decoded: NodeProviderRequest = decode_rpc_line(&line).unwrap();
            assert_eq!(decoded, req);
        }
    }

    fn artifact() -> ReleaseArtifact {
        ReleaseArtifact {
            binary: "kleya-noded".into(),
            target: ArtifactTarget::Aarch64,
            url: "https://dl.kleya.dev/x".into(),
            sha256: "0123456789abcdef".repeat(4),
        }
    }

    #[test]
    fn a_release_artifact_has_a_name_a_url_and_a_digest_within_bounds() {
        let accepts = |change: &dyn Fn(&mut ReleaseArtifact)| {
            let mut changed = artifact();
            change(&mut changed);
            changed.validate().is_ok()
        };
        assert!(accepts(&|_| ()));
        for (length, valid) in [(35, true), (36, true), (37, false)] {
            let binary = format!("{:d<length$}", "kleya");
            assert_eq!(
                accepts(&|a| a.binary.clone_from(&binary)),
                valid,
                "{length}"
            );
        }
        for binary in [
            "", "kley", "noded", "kleya_x", "kleya1", "kleyaX", "kleya x",
        ] {
            assert!(!accepts(&|a| a.binary = binary.into()), "{binary}");
        }
        for (length, valid) in [(2047, true), (2048, true), (2049, false)] {
            let url = format!("{:x<length$}", "https://");
            assert_eq!(accepts(&|a| a.url.clone_from(&url)), valid, "{length}");
        }
        for url in ["", "http://host/x", "s3://bucket/x", "HTTPS://host/x"] {
            assert!(!accepts(&|a| a.url = url.into()), "{url}");
        }
        for digest in [
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            assert!(!accepts(&|a| a.sha256.clone_from(&digest)), "{digest}");
        }
    }

    #[test]
    fn a_launch_names_at_most_sixteen_release_artifacts_and_each_once() {
        let numbered = |count: usize| -> Vec<_> {
            let named = |n| ReleaseArtifact {
                binary: format!("kleya{}", "x".repeat(n)),
                ..artifact()
            };
            (0..count).map(named).collect()
        };
        for (count, valid) in [(0, true), (15, true), (16, true), (17, false)] {
            let checked = validate_release_artifacts(&numbered(count));
            assert_eq!(checked.is_ok(), valid, "{count}");
        }
        let mut twice = vec![artifact(), artifact()];
        assert!(validate_release_artifacts(&twice).is_err());
        twice[1].target = ArtifactTarget::X86_64;
        assert!(validate_release_artifacts(&twice).is_ok());
        twice[1].sha256.clear();
        assert!(validate_release_artifacts(&twice).is_err());

        let mut spec = launch_spec(None);
        spec.validate().unwrap();
        spec.release_artifacts = twice;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn a_release_artifact_is_named_after_its_target_on_the_wire() {
        for target in ArtifactTarget::ALL {
            assert_eq!(serde_json::to_value(target).unwrap(), target.triple());
        }
        let mut sent = serde_json::to_value(artifact()).unwrap();
        assert!(serde_json::from_value::<ReleaseArtifact>(sent.clone()).is_ok());
        sent["target"] = "aarch64-apple-darwin".into();
        assert!(serde_json::from_value::<ReleaseArtifact>(sent).is_err());
        // A plugin of another version is told so, and does not start a Node without binaries.
        let spec = json!({
            "name": "n", "launch_nonce": "a".repeat(64), "controller": "a".repeat(64),
            "enrollment": "fingerprint", "enabled_capabilities": [], "dry_run": true,
            "provider_config": {},
        });
        let refused = serde_json::from_value::<NodeLaunchSpec>(spec).unwrap_err();
        assert!(
            refused.to_string().contains("release_artifacts"),
            "{refused}"
        );
    }

    fn launch_spec(disk_gib: Option<u32>) -> NodeLaunchSpec {
        NodeLaunchSpec {
            name: "devbox".into(),
            launch_nonce: "a".repeat(64),
            controller: "b".repeat(64),
            backend: None,
            enrollment: Enrollment::Fingerprint,
            delivery_key: None,
            instance_type: None,
            market: None,
            disk_gib,
            enabled_capabilities: vec!["nodes".into()],
            release_artifacts: vec![artifact()],
            dry_run: false,
            provider_config: json!({}),
        }
    }

    #[test]
    fn disk_size_of_a_launch_is_bounded() {
        for gib in [1, 2, NODE_DISK_GIB_MAX - 1, NODE_DISK_GIB_MAX] {
            launch_spec(Some(gib)).validate().unwrap();
        }
        for gib in [0, NODE_DISK_GIB_MAX + 1] {
            assert!(launch_spec(Some(gib)).validate().is_err(), "{gib}");
        }
    }

    #[test]
    fn an_unset_disk_size_is_not_sent() {
        let line = encode_rpc_line(&launch_spec(None)).unwrap();
        assert!(!line.contains("disk_gib"), "{line}");
        assert_eq!(
            decode_rpc_line::<NodeLaunchSpec>(&line).unwrap().disk_gib,
            None
        );
        let line = encode_rpc_line(&launch_spec(Some(8))).unwrap();
        assert!(line.contains(r#""disk_gib":8"#), "{line}");
    }

    #[test]
    fn capacity_and_quota_have_wire_names() {
        for (code, name) in [
            (ProviderErrorCode::Capacity, r#""capacity""#),
            (ProviderErrorCode::Quota, r#""quota""#),
        ] {
            assert_eq!(serde_json::to_string(&code).unwrap(), name);
            assert_eq!(
                serde_json::from_str::<ProviderErrorCode>(name).unwrap(),
                code
            );
        }
    }

    fn node() -> ProviderNode {
        ProviderNode {
            provider: "aws".into(),
            scope: "123456789012/eu-west-1".into(),
            node_id: ProviderNodeId::new("i-01234567").unwrap(),
            name: Some("devbox".into()),
            backend: BackendName::new("ec2").unwrap(),
            node_kind: NodeKind::AwsEc2,
            state: ProviderNodeState::Running,
            managed: true,
            instance_type: Some("m8g.xlarge".into()),
            market: Some(MarketKind::Spot),
            started_at: Some("2026-12-27T08:00:00Z".into()),
            expires_at: None,
            reclaimed: false,
            summary: Some("m8g.xlarge".into()),
        }
    }

    #[test]
    fn the_size_of_a_node_is_bounded_in_a_launch_and_in_a_reply() {
        for (length, valid) in [(0, false), (1, true), (63, true), (64, true), (65, false)] {
            let size = Some("a".repeat(length));
            let (mut spec, mut node) = (launch_spec(None), node());
            spec.instance_type.clone_from(&size);
            node.instance_type = size;
            assert_eq!(spec.validate().is_ok(), valid, "{length}");
            assert_eq!(node.validate().is_ok(), valid, "{length}");
        }
        let mut node = node();
        node.instance_type = Some("a\u{1b}[2J".into());
        assert!(node.validate().is_err());
    }

    #[test]
    fn the_times_of_a_node_are_rfc_3339() {
        for (time, valid) in [
            ("2026-12-27T08:00:00Z", true),
            ("2026-12-27T08:00:00.123+01:00", true),
            ("2026-12-27", false),
            ("2026-13-27T08:00:00Z", false),
            ("soon", false),
            ("", false),
        ] {
            let (mut started, mut expires) = (node(), node());
            started.started_at = Some(time.into());
            expires.expires_at = Some(time.into());
            assert_eq!(started.validate().is_ok(), valid, "{time}");
            assert_eq!(expires.validate().is_ok(), valid, "{time}");
        }
    }

    #[test]
    fn a_node_without_backend_or_kind_is_not_read() {
        let sent = serde_json::to_value(node()).unwrap();
        assert_eq!(sent["node_kind"], "aws-ec2");
        for field in ["backend", "node_kind"] {
            let mut old = sent.clone();
            old.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<ProviderNode>(old).is_err());
        }
        // What a backend does not know may be missing.
        let mut plain = sent;
        for field in ["instance_type", "market", "started_at", "expires_at"] {
            plain.as_object_mut().unwrap().remove(field);
        }
        assert!(plain.get("reclaimed").is_none(), "only sent if it is so");
        let mut plain: ProviderNode = serde_json::from_value(plain).unwrap();
        plain.validate().unwrap();
        assert!(!plain.reclaimed);
        plain.reclaimed = true;
        assert_eq!(serde_json::to_value(plain).unwrap()["reclaimed"], true);
    }

    #[test]
    fn an_unset_backend_is_not_sent() {
        let mut spec = launch_spec(None);
        assert!(!encode_rpc_line(&spec).unwrap().contains("backend"));
        spec.backend = Some(BackendName::new("ec2").unwrap());
        let line = encode_rpc_line(&spec).unwrap();
        assert!(line.contains(r#""backend":"ec2""#), "{line}");
        let preflight = NodeProviderRequest::EnrollmentPreflight {
            id: 1,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            backend: None,
            enrollment: None,
            provider_config: json!({}),
        };
        let line = encode_rpc_line(&preflight).unwrap();
        assert!(!line.contains("backend") && !line.contains("\"enrollment\""));
        assert_eq!(
            decode_rpc_line::<NodeProviderRequest>(&line).unwrap(),
            preflight
        );
    }

    #[test]
    fn a_preflight_has_a_delivery_key_for_a_secret_only() {
        use Enrollment::{Fingerprint, Secret};
        for (enrollment, key, valid) in [
            (Secret, Some("key"), true),
            (Secret, Some(""), false),
            (Secret, None, false),
            (Fingerprint, None, true),
            (Fingerprint, Some("key"), false),
        ] {
            let mut spec = launch_spec(None);
            spec.enrollment = enrollment;
            spec.delivery_key = key.map(str::to_owned);
            assert_eq!(spec.validate().is_ok(), valid, "{enrollment:?} {key:?}");
            let reply = NodeProviderResponse::Preflight {
                id: 1,
                scope: "lab".into(),
                backend: BackendName::new("ec2").unwrap(),
                enrollment,
                delivery_key: spec.delivery_key,
            };
            assert_eq!(reply.validate().is_ok(), valid, "{enrollment:?} {key:?}");
        }
    }

    #[test]
    fn a_list_names_the_backends_that_it_could_not_read() {
        let unread = |count: usize| NodeProviderResponse::Nodes {
            id: 1,
            nodes: vec![node()],
            unread: (0..count)
                .map(|n| UnreadBackend {
                    backend: BackendName::new(format!("b{n}")).unwrap(),
                    reason: "denied".into(),
                })
                .collect(),
        };
        for (count, valid) in [(0, true), (7, true), (8, true), (9, false)] {
            assert_eq!(unread(count).validate().is_ok(), valid, "{count}");
        }
        let without = r#"{"kind":"nodes","id":1,"nodes":[]}"#;
        assert!(decode_rpc_line::<NodeProviderResponse>(without).is_err());
    }

    #[test]
    fn provider_responses_match_schema() {
        let node = node();
        let launched = NodeProviderResponse::Launched {
            id: 3,
            dry_run_summary: None,
            node: Some(node),
        };
        launched.validate().unwrap();
        let line = encode_rpc_line(&launched).unwrap();
        // Schema requires `dry_run_summary` key even when null.
        assert!(line.contains(r#""dry_run_summary":null"#));
        let decoded: NodeProviderResponse = decode_rpc_line(&line).unwrap();
        assert_eq!(decoded, launched);
    }

    #[test]
    fn an_error_names_a_scope_only_if_it_has_one() {
        let error = |scope: Option<&str>| NodeProviderResponse::Error {
            id: 2,
            code: ProviderErrorCode::NotFound,
            message: "none".into(),
            scope: scope.map(str::to_owned),
        };
        // A `kleya` from before this field reads every other error.
        let line = encode_rpc_line(&error(None)).unwrap();
        assert!(!line.contains("scope"), "{line}");
        for sent in [error(None), error(Some("123456789012/eu-west-1"))] {
            sent.validate().unwrap();
            let line = encode_rpc_line(&sent).unwrap();
            let read: NodeProviderResponse = decode_rpc_line(&line).unwrap();
            assert_eq!(read, sent);
        }
        assert!(error(Some("")).validate().is_err());
    }

    #[test]
    fn rpc_line_rejects_oversized_payload() {
        let huge = "a".repeat(FRAME_MAX + 1);
        assert!(decode_rpc_line::<NodeProviderRequest>(&huge).is_err());
    }
}

//! Shared, provider-independent Nodes domain types, `kleya/node/1` wire
//! protocol frames, replay protection, and `node-provider/v1` stdio JSON-RPC
//! schemas.
//!
//! This crate depends only on `kleya-core` and links zero `iroh`, cloud SDK,
//! or OS-mount dependencies.

#![allow(clippy::module_name_repetitions)]

pub mod backend;
pub mod control;
pub mod document;
pub mod health;
pub mod library;
pub mod provider;
pub mod replay;
pub mod setup;
pub mod shortage;
pub mod task;
pub mod wire;

pub use backend::{
    BackendName, NodeBackendInfo, NodeProviderInfo, SpacesSupport, UnreadBackend, BACKENDS_MAX,
};
pub use control::{NodeControlReply, NodeControlRequest, RunCredentialsId, HEALTH_OK};
pub use document::{
    relative, validate_argv, AdapterResult, Environment, RemoteArgv, RemoteJob, RemoteMachine,
    TerminalAdapter,
};
pub use kleya_core::remote::NodeKind;
pub use provider::{
    decode_rpc_line, encode_rpc_line, is_node_name, ArtifactTarget, NodeLaunchSpec,
    NodeProviderRequest, NodeProviderResponse, ProviderErrorCode, ProviderNode, ProviderNodeId,
    ProviderNodeState, ReleaseArtifact, ARTIFACT_URL_BYTES_MAX, INSTANCE_TYPE_BYTES_MAX,
    NODE_DISK_GIB_MAX, NODE_PROVIDER_PROTOCOL, RELEASE_ARTIFACTS_MAX,
};
pub use replay::{OpReplayRing, OP_RING_CAPACITY};
pub use setup::{
    SetupAction, SetupDirection, SetupPlan, SetupSpec, SetupStep, SetupStepOutcome, SetupStepState,
    SpaceAccess, SETUP_DETAIL_CHARS_MAX, SETUP_NEXT_MAX,
};
pub use shortage::{MemoryShortage, ShortageScope};
pub use task::{TaskId, TaskNote, TaskOutput, TaskState, TaskStatus, TaskUntil, NO_SUCH_TASK};
pub use wire::{
    NodeDaemonConfig, NodeFrame, NodeReadinessProbe, NodeRequest, Payload, StreamRole, Sum,
    TerminalSize, NODE_ALPN, STREAM_ROLE_FETCH, STREAM_ROLE_INPUT, STREAM_ROLE_JOB,
    STREAM_ROLE_MACHINE, STREAM_ROLE_OUTPUT, STREAM_ROLE_SCRIPT, STREAM_ROLE_STDERR,
    STREAM_ROLE_STORE,
};

/// Maximum machine config, adapter config, or job script size in bytes (`1 MiB`).
pub const FILE_MAX: usize = kleya_core::remote::FILE_MAX;
/// Maximum job document, control frame, or stdio JSON-RPC line size in bytes (`64 KiB`).
pub const FRAME_MAX: usize = kleya_core::remote::FRAME_MAX;

const _: () = assert!(FRAME_MAX > 0);
const _: () = assert!(FRAME_MAX <= FILE_MAX);
const _: () = assert!(OP_RING_CAPACITY == 4096);
const _: () = assert!(kleya_core::limits::TASK_INPUT_BYTES_MAX == FILE_MAX);

/// Compute the 64-character lowercase hexadecimal BLAKE3 digest of `data`.
#[must_use]
pub fn blake3_hex(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

/// Return `true` when `value` is a 64-character lowercase hexadecimal digest.
#[must_use]
pub fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Return `true` when `value` matches `^[a-z][a-z0-9-]{0,31}$`.
#[must_use]
pub fn is_valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Return `true` when `value` matches `^[a-z0-9][a-z0-9-]{0,62}$`.
#[must_use]
pub fn is_valid_node_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=63).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub(crate) fn config_invalid(reason: impl Into<String>) -> kleya_core::Error {
    kleya_core::Error::ConfigInvalid {
        reason: reason.into(),
    }
}

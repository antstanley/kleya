//! Typed error enum and exit-code mapping for `kleya-space`.

use serde::{Deserialize, Serialize};

/// Boxed error cause retained across adapter boundaries.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Result alias defaulting to [`SpaceError`].
pub type Result<T, E = SpaceError> = std::result::Result<T, E>;

/// Process exit categories shared with Kleya plus Space-specific `LeaseFenced` (`75`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum SpaceExitCode {
    /// Operation completed successfully.
    Success = 0,
    /// Input or payload exceeded a configured bound.
    PayloadTooLarge = 1,
    /// Invalid configuration, argument, identifier, or expired grant.
    ConfigInvalid = 2,
    /// Required Space, workspace, or object was not found.
    NotFound = 3,
    /// Handle matched multiple resources.
    AmbiguousHandle = 4,
    /// Key store, cryptographic key, or signature verification error.
    KeyOrSignature = 7,
    /// Interactive user confirmation declined.
    UserAborted = 10,
    /// S3 or external storage adapter failure.
    Adapter = 70,
    /// Local I/O, NFS mount, or wire protocol failure.
    Io = 74,
    /// Active workspace lease was superseded or exceeded strict offline grace.
    LeaseFenced = 75,
    /// Interrupted by `SIGINT`.
    Cancelled = 130,
}

impl SpaceExitCode {
    /// Return the raw POSIX exit status integer.
    #[must_use]
    pub const fn code(self) -> i32 {
        self as i32
    }
}

/// Domain and storage error enumeration for `space-core` and its adapters.
#[derive(Debug, thiserror::Error)]
pub enum SpaceError {
    /// A validated identifier failed syntax or length rules.
    #[error("invalid {kind}: {reason}")]
    InvalidIdentifier {
        /// Identifier type name.
        kind: &'static str,
        /// Human-readable validation failure reason.
        reason: String,
    },

    /// A domain invariant or configuration constraint failed validation.
    #[error("validation failed: {reason}")]
    Validation {
        /// Human-readable validation failure reason.
        reason: String,
    },

    /// A payload exceeded its hard upper bound.
    #[error("{kind} exceeds limit: {bytes} > {max}")]
    PayloadTooLarge {
        /// Payload category.
        kind: &'static str,
        /// Observed size in bytes.
        bytes: usize,
        /// Hard maximum in bytes.
        max: usize,
    },

    /// Cryptographic primitive or key material error.
    #[error("cryptography error: {reason}")]
    Crypto {
        /// Non-secret failure description.
        reason: String,
    },

    /// Hybrid post-quantum/classical signature verification failed.
    #[error("signature verification failed: {reason}")]
    SignatureInvalid {
        /// Reason the signature was rejected.
        reason: String,
    },

    /// Capability grant authorization failed (role, workspace, or key mismatch).
    #[error("unauthorized: {reason}")]
    Unauthorized {
        /// Reason authorization was rejected.
        reason: String,
    },

    /// Capability grant or certificate has expired.
    #[error("grant expired at {expires_at} (now={now})")]
    GrantExpired {
        /// Unix expiry timestamp.
        expires_at: u64,
        /// Current Unix timestamp.
        now: u64,
    },

    /// Active workspace lease was fenced by a higher epoch or strict offline grace.
    #[error(
        "workspace '{workspace}' lease fenced (local epoch {local_epoch}, remote epoch {remote_epoch})"
    )]
    LeaseFenced {
        /// Workspace handle.
        workspace: String,
        /// Local fenced epoch.
        local_epoch: u64,
        /// Winning remote epoch (or local epoch on strict timeout).
        remote_epoch: u64,
    },

    /// S3 conditional write failed (`412 Precondition Failed`).
    #[error("precondition failed for object '{key}'")]
    PreconditionFailed {
        /// Object key.
        key: String,
    },

    /// Object already exists (`If-None-Match: *` rejected).
    #[error("object already exists: '{key}'")]
    AlreadyExists {
        /// Object key.
        key: String,
    },

    /// Requested object, workspace, or record was not found.
    #[error("not found: '{key}'")]
    NotFound {
        /// Missing key or handle.
        key: String,
    },

    /// Concurrent conflict or lock contention.
    #[error("conflict: {reason}")]
    Conflict {
        /// Conflict description.
        reason: String,
    },

    /// Canonical CBOR or JSON serialization/deserialization error.
    #[error("serialization error: {reason}")]
    Serialization {
        /// Encoding or decoding failure reason.
        reason: String,
    },

    /// Zstd compression or decompression failure.
    #[error("compression error: {reason}")]
    Compression {
        /// Compression failure reason.
        reason: String,
    },

    /// Content digest verification mismatch.
    #[error("integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch {
        /// Expected BLAKE3 hex digest.
        expected: String,
        /// Computed BLAKE3 hex digest.
        actual: String,
    },

    /// Storage adapter failure wrapping the underlying provider cause.
    #[error("storage adapter {provider}: {source}")]
    Storage {
        /// Provider name (e.g. `"s3"`).
        provider: &'static str,
        /// Underlying error cause.
        #[source]
        source: BoxError,
    },

    /// Local filesystem or transport I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl SpaceError {
    /// Wrap a storage adapter error while preserving its underlying cause.
    #[must_use]
    pub fn storage<E>(provider: &'static str, source: E) -> Self
    where
        E: Into<BoxError>,
    {
        Self::Storage {
            provider,
            source: source.into(),
        }
    }

    /// Map this error to its canonical [`SpaceExitCode`].
    #[must_use]
    pub const fn exit_code(&self) -> SpaceExitCode {
        match self {
            Self::PayloadTooLarge { .. } => SpaceExitCode::PayloadTooLarge,
            Self::InvalidIdentifier { .. }
            | Self::Validation { .. }
            | Self::Unauthorized { .. }
            | Self::GrantExpired { .. } => SpaceExitCode::ConfigInvalid,
            Self::NotFound { .. } => SpaceExitCode::NotFound,
            Self::Crypto { .. } | Self::SignatureInvalid { .. } => SpaceExitCode::KeyOrSignature,
            Self::LeaseFenced { .. } => SpaceExitCode::LeaseFenced,
            Self::Storage { .. }
            | Self::PreconditionFailed { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. } => SpaceExitCode::Adapter,
            Self::Serialization { .. }
            | Self::Compression { .. }
            | Self::IntegrityMismatch { .. }
            | Self::Io(_) => SpaceExitCode::Io,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_match_specification() {
        assert_eq!(SpaceExitCode::Success.code(), 0);
        assert_eq!(
            SpaceError::PayloadTooLarge {
                kind: "packlet",
                bytes: 17_000_000,
                max: 16_777_216,
            }
            .exit_code(),
            SpaceExitCode::PayloadTooLarge
        );
        assert_eq!(
            SpaceError::LeaseFenced {
                workspace: "agent-1".into(),
                local_epoch: 2,
                remote_epoch: 3,
            }
            .exit_code()
            .code(),
            75
        );
        assert_eq!(
            SpaceError::SignatureInvalid {
                reason: "mldsa65 mismatch".into()
            }
            .exit_code()
            .code(),
            7
        );
        assert_eq!(
            SpaceError::NotFound {
                key: "manifest.sealed".into()
            }
            .exit_code()
            .code(),
            3
        );
        assert_eq!(
            SpaceError::storage("s3", std::io::Error::other("timeout"))
                .exit_code()
                .code(),
            70
        );
    }
}

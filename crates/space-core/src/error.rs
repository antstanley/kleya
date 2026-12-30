//! Typed error enum and exit-code mapping for `kleya-space`.

use crate::{
    format::Outdated,
    limits::RECORD_TIME_SKEW_SECONDS,
    model::{KeyId, LeaseMark, NamedRootMark, RootMark, SharedSlice, SpaceName, WorkspaceName},
};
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
    /// Another host has taken the workspace, or it is paused at the `strict` limit.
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

/// Why the time of a signed record was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordTimeReason {
    /// The object was not written with a single `PUT`.
    #[error("it was stored by a multipart upload, whose storage time is not its writing time")]
    Multipart,
    /// The record's own timestamp and the store's time for the object disagree.
    #[error(
        "its record time {record_time} and the store's time {store_time} differ by more than \
         {RECORD_TIME_SKEW_SECONDS} s"
    )]
    Skew {
        /// Timestamp inside the record.
        record_time: u64,
        /// The store's time for the object.
        store_time: u64,
    },
    /// The record's timestamp is outside the validity of the grant or certificate behind it.
    #[error(
        "its record time {record_time} is outside its authority, valid {issued_at}..{expires_at}"
    )]
    OutsideValidity {
        /// Timestamp inside the record.
        record_time: u64,
        /// First second of the validity period.
        issued_at: u64,
        /// End of the validity period (exclusive).
        expires_at: u64,
    },
    /// An attestation reached the store too long after its certificate expired.
    #[error(
        "it was stored at {store_time}, more than {RECORD_TIME_SKEW_SECONDS} s after its \
         certificate expired at {expires_at}"
    )]
    StoredTooLate {
        /// The store's time for the object.
        store_time: u64,
        /// Expiry of the certificate.
        expires_at: u64,
    },
    /// The access record ended the grant behind the record before the store received it.
    #[error("its time {time} is later than {revoked_at}, when its writer's access was revoked")]
    Revoked {
        /// The store's time for the object, or the record's own inside a copy window.
        time: u64,
        /// End of the grant.
        revoked_at: u64,
    },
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

    /// The access record of the Space ends this grant.
    #[error("this grant was revoked at {revoked_at}; ask the owner of the Space for a new one")]
    GrantRevoked {
        /// End of the grant by the store's time.
        revoked_at: u64,
    },

    /// The stored access record cannot be followed: it is older than the grant or conflicts with
    /// one that was accepted already.
    #[error("access record refused: {reason}")]
    AccessRecordRejected {
        /// What is wrong and how it is resolved.
        reason: String,
    },

    /// The current access record carries no keys for this host.
    #[error(
        "this host has not received the keys of generation {key_id}; on a machine with the root \
         key, attach the Space again with `kleya space attach` and every --ws, or the \
         --shared-write, that it had for a Node, or `kleya space mount` for that machine itself"
    )]
    KeysNotDelivered {
        /// Generation whose keys are missing.
        key_id: KeyId,
    },

    /// An object names a key generation whose keys are not held.
    #[error(
        "no key is known for generation {key_id}; if waiting for the hosts and the other machines \
         with the root key to put its access record back does not help, the machine with the root \
         key can replace it with `kleya space recover <SPACE> --lost-record`"
    )]
    UnknownKeyId {
        /// Generation named by the object.
        key_id: KeyId,
    },

    /// `access.signed` was replaced since the operation read it. The operation has to be
    /// repeated with the record that is stored now.
    #[error("the access record was replaced during the operation; run the command again")]
    AccessChanged,

    /// This host may not use the data that newer hosts share.
    #[error("{0}")]
    Outdated(Box<Outdated>),

    /// The `kleya` of a worker request is older than what the Space is used with.
    #[error(
        "this kleya is outdated: Space '{space}' is used with a newer one, whose data this one \
         could damage (format {format}, this kleya has {known}). Nothing was changed. Update it \
         with `kleya update`, and repeat the command"
    )]
    OutdatedCommand {
        /// Space handle.
        space: SpaceName,
        /// Format of the Space.
        format: u32,
        /// Newest format that this build knows.
        known: u32,
    },

    /// A signed record was refused because of the time at which it was made or stored.
    #[error("record '{key}' refused: {reason}; check the Space with `kleya space recover`")]
    RecordTimeRejected {
        /// Object key.
        key: String,
        /// Why the time was refused.
        reason: RecordTimeReason,
    },

    /// The stored lease is missing, or older than one this host has already accepted.
    #[error(
        "the stored lease of workspace '{workspace}' {}; on a machine with the root key, run \
         `kleya space recover {space} --ws {workspace} --mark {mark}`",
        describe_rollback(.found.as_deref())
    )]
    LeaseRolledBack {
        /// Space handle, needed to print a command that can be run as it stands.
        space: SpaceName,
        /// Workspace handle.
        workspace: WorkspaceName,
        /// Mark of the stored lease (`None` when there is no lease).
        found: Option<Box<LeaseMark>>,
        /// Newest lease this host has accepted.
        mark: Box<LeaseMark>,
    },

    /// The stored root of a shared slice is missing, or older than one this host has already
    /// accepted.
    #[error(
        "the stored root of '{}' {}; mount the Space on a host that has the shared data and full \
         access, which repairs it, or run `kleya space recover {space} --shared --mark {mark}` on \
         a machine with the root key",
        .mark.slice,
        describe_rollback(.found.as_deref())
    )]
    RootRolledBack {
        /// Space handle, needed to print a command that can be run as it stands.
        space: SpaceName,
        /// Mark of the stored root (`None` when there is no root).
        found: Option<Box<RootMark>>,
        /// Newest root this host has accepted, with its slice.
        mark: Box<NamedRootMark>,
    },

    /// Another host has taken the workspace with a higher epoch.
    #[error(
        "workspace '{workspace}' lease fenced (local epoch {local_epoch}, remote epoch {remote_epoch})"
    )]
    LeaseFenced {
        /// Workspace handle.
        workspace: String,
        /// Local fenced epoch.
        local_epoch: u64,
        /// Winning remote epoch.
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

    /// A flush could not commit a snapshot whose content is certain to be stored.
    ///
    /// Local data is kept and the next flush uploads it again.
    #[error("flush of workspace '{workspace}' is incomplete, local edits are kept: {reason}")]
    FlushIncomplete {
        /// Workspace handle.
        workspace: WorkspaceName,
        /// What could not be read, stored or confirmed.
        reason: String,
    },

    /// A publication could not write a root whose content is certain to be stored.
    ///
    /// Local data is kept and the next publication uploads it again.
    #[error("publication of '{slice}' is incomplete, local changes are kept: {reason}")]
    PublicationIncomplete {
        /// Slice that was to be published.
        slice: SharedSlice,
        /// What could not be read, stored or confirmed.
        reason: String,
    },

    /// Garbage collection stopped because it could not tell what is still referenced.
    #[error("garbage collection stopped after deleting {deleted} objects: {reason}")]
    GcStopped {
        /// Objects this run had already deleted.
        deleted: u64,
        /// Why it stopped, naming the object key.
        reason: String,
    },

    /// Local filesystem or transport I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

fn describe_rollback(found: Option<&impl std::fmt::Display>) -> String {
    found.map_or_else(
        || "is missing, although this host has accepted one".to_owned(),
        |found| format!("({found}) does not follow the newest one this host has accepted"),
    )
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
            | Self::GrantExpired { .. }
            | Self::GrantRevoked { .. }
            | Self::AccessRecordRejected { .. }
            | Self::Outdated(_)
            | Self::OutdatedCommand { .. }
            | Self::KeysNotDelivered { .. }
            | Self::RecordTimeRejected { .. }
            | Self::LeaseRolledBack { .. }
            | Self::RootRolledBack { .. } => SpaceExitCode::ConfigInvalid,
            Self::NotFound { .. } => SpaceExitCode::NotFound,
            Self::Crypto { .. } | Self::SignatureInvalid { .. } | Self::UnknownKeyId { .. } => {
                SpaceExitCode::KeyOrSignature
            }
            Self::LeaseFenced { .. } => SpaceExitCode::LeaseFenced,
            Self::Storage { .. }
            | Self::PreconditionFailed { .. }
            | Self::AlreadyExists { .. }
            | Self::Conflict { .. } => SpaceExitCode::Adapter,
            Self::Serialization { .. }
            | Self::Compression { .. }
            | Self::IntegrityMismatch { .. }
            | Self::FlushIncomplete { .. }
            | Self::PublicationIncomplete { .. }
            | Self::GcStopped { .. }
            | Self::AccessChanged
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

    #[test]
    fn an_incomplete_flush_and_a_stopped_collection_exit_74() {
        let flush = SpaceError::FlushIncomplete {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            reason: "'data/input.bin' cannot be read".into(),
        };
        assert_eq!(flush.exit_code().code(), 74);
        assert!(flush.to_string().contains("data/input.bin"));
        let gc = SpaceError::GcStopped {
            deleted: 3,
            reason: "'leases/ws-00.sealed' cannot be verified".into(),
        };
        assert_eq!(gc.exit_code().code(), 74);
        assert!(gc.to_string().contains("after deleting 3 objects"));
    }

    #[test]
    fn an_ended_grant_and_a_refused_access_record_exit_2() {
        let key_id = KeyId::from_bytes([0xab; 16]);
        let revoked = SpaceError::GrantRevoked { revoked_at: 7 };
        assert!(revoked.to_string().contains("revoked at 7"));
        let missing = SpaceError::KeysNotDelivered { key_id };
        let text = missing.to_string();
        assert!(text.contains(&key_id.to_hex()) && text.contains("`kleya space attach`"));
        let refused = SpaceError::AccessRecordRejected {
            reason: "conflict".into(),
        };
        for err in [revoked, missing, refused] {
            assert_eq!(err.exit_code().code(), 2, "{err}");
        }
        assert_eq!(SpaceError::UnknownKeyId { key_id }.exit_code().code(), 7);
        assert_eq!(SpaceError::AccessChanged.exit_code().code(), 74);
    }

    #[test]
    fn record_refusals_exit_2_and_name_the_repair() {
        let time = SpaceError::RecordTimeRejected {
            key: "leases/ws-00.sealed".into(),
            reason: RecordTimeReason::Multipart,
        };
        assert_eq!(time.exit_code().code(), 2);
        assert!(time.to_string().contains("`kleya space recover`"));

        let mark = LeaseMark {
            epoch: 4,
            updated_at: 1_700_000_000,
            root_snapshot: crate::model::Blake3Digest::from_bytes([0xab; 32]),
        };
        let older = LeaseMark { epoch: 3, ..mark };
        for found in [None, Some(Box::new(older))] {
            let err = SpaceError::LeaseRolledBack {
                space: SpaceName::new("team").unwrap(),
                workspace: WorkspaceName::new("agent-1").unwrap(),
                found,
                mark: Box::new(mark),
            };
            assert_eq!(err.exit_code().code(), 2);
            let command = format!(
                "`kleya space recover team --ws agent-1 --mark 4:1700000000:{}`",
                "ab".repeat(32)
            );
            assert!(err.to_string().contains(&command), "{err}");
        }
    }

    #[test]
    fn a_refused_root_exits_2_and_names_the_repair() {
        let mark = RootMark {
            seq: 4,
            updated_at: 1_700_000_000,
            root_snapshot: crate::model::Blake3Digest::from_bytes([0xab; 32]),
        };
        let slice = SharedSlice::Coord;
        for found in [None, Some(Box::new(RootMark { seq: 3, ..mark }))] {
            let err = SpaceError::RootRolledBack {
                space: SpaceName::new("team").unwrap(),
                found,
                mark: Box::new(NamedRootMark { slice, mark }),
            };
            assert_eq!(err.exit_code().code(), 2);
            let digest = "ab".repeat(32);
            let command = format!("recover team --shared --mark coord:4:1700000000:{digest}`");
            assert!(err.to_string().contains(&command), "{err}");
        }
        let incomplete = SpaceError::PublicationIncomplete {
            slice: SharedSlice::UnionCas,
            reason: "too slow".into(),
        };
        assert_eq!(incomplete.exit_code().code(), 74);
        assert!(incomplete.to_string().contains("'union-cas'"));
    }
}

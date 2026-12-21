//! Validated domain identifiers, records, wire frames, and IPC envelopes for `kleya-space`.

pub mod identifiers;
pub mod ipc;
pub mod records;
pub mod worker;

pub use identifiers::{
    AuthorIdentity, Blake3Digest, CommitVcs, GrantRole, IrohEndpointId, KeyStoreKind, LeaseMode,
    OpId, SliceKind, SpaceId, SpaceName, VcsMode, WorkspaceName,
};
pub use ipc::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse};
pub use records::{
    ChunkRef, CommitAttestation, CommitSigningCert, ControlFrame, GitRefLock, HybridSignature,
    HybridSigningPublicKey, InodeEntry, InodePayload, KeyEnvelope, OpHeadRecord, PackletHeader,
    PackletIndexEntry, PeerPresence, QuarantineRecord, SealedCredentials, SealedEnvelope,
    SliceRoot, SnapshotHeader, SpaceConfig, SpaceGrant, SpaceManifest, WorkspaceLease,
    HYBRID_ALG_MLDSA65_ED25519,
};

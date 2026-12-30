//! Validated domain identifiers, records, wire frames, and IPC envelopes for `kleya-space`.

pub mod access;
pub mod access_search;
pub mod checkouts;
pub mod copy_record;
pub mod copy_status;
pub mod durability;
pub mod format;
pub mod host_files;
pub mod hydration;
pub mod identifiers;
pub mod init_state;
pub mod ipc;
pub mod lease_mark;
pub mod mount_support;
pub mod quarantine;
pub mod records;
pub mod refused_writes;
pub mod root_mark;
pub mod root_repair;
pub mod worker;

pub use access::{
    AccessDetails, AccessLease, AccessMember, BranchKey, KeyDelivery, MemberRevocation,
    SpaceAccess, SpaceMember, UndeliveredMember, UndeliveredReason,
};
pub use access_search::{
    AccessFound, GenerationProof, Overtaken, RemovedMember, StoredWriting, UnlistedGeneration,
    UnprovenWriter,
};
pub use checkouts::{CheckoutState, RepositoryContent, WorkspaceCheckout};
pub use copy_record::LocalCopyRecord;
pub use copy_status::{LocalCopyState, LocalCopyStatus};
pub use durability::{
    DurabilityStatus, LocalStoreRecord, SharedPublicationScope, SharedPublicationState,
    SharedPublicationStatus, UnpublishedArea, WorkspaceDurability, WorkspaceFlushState,
    WorkspaceLeaseState, LOCAL_STORE_RECORD_FILE,
};
pub use format::SpaceFormat;
pub use host_files::{HostFilesConfig, HostFilesPlace, HostFilesStatus, HostFilesTool};
pub use hydration::{
    CacheStatus, ChunkSourceId, HydrationPolicy, HydrationReader, HydrationRule, HydrationSource,
    HydrationSourceStatus, HydrationStatus, HydrationStrategy, ReaderIdentity, SiteLabel,
    SourceUse,
};
pub use identifiers::{
    AuthorIdentity, Blake3Digest, ClaimName, CommitVcs, EndpointToken, GrantRole, IrohEndpointId,
    KeyId, KeyStoreKind, LeaseMode, OpId, SliceKind, SpaceId, SpaceName, VcsMode, WorkspaceName,
};
pub use init_state::{InitState, LayoutName};
pub use ipc::{
    validate_store_dir, RestoreState, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
    StoreMoveState, StorePlaceState, StoreVolume, DAEMON_STOPPING_REASON,
};
pub use lease_mark::LeaseMark;
pub use mount_support::MountSupport;
pub use quarantine::{
    short_reason, QuarantineContent, QuarantineId, QuarantineInfo, QuarantineName, QuarantinePage,
    RefusedQuarantine, RestoreOutcome, RestoreReport, RestoredFile, ShownCommits, StoredQuarantine,
    UnrestoredQuarantines,
};
pub use records::{
    ChunkRef, ClaimRecord, ClaimState, CommitAttestation, CommitSigningCert, ControlFrame,
    GitRefLock, HostBuild, HybridSignature, HybridSigningPublicKey, InodeEntry, InodePayload,
    KeyEnvelope, OpHeadRecord, PackletHeader, PackletIndexEntry, PeerPresence, QuarantineRecord,
    SealedCredentials, SealedEnvelope, SliceRoot, SnapshotHeader, SpaceConfig, SpaceGrant,
    SpaceManifest, StoreCopyWindow, WorkspaceLease, HYBRID_ALG_MLDSA65_ED25519,
};
pub use refused_writes::{count_files, RefusedWrite, RefusedWriteReason, RefusedWrites};
pub use root_mark::{NamedRootMark, RootMark, RootMarks, SharedSlice};
pub use root_repair::{root_plans_digest, NewerRoot, RootFailureReason, RootPlan};

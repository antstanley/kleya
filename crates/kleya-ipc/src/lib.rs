//! Versioned owner-only `0600` Unix-socket capability bus (`ipc_version = 1`),
//! shared Core wire frames (`kleya/core/1`), `enroll-provider/v1` helper contracts,
//! and trusted executable verification.
//!
//! This crate is 100% safe Rust (`unsafe_code = "forbid"`) and links zero `iroh`
//! or cloud SDK crates.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions,
    clippy::non_std_lazy_statics
)]

pub mod frame;
pub mod paths;
pub mod programs;
pub mod protocol;
pub mod socket;
pub mod store_place;
pub mod trust;

pub use frame::{read_frame, read_frame_after, write_frame, BusClient, FrameReader, FRAME_MAX};
pub use paths::{
    capability_socket_path, ensure_capability_socket_dir, ensure_private_dir,
    is_system_runtime_dir, resolve_runtime_dir, socket_path_fits, spaces_state_dir,
    spaces_state_dir_beside, spaces_with_state, CAP_SOCKETS_SUBDIR, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME, SUN_PATH_MAX, SYSTEM_RUNTIME_DIR,
};
pub use programs::{find_program, keep_own_search_path, NotUsed, ProgramPlace};
pub use protocol::{
    validate_host_id, validate_instance_id, validate_revision, validate_scope, BusClientKind,
    BusErrorCode, BusHello, BusRequest, BusResponse, CapabilityAuthPolicy, CapabilityDescriptor,
    CoreErrorCode, CoreFrame, CoreProofMode, EnrollOpenRequest, EnrollOpenResponse, HostBinding,
    HostBindingState, NodeKind, RemoteCoreOptions, RestartMode, StreamClaimToken, StreamDirection,
    ENROLL_PROVIDER_PROTOCOL_V1, PAIRING_NOT_PREPARED,
};
pub use socket::{
    claim_stream, close_inherited_fds, connect_verified, forbid_core_dumps, hide_memory,
    verify_peer_uid, PrivateUnixListener,
};
pub use store_place::{has_local_store, store_place, StoreLocation, StorePlace};
pub use trust::{verify_trusted_bin_dir, verify_trusted_executable};

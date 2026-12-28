//! Cloud-SDK-free transport, post-quantum host identity, `kleya/core/1` handshake,
//! held-dial fairness, per-ALPN QUIC router, `route_key` multiplexing, and
//! `kleyad-streams.sock` 1:1 claim-token stream bridging.
//!
//! `kleya-net` is the sole workspace crate depending on `iroh` and links zero cloud SDKs.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod dials;
pub mod enroll_helper;
pub mod handshake;
pub mod identity;
pub mod leaving;
pub mod peers;
pub mod records;
pub mod revision;
pub mod router;
pub mod storage;
pub mod streams;
pub mod transport;

pub use enroll_helper::{ControllerSealer, EnrollOpener, ProcessEnrollOpener, SealContext};
pub use handshake::{
    controller_handshake, derive_handshake_keys, node_handshake, transcript, verify_fingerprint,
    AdmissionPurpose, ControllerAdmission, ControllerSession, CoreControl, HandshakeFailure,
    HandshakeKeys, TranscriptInput, CORE_MANUAL_XOF_CONTEXT, CORE_REKEY_XOF_CONTEXT,
    CORE_SECRET_XOF_CONTEXT, HANDSHAKE_WINDOW, HELLO_TIMEOUT, TRANSCRIPT_BYTES, TRANSCRIPT_DOMAIN,
};
pub use identity::{
    host_fingerprint, load_host_binding, pqc_digest, pqc_generate, pqc_sign, pqc_verify, random_32,
    save_host_binding, HostIdentity, FINGERPRINT_CONTEXT, ML_DSA_65_PUB_BYTES, ML_DSA_65_SIG_BYTES,
    ML_KEM_768_CT_BYTES, ML_KEM_768_EK_BYTES, ML_KEM_768_SS_BYTES,
};
pub use iroh::{endpoint::Connection, Endpoint, EndpointId};
pub use leaving::{Commitment, Commitments};
pub use peers::{CoreRegistration, PeerRole};
pub use records::{TrustRecord, TrustRecords};
pub use router::{
    BusRouter, BusServer, CoreSessionHandler, Registration, RemoteCoreAnswer, RevokedHost,
};
pub use streams::{BridgedStream, StreamBridge};
pub use transport::{
    bind_endpoint, build_endpoint_addr, close_endpoint, dial_alpn, export_channel_binding,
    heartbeat, CHANNEL_BINDING_LABEL, CLOSE_DRAIN_TIMEOUT, CONNECTION_RECEIVE_WINDOW, SEND_WINDOW,
    STREAM_RECEIVE_WINDOW,
};

/// Convert a validated [`kleya_core::IrohEndpointId`] into an `iroh` [`EndpointId`].
pub fn parse_endpoint_id(id: &kleya_core::IrohEndpointId) -> kleya_core::Result<EndpointId> {
    let raw = id.to_bytes()?;
    EndpointId::from_bytes(&raw).map_err(|_| kleya_core::Error::ConfigInvalid {
        reason: "invalid iroh endpoint Ed25519 public key".into(),
    })
}

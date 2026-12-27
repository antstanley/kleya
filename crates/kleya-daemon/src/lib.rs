//! Headless, cloud-SDK-free Core daemon (`kleyad`).
//!
//! Owns one `iroh` 1.7 `Endpoint` via `kleya-net`, exposes the owner-only `0600`
//! Unix-socket capability bus (`kleya-ipc`), replaces itself with a binary its controller pushes
//! as `CoreFrame::InstallCore` and rolls back unless that controller returns, forwards
//! `CoreFrame::CapabilityControl` opaquely, and supervises pluggable capability binaries.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod core_session;
pub mod push;
pub mod revocation;
pub mod serve;
pub mod supervise;
pub mod supervision;
mod turns;
pub mod units;
pub mod update;

/// Build revision embedded at compile time.
pub const LOCAL_REVISION: &str = env!("KLEYA_REVISION");

/// Target triple embedded at compile time.
pub const TARGET_TRIPLE: &str = env!("KLEYA_TARGET");

//! `kleya-spaced`: the per-Space daemon.
//!
//! One `kleya-spaced` process serves exactly one Space on one host. It:
//!
//! - registers the `spaces` capability with the local `kleyad` bus under a
//!   Space-specific route key, so peers of a different Space can never reach
//!   it;
//! - runs a post-quantum (`ML-KEM-768`) inner tunnel over `kleyad` byte streams,
//!   bound to the outer session's channel binding, and mutually verifies
//!   `SpaceGrant`s before any chunk, snapshot, or control frame flows;
//! - serves the mounted Space to the user who runs it, through an `NFSv3` server
//!   whose lifetime is independent of the `kleyad` connection;
//! - answers the owner-only capability control socket
//!   (`<run>/caps/spaces/<space>.sock`) and `CapabilityControl` frames
//!   forwarded by `kleyad`;
//! - offers a one-shot, unmounted `worker` mode (`init-check`, `init`, `gc`,
//!   `recover`, `members`, `revoke`, `rotate-keys`, `verify-commit`) so the CLI never
//!   links the S3 or metadata stacks.
//!
//! The crate intentionally links no peer-to-peer transport and no compute
//! provider SDK: every network byte goes through `kleyad`.

// Errors are uniformly `SpaceError`; per-function `# Errors` sections would
// repeat the type's own documentation.
#![allow(clippy::missing_errors_doc)]
// Module-qualified names (`mesh::MeshConfig`) read better than shortened ones.
#![allow(clippy::module_name_repetitions)]

pub mod access;
mod announcements;
pub mod attestations;
mod attribute_files;
pub mod bus;
mod claims;
mod complete;
pub mod content;
pub mod contributions;
pub mod discovery;
mod flush_pace;
pub mod format;
mod gc;
mod git_lock;
mod host_files;
pub mod hydrate;
pub mod ipc;
mod keep;
pub mod lease_marks;
mod lease_watch;
pub mod limits;
pub mod local_copy;
mod local_store;
pub mod mesh;
pub mod os_mount;
mod packed_read;
mod packlets;
pub mod peers;
mod prefix;
pub mod publication;
mod quarantine;
pub mod records;
pub mod recover;
mod repair;
mod root_repair;
pub mod run;
pub mod selection;
pub mod service;
pub mod snapshot_build;
pub mod snapshot_sync;
pub mod sources;
mod store_move;
pub mod store_time;
pub mod wire;
pub mod worker;

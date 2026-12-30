//! Programs in a workspace: `kleya space exec` with a real `kleyad` and `kleya-spaced`, and a
//! Space that the operating system's own NFS client has mounted. Only the bucket is in memory.
//!
//! `space-nfs/tests/support/kernel.rs` says what the tests need.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod author;
mod begin;
mod host;
mod host_files;
mod ignored;
mod jj_signing;
#[path = "../../../space-nfs/tests/support/mod.rs"]
mod nfs_client;
#[path = "../open_home/mod.rs"]
mod open_home;
mod signing;

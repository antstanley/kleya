//! `space-core`: pure domain model, post-quantum hybrid cryptography,
//! `FastCDC` chunking, BLAKE3 Merkle snapshots, `.spack` packlets, slice routing,
//! workspace lease state machines, and deterministic multi-geo partition fakes.
//!
//! This crate has zero `iroh`, S3 HTTP, OS mount, `ring`, or internal `SHA-256`
//! dependencies.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod access;
pub mod artifacts;
pub mod attribute_files;
pub mod authority;
pub mod chunker;
pub mod claims;
pub mod crypto;
pub mod error;
pub mod fakes;
pub mod format;
pub mod hydration;
pub mod leases;
pub mod limits;
pub mod local_copy;
pub mod lost_files;
pub mod merkle;
pub mod model;
pub mod mount_support;
pub mod op_heads;
pub mod packlet;
pub mod ports;
pub mod progress;
pub mod record_time;
pub mod shared;
pub mod slice_roots;
pub mod slices;
pub mod snapshot_parts;
pub mod store_access;
pub mod vcs;

pub use error::{RecordTimeReason, Result, SpaceError, SpaceExitCode};

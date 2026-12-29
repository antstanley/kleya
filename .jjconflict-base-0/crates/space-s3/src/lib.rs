//! `space-s3`: S3-compatible [`space_core::ports::ObjectStore`] adapter built on `aws-sdk-s3`.
//!
//! Isolates `AWS4-HMAC-SHA256` request signing and HTTP transport strictly inside this crate.
//! Supports AWS S3, Cloudflare R2, Tigris, `MinIO`, and loopback test endpoints with
//! `If-Match`, `If-None-Match: "*"`, and HTTP byte-`Range` reads.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod config;
mod login;
mod server_time;
pub mod store;

pub use config::{S3StoreConfig, StaticS3Credentials};
pub use store::S3ObjectStore;

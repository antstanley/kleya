//! Hexagonal ports owned by `space-core` and implemented by storage/runtime adapters.

use crate::error::Result;
use async_trait::async_trait;
use std::time::{SystemTime, UNIX_EPOCH};

/// Conditional write predicate mapped onto S3 `If-Match` / `If-None-Match` headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutCondition {
    /// Overwrite or create unconditionally.
    Unconditional,
    /// Succeed only when no object exists at the key (`If-None-Match: *`).
    IfNoneMatchStar,
    /// Succeed only when the current object's `ETag` matches (`If-Match: <etag>`).
    IfMatch(String),
}

/// Complete object payload and its opaque `ETag` returned by [`ObjectStore::get`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectData {
    /// Raw object bytes.
    pub bytes: Vec<u8>,
    /// Opaque `ETag` string used for subsequent `If-Match` conditional writes.
    pub etag: String,
}

/// Summary metadata returned by [`ObjectStore::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    /// Full key relative to the Space's configured S3 prefix.
    pub key: String,
    /// Current opaque `ETag`.
    pub etag: String,
    /// Object length in bytes.
    pub size: u64,
}

/// Port abstracting an S3-compatible object store with conditional writes and byte-range reads.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Fetch a complete object and its `ETag`, returning `Ok(None)` when absent.
    async fn get(&self, key: &str) -> Result<Option<ObjectData>>;

    /// Fetch an inclusive byte range `[start, end_inclusive]` (`HTTP Range: bytes=start-end`).
    ///
    /// Returns `Ok(None)` if the object does not exist.
    async fn get_range(&self, key: &str, start: u64, end_inclusive: u64)
        -> Result<Option<Vec<u8>>>;

    /// Store `body` at `key` enforcing `condition`, returning the new `ETag`.
    ///
    /// - `PutCondition::IfNoneMatchStar` MUST return `SpaceError::AlreadyExists` (or
    ///   `PreconditionFailed`) if the object already exists.
    /// - `PutCondition::IfMatch(etag)` MUST return `SpaceError::PreconditionFailed` if the
    ///   object is absent or its `ETag` differs.
    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String>;

    /// Delete an object by key. Deleting a missing key succeeds idempotently.
    async fn delete(&self, key: &str) -> Result<()>;

    /// List all objects whose keys begin with `prefix` in lexicographical order.
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>>;
}

/// Wall-clock port returning Unix epoch seconds for deterministic expiry testing.
pub trait Clock: Send + Sync {
    /// Return the current time as whole seconds since the Unix epoch.
    fn now_unix(&self) -> u64;
}

/// Production [`Clock`] backed by [`SystemTime::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

//! Hexagonal ports owned by `space-core` and implemented by storage/runtime adapters.

use crate::{
    error::Result,
    model::{LeaseMark, WorkspaceName},
};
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

/// Signed record and the time at which the store received it, both taken from the same
/// response of [`ObjectStore::get_record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRecord {
    /// Raw object bytes.
    pub bytes: Vec<u8>,
    /// Opaque `ETag` string used for subsequent `If-Match` conditional writes.
    pub etag: String,
    /// The store's modification time (`Last-Modified`) in Unix seconds.
    pub stored_at_unix: u64,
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
    /// The store's modification time (`Last-Modified`) in Unix seconds.
    pub stored_at_unix: u64,
}

/// Reply of [`ObjectStore::get_if_changed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conditional {
    /// The store's time when it answered (`Date`), in Unix seconds.
    pub store_time_unix: u64,
    /// What the store has at the key.
    pub object: ConditionalObject,
}

/// Object part of a [`Conditional`] reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionalObject {
    /// The object still has the `ETag` of the request.
    Unchanged,
    /// There is no object.
    Absent,
    /// The object has another `ETag` than the request.
    Found(ObjectData),
}

/// Port abstracting an S3-compatible object store with conditional writes and byte-range reads.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Fetch a complete object and its `ETag`, returning `Ok(None)` when absent.
    async fn get(&self, key: &str) -> Result<Option<ObjectData>>;

    /// Fetch a signed record with the time at which the store received it, returning
    /// `Ok(None)` when absent.
    ///
    /// - An object that was not written with a single `PUT` MUST be refused with
    ///   `SpaceError::RecordTimeRejected`, because its modification time is the time the
    ///   upload was started.
    /// - A response without a usable modification time MUST be `SpaceError::Storage`.
    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>>;

    /// Fetch the object at `key` unless its `ETag` is still `etag`, together with the store's
    /// current time.
    ///
    /// - The host's clock MUST NOT be used instead: a response without a usable time is
    ///   `SpaceError::Storage`.
    /// - An object larger than `ACCESS_RECORD_BYTES_MAX` MAY be cut off after the first byte
    ///   beyond that. The caller refuses it by its length.
    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional>;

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

/// Port for the newest lease this host has accepted for each workspace.
///
/// Implementations compare marks only through [`LeaseMark`], never field by field.
pub trait LeaseMarkStore: Send + Sync {
    /// Return the mark for `workspace`, or `None` when this host has no history of it.
    fn mark(&self, workspace: &WorkspaceName) -> Result<Option<LeaseMark>>;

    /// Fail unless a mark for `workspace` exists or there is room to add one.
    fn ensure_room(&self, workspace: &WorkspaceName) -> Result<()>;

    /// Durably save `mark` for `workspace` if it is newer than the saved one.
    fn save(&self, workspace: &WorkspaceName, mark: LeaseMark) -> Result<()>;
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

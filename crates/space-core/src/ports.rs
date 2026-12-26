//! Hexagonal ports owned by `space-core` and implemented by storage/runtime adapters.

use crate::{
    error::Result,
    model::{LeaseMark, RootMark, SharedSlice, WorkspaceName},
};
use async_trait::async_trait;
use std::{
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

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

/// The bytes of a range request while they arrive. Dropping this ends the request.
#[async_trait]
pub trait RangeParts: Send {
    /// Wait for the next bytes, which are not empty. `Ok(None)` is the end.
    async fn next(&mut self) -> Result<Option<Vec<u8>>>;
}

/// A range that has arrived as a whole.
struct Whole(Option<Vec<u8>>);

#[async_trait]
impl RangeParts for Whole {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.0.take().filter(|bytes| !bytes.is_empty()))
    }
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

    /// The same, for a caller that uses the bytes as they arrive, or ends the request if it does
    /// not advance. Returns once the store has answered.
    ///
    /// - A store that receives the bytes one after another MUST hand out each part at once.
    /// - A store that passes requests on MUST pass this one on as well. Otherwise a slow transfer
    ///   looks like one that has stopped.
    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        let whole = self.get_range(key, start, end_inclusive).await?;
        Ok(whole.map(|bytes| Box::new(Whole(Some(bytes))) as Box<dyn RangeParts>))
    }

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

    /// The first `max` objects, in the order of the store, whose keys begin with `prefix`.
    ///
    /// - An empty answer MUST mean that there is none. A store that cannot tell MUST fail.
    /// - A store that passes requests on MUST pass this one on as well. Otherwise it lists
    ///   everything.
    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        let mut listed = self.list(prefix).await?;
        listed.truncate(max);
        Ok(listed)
    }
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

/// Port for the newest root this host has accepted for each shared slice.
///
/// Implementations compare marks only through [`RootMark`], never field by field.
pub trait RootMarkStore: Send + Sync {
    /// Return the mark of `slice`, or `None` when this host has no history of it.
    fn root_mark(&self, slice: SharedSlice) -> Result<Option<RootMark>>;

    /// Durably save `mark` for `slice` if it is newer than the saved one.
    fn save_root(&self, slice: SharedSlice, mark: RootMark) -> Result<()>;
}

/// A moment on both clocks of a host.
///
/// The monotonic clock stops while the host sleeps, and the wall clock can be set. So neither
/// alone tells how much time has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    /// Time since an arbitrary start that is the same for the whole process.
    pub monotonic: Duration,
    /// Time since the Unix epoch.
    pub wall: Duration,
}

impl Moment {
    /// Earlier than any limit reaches, for what no clock of this process has seen.
    pub const LONG_AGO: Self = Self {
        monotonic: Duration::ZERO,
        wall: Duration::ZERO,
    };

    /// Time since `earlier`, time asleep included: the greater difference of the two clocks.
    ///
    /// Setting the wall clock back shortens nothing, and setting it forward counts as time that
    /// has passed.
    #[must_use]
    pub fn since(self, earlier: Self) -> Duration {
        let monotonic = self.monotonic.saturating_sub(earlier.monotonic);
        monotonic.max(self.wall.saturating_sub(earlier.wall))
    }

    /// Whichever of two moments came later, whatever the wall clock was set to between them.
    #[must_use]
    pub fn later(self, other: Self) -> Self {
        if (other.monotonic, other.wall) > (self.monotonic, self.wall) {
            other
        } else {
            self
        }
    }
}

/// Clocks of the host, which tests replace.
pub trait Clock: Send + Sync {
    /// Return the current time as whole seconds since the Unix epoch.
    fn now_unix(&self) -> u64;

    /// Return the current moment, from which [`Moment::since`] measures.
    fn moment(&self) -> Moment;
}

/// Start of the monotonic time of this process.
static PROCESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Production [`Clock`] backed by [`SystemTime::now`] and [`Instant::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn moment(&self) -> Moment {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH);
        Moment {
            monotonic: PROCESS_START.elapsed(),
            wall: wall.unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn moment(monotonic: u64, wall: u64) -> Moment {
        Moment {
            monotonic: Duration::from_secs(monotonic),
            wall: Duration::from_secs(wall),
        }
    }

    #[test]
    fn elapsed_time_is_the_greater_difference_of_the_two_clocks() {
        let start = moment(100, 5_000);
        for (now, seconds) in [
            (moment(130, 5_030), 30),
            // Asleep for an hour.
            (moment(130, 8_630), 3_630),
            // The wall clock was set back, or even to before the start.
            (moment(130, 5_010), 30),
            (moment(130, 10), 30),
            (start, 0),
        ] {
            assert_eq!(now.since(start), Duration::from_secs(seconds), "{now:?}");
        }
        assert_eq!(start.later(moment(101, 1)), moment(101, 1));
        assert_eq!(start.later(moment(99, 9_000)), start);
    }

    #[test]
    fn the_clocks_of_the_host_do_not_go_back() {
        let before = SystemClock.moment();
        let after = SystemClock.moment();
        assert!(after.monotonic >= before.monotonic);
        assert!(after.wall.as_secs().abs_diff(SystemClock.now_unix()) <= 1);
    }
}

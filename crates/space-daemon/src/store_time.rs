//! The object store's time as this daemon knows it.
//!
//! Every sample is remembered with the monotonic instant at which it arrived, so that a commit
//! can still be dated while the store cannot be reached. The host's wall clock is never used.

use crate::limits::SIGNING_STORE_TIMEOUT;
use async_trait::async_trait;
use space_core::{
    access::KnownAccess,
    ports::{
        Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, RangeParts, StoredRecord,
    },
    record_time::{RecordTime, StoreTime},
    Result, SpaceError,
};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::time::Instant;

/// Last sample of the store's time.
#[derive(Debug, Default)]
pub struct StoreClock {
    last: Mutex<Option<(u64, Instant)>>,
}

impl StoreClock {
    fn record(&self, at_unix: u64) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        *last = Some((at_unix, Instant::now()));
    }

    /// Last sampled time plus the monotonic time elapsed since, or `None` before any sample.
    ///
    /// Time that the host spent asleep may be missing, which only makes the estimate earlier.
    #[must_use]
    pub fn estimate(&self) -> Option<u64> {
        let last = *self.last.lock().unwrap_or_else(PoisonError::into_inner);
        last.map(|(at_unix, taken)| at_unix.saturating_add(taken.elapsed().as_secs()))
    }

    /// Time at which to sign a commit: sampled if the store answers in time, else estimated.
    ///
    /// `store` must be a [`SampledStore`] of this clock. Fails with `AccessChanged` if the store
    /// answers and no longer has the access record in `access`.
    pub async fn signing_time(
        &self,
        store: &dyn ObjectStore,
        access: &KnownAccess,
    ) -> Result<SigningTime> {
        let sample = StoreTime::sample(store, access);
        let sampled = tokio::time::timeout(SIGNING_STORE_TIMEOUT, sample).await;
        let err = match sampled {
            Ok(Ok(time)) => return Ok(SigningTime::Sampled(time)),
            Ok(Err(err @ SpaceError::AccessChanged)) => return Err(err),
            Ok(Err(err)) => err,
            Err(_) => SpaceError::storage(
                "object-store",
                std::io::Error::from(std::io::ErrorKind::TimedOut),
            ),
        };
        self.estimate().map(SigningTime::Estimated).ok_or(err)
    }
}

/// Time used for one commit signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningTime {
    /// The store has just answered.
    Sampled(StoreTime),
    /// The store cannot be reached; see [`StoreClock::estimate`].
    Estimated(u64),
}

impl SigningTime {
    /// Unix seconds.
    #[must_use]
    pub const fn unix(self) -> u64 {
        match self {
            Self::Sampled(time) => time.unix(),
            Self::Estimated(at_unix) => at_unix,
        }
    }

    /// Time by which this daemon judges the attestation it signed for `key`.
    #[must_use]
    pub fn record_time(self, key: &str) -> RecordTime {
        match self {
            Self::Sampled(time) => time.record_time(key),
            Self::Estimated(_) => RecordTime::estimated(key),
        }
    }
}

/// [`ObjectStore`] that notes every sample of the store's time in a [`StoreClock`].
pub struct SampledStore {
    inner: Arc<dyn ObjectStore>,
    clock: Arc<StoreClock>,
}

impl SampledStore {
    /// Wrap `inner` so that its times are recorded in `clock`.
    #[must_use]
    pub fn new(inner: Arc<dyn ObjectStore>, clock: Arc<StoreClock>) -> Self {
        Self { inner, clock }
    }
}

#[async_trait]
impl ObjectStore for SampledStore {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        let reply = self.inner.get_if_changed(key, etag).await?;
        self.clock.record(reply.store_time_unix);
        Ok(reply)
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end_inclusive).await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        self.inner.get_range_parts(key, start, end_inclusive).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }

    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        self.inner.list_first(prefix, max).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        crypto::{s3_keys, SpaceDomainKeys},
        fakes::{first_access, FakeClock, InMemoryObjectStore},
        model::KeyId,
    };
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn estimate_is_the_last_sample_plus_elapsed_time() {
        let server = Arc::new(FakeClock::new(1_000));
        let inner = Arc::new(InMemoryObjectStore::new(server.clone()));
        let clock = Arc::new(StoreClock::default());
        let store = SampledStore::new(inner.clone(), Arc::clone(&clock));
        let keys = SpaceDomainKeys::derive_from_master(&[1; 32], KeyId::FIRST);
        let access = first_access(&keys).known(None);

        inner.set_offline(true);
        assert_eq!(clock.estimate(), None);
        assert!(clock.signing_time(&store, &access).await.is_err());

        inner.set_offline(false);
        let sampled = clock.signing_time(&store, &access).await.unwrap();
        assert!(matches!(sampled, SigningTime::Sampled(_)));
        assert_eq!(sampled.unix(), 1_000);

        // The server's clock moves differently while the store cannot be reached.
        inner.set_offline(true);
        server.set(9_000);
        tokio::time::advance(Duration::from_secs(70)).await;
        let estimated = clock.signing_time(&store, &access).await.unwrap();
        assert_eq!(estimated, SigningTime::Estimated(1_070));

        // A store that answers with another access record is not one that cannot be reached.
        inner.set_offline(false);
        let any = PutCondition::Unconditional;
        let put = inner.put(s3_keys::access(), b"record".to_vec(), any);
        put.await.unwrap();
        let refused = clock.signing_time(&store, &access).await;
        assert!(matches!(refused, Err(SpaceError::AccessChanged)));
    }
}

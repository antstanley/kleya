//! Holding `refs/git_lock.sealed` for as long as a worker operation reads and writes.

use crate::packlets::lock;
use async_trait::async_trait;
use space_core::{
    authority::RecordAuthority,
    crypto::HybridSigningKeyPair,
    leases::{GitRefLockManager, HeldGitLock},
    limits::{GIT_LOCK_RENEW_SECONDS, GIT_LOCK_TTL_SECONDS, RECORD_PUT_TIMEOUT_SECONDS},
    model::{worker::WorkerLockAuthority, SpaceGrant},
    ports::{
        Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, RangeParts, StoredRecord,
    },
    Result, SpaceError,
};
use std::{
    future::{poll_fn, Future},
    pin::Pin,
    sync::Mutex as StdMutex,
    task::Poll,
    time::{Duration, SystemTime},
};
use tokio::{sync::Mutex, time::Instant};

const RENEW_AFTER: Duration = Duration::from_secs(GIT_LOCK_RENEW_SECONDS);

/// Age of the last renewal at which no `DELETE` may be under way any more. The rest of the lock
/// is for one that has already left this host.
const DELETE_UNTIL: Duration = Duration::from_secs(GIT_LOCK_TTL_SECONDS - GIT_LOCK_RENEW_SECONDS);

const _: () = assert!(RENEW_AFTER.as_secs() < DELETE_UNTIL.as_secs());

/// When the lock was renewed last, by both clocks of this host.
///
/// The monotonic clock may stand still while the host sleeps, and the wall clock may be set
/// back. The lock is renewed as soon as either says that it is time.
#[derive(Clone, Copy)]
struct RenewedAt {
    monotonic: Instant,
    wall: SystemTime,
}

impl RenewedAt {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn age(self) -> Duration {
        let by_wall = self.wall.elapsed().unwrap_or_default();
        by_wall.max(self.monotonic.elapsed())
    }

    fn is_due(self) -> bool {
        self.age() >= RENEW_AFTER
    }
}

/// [`ObjectStore`] whose every request is made while `refs/git_lock.sealed` is held.
///
/// The lock is renewed before the first request that follows `GIT_LOCK_RENEW_SECONDS` since the
/// last renewal, and during a request that takes longer. If it cannot be renewed, the request is
/// not made. One that is under way is abandoned, unless it is a `PUT`. A `DELETE` is abandoned
/// before the lock can end, and made again once the lock is renewed.
pub struct LockedStore<'a> {
    inner: &'a dyn ObjectStore,
    authority: RecordAuthority<'a>,
    signer: &'a HybridSigningKeyPair,
    grant: &'a SpaceGrant,
    held: Mutex<HeldGitLock>,
    renewed_at: StdMutex<RenewedAt>,
}

impl<'a> LockedStore<'a> {
    /// Take the lock with the authority in `lock`, whose key is `signer`.
    pub async fn acquire(
        inner: &'a dyn ObjectStore,
        authority: RecordAuthority<'a>,
        signer: &'a HybridSigningKeyPair,
        lock: &'a WorkerLockAuthority,
    ) -> Result<Self> {
        // Taken before the request, so that the lock is never thought to be younger than it is.
        let at = RenewedAt::now();
        let grant = Some(lock.grant.clone());
        let held = GitRefLockManager::new(authority, inner)
            .acquire(signer, grant, lock.member, &lock.workspace)
            .await?;
        Ok(Self {
            inner,
            authority,
            signer,
            grant: &lock.grant,
            held: Mutex::new(held),
            renewed_at: StdMutex::new(at),
        })
    }

    /// End the lock. Whoever has taken it over in the meantime keeps it.
    pub async fn release(self) {
        let held = self.held.into_inner();
        let locks = GitRefLockManager::new(self.authority, self.inner);
        let grant = Some(self.grant.clone());
        if let Err(err) = in_time(locks.release(self.signer, grant, &held)).await {
            // It ends by itself after `GIT_LOCK_TTL_SECONDS`.
            tracing::warn!(error = %err, "refs/git_lock.sealed not released");
        }
    }

    async fn renew_if_due(&self) -> Result<()> {
        let mut held = self.held.lock().await;
        if !lock(&self.renewed_at).is_due() {
            return Ok(());
        }
        let at = RenewedAt::now();
        let locks = GitRefLockManager::new(self.authority, self.inner);
        let grant = Some(self.grant.clone());
        let renewed = in_time(locks.renew(self.signer, grant, &held)).await;
        *held = renewed.map_err(not_renewed)?;
        *lock(&self.renewed_at) = at;
        Ok(())
    }

    /// Wait until the lock is to be renewed.
    async fn renewal_due(&self) {
        let age = lock(&self.renewed_at).age();
        tokio::time::sleep(RENEW_AFTER.saturating_sub(age)).await;
    }

    /// Renew the lock if that is due, and go on with `request` meanwhile. Returns also the answer
    /// if the request has ended by then.
    ///
    /// Requests can wait for each other inside the store's client, for example while one of them
    /// loads new credentials for all. A renewal that `request` had to stand still for could
    /// therefore wait for it forever. The renewal is completed in any case: if it were dropped
    /// after the store has the new lock, this holder would take that for a successor's.
    async fn renew_beside<T>(
        &self,
        mut request: Pin<&mut (impl Future<Output = T> + Send + ?Sized)>,
    ) -> (Result<()>, Option<T>) {
        let renewal = self.renew_if_due();
        tokio::pin!(renewal);
        let mut answer = None;
        loop {
            tokio::select! {
                biased;
                done = &mut request, if answer.is_none() => answer = Some(done),
                renewed = &mut renewal => return (renewed, answer),
            }
        }
    }

    /// Await a request that may take longer than the lock lasts, renewing the lock meanwhile.
    async fn renewing<T>(&self, request: impl Future<Output = Result<T>> + Send) -> Result<T> {
        self.renew_if_due().await?;
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                done = &mut request => return done,
                () = self.renewal_due() => {}
            }
            let (renewed, answer) = self.renew_beside(request.as_mut()).await;
            // If the lock is lost, the next request finds that as well.
            if let Some(done) = answer {
                return done;
            }
            renewed?;
        }
    }

    /// Go on with `request` until the last renewal is `DELETE_UNTIL` ago, and return `None` then.
    ///
    /// The age is looked at each time before the request goes on, because no timer runs while
    /// the host sleeps.
    async fn while_surely_held<T>(
        &self,
        request: impl Future<Output = Result<T>> + Send,
    ) -> Result<Option<T>> {
        tokio::pin!(request);
        let left = || DELETE_UNTIL.saturating_sub(lock(&self.renewed_at).age());
        loop {
            let going_on = poll_fn(|cx| {
                if left().is_zero() {
                    return Poll::Ready(Ok(None));
                }
                request.as_mut().poll(cx).map_ok(Some)
            });
            tokio::select! {
                biased;
                done = going_on => return done,
                // The lock may have been renewed since. If not, the next round ends this.
                () = tokio::time::sleep(left()) => {}
            }
        }
    }
}

/// Give up on a renewal or a release after `RECORD_PUT_TIMEOUT_SECONDS`, or on a `PUT` that goes
/// on without the lock. The lock has ended long before.
async fn in_time<T>(request: impl Future<Output = Result<T>> + Send) -> Result<T> {
    let limit = Duration::from_secs(RECORD_PUT_TIMEOUT_SECONDS);
    let answer = tokio::time::timeout(limit, request).await;
    answer.unwrap_or_else(|_| {
        let reason = format!("no answer within {RECORD_PUT_TIMEOUT_SECONDS} s");
        let late = std::io::Error::new(std::io::ErrorKind::TimedOut, reason);
        Err(SpaceError::storage("object-store", late))
    })
}

/// A refusal to renew says nothing about the object that was requested, and must not be taken for
/// damage to it.
fn not_renewed(err: SpaceError) -> SpaceError {
    match err {
        SpaceError::Storage { .. } | SpaceError::Conflict { .. } | SpaceError::AccessChanged => err,
        other => SpaceError::Conflict {
            reason: format!("refs/git_lock.sealed cannot be renewed: {other}"),
        },
    }
}

#[async_trait]
impl ObjectStore for LockedStore<'_> {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.renewing(self.inner.get(key)).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.renewing(self.inner.get_record(key)).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.renewing(self.inner.get_if_changed(key, etag)).await
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.renewing(self.inner.get_range(key, start, end_inclusive))
            .await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        let read = self.inner.get_range_parts(key, start, end_inclusive);
        self.renewing(read).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.renew_if_due().await?;
        let mut request = self.inner.put(key, body, condition);
        loop {
            tokio::select! {
                biased;
                done = &mut request => return done,
                () = self.renewal_due() => {}
            }
            // Not abandoned without the lock: whether a lease was written must not stay open.
            // The next request then finds that the lock is lost.
            let (renewed, answer) = self.renew_beside(request.as_mut()).await;
            if let Some(done) = answer {
                return done;
            }
            if let Err(err) = renewed {
                tracing::warn!(error = %err, "refs/git_lock.sealed not renewed during a PUT");
                return in_time(request).await;
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        loop {
            // To delete an object twice does no harm. To delete it without the lock does: a
            // repair may have named it by then.
            let request = self.while_surely_held(self.inner.delete(key));
            if self.renewing(request).await?.is_some() {
                return Ok(());
            }
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.renewing(self.inner.list(prefix)).await
    }

    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        self.renewing(self.inner.list_first(prefix, max)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packlets::is_damage;

    #[tokio::test(start_paused = true)]
    async fn the_clock_that_has_moved_further_counts() {
        let hour = Duration::from_secs(3_600);
        let now = RenewedAt::now();
        assert!(!now.is_due());
        // The host has slept, which the monotonic clock does not show.
        let wall = now.wall.checked_sub(hour).unwrap();
        let slept = RenewedAt { wall, ..now };
        assert!(slept.is_due() && slept.age() >= DELETE_UNTIL);
        // The wall clock was set back.
        let wall = now.wall.checked_add(hour).unwrap();
        let set_back = RenewedAt { wall, ..now };
        assert!(!set_back.is_due());
        tokio::time::advance(RENEW_AFTER).await;
        assert!(set_back.is_due() && set_back.age() < DELETE_UNTIL);
        tokio::time::advance(DELETE_UNTIL.saturating_sub(RENEW_AFTER)).await;
        assert!(set_back.age() >= DELETE_UNTIL);
    }

    #[test]
    fn a_refused_renewal_is_never_taken_for_a_damaged_object() {
        let reason = || "refused".to_owned();
        for err in [
            SpaceError::Validation { reason: reason() },
            SpaceError::Unauthorized { reason: reason() },
            SpaceError::Crypto { reason: reason() },
        ] {
            assert!(is_damage(&err));
            let shown = not_renewed(err);
            assert!(matches!(shown, SpaceError::Conflict { .. }), "{shown}");
            assert!(!is_damage(&shown));
        }
        // An error of the store stays one, so that the command can be repeated.
        let cut = SpaceError::storage("renew", std::io::Error::other("cut"));
        assert!(matches!(not_renewed(cut), SpaceError::Storage { .. }));
        // And a newer access record is what the command has to deal with.
        let changed = not_renewed(SpaceError::AccessChanged);
        assert!(matches!(changed, SpaceError::AccessChanged));
        assert!(!is_damage(&changed));
    }
}

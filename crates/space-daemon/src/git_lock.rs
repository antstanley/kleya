//! Holding `refs/git_lock.sealed` for as long as a worker operation reads and writes.

use async_trait::async_trait;
use space_core::{
    authority::RecordAuthority,
    crypto::HybridSigningKeyPair,
    leases::{GitRefLockManager, HeldGitLock},
    limits::GIT_LOCK_RENEW_SECONDS,
    model::{worker::WorkerLockAuthority, SpaceGrant},
    ports::{Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    Result, SpaceError,
};
use std::{
    future::Future,
    time::{Duration, SystemTime},
};
use tokio::{sync::Mutex, time::Instant};

const RENEW_AFTER: Duration = Duration::from_secs(GIT_LOCK_RENEW_SECONDS);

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

    fn is_due(self) -> bool {
        let slept = self.wall.elapsed().is_ok_and(|age| age >= RENEW_AFTER);
        slept || self.monotonic.elapsed() >= RENEW_AFTER
    }
}

/// [`ObjectStore`] whose every request is made while `refs/git_lock.sealed` is held.
///
/// The lock is renewed before the first request that follows `GIT_LOCK_RENEW_SECONDS` since the
/// last renewal, and during a request that takes longer. If it cannot be renewed, the request is
/// not made. One that is under way is abandoned, unless it is a `PUT`.
pub struct LockedStore<'a> {
    inner: &'a dyn ObjectStore,
    authority: RecordAuthority<'a>,
    signer: &'a HybridSigningKeyPair,
    grant: &'a SpaceGrant,
    held: Mutex<(HeldGitLock, RenewedAt)>,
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
            held: Mutex::new((held, at)),
        })
    }

    /// End the lock. Whoever has taken it over in the meantime keeps it.
    pub async fn release(self) {
        let (held, _) = self.held.into_inner();
        let locks = GitRefLockManager::new(self.authority, self.inner);
        let grant = Some(self.grant.clone());
        if let Err(err) = locks.release(self.signer, grant, &held).await {
            // It ends by itself after `GIT_LOCK_TTL_SECONDS`.
            tracing::warn!(error = %err, "refs/git_lock.sealed not released");
        }
    }

    async fn renew_if_due(&self) -> Result<()> {
        let mut held = self.held.lock().await;
        if !held.1.is_due() {
            return Ok(());
        }
        let at = RenewedAt::now();
        let locks = GitRefLockManager::new(self.authority, self.inner);
        let grant = Some(self.grant.clone());
        let renewed = locks.renew(self.signer, grant, &held.0).await;
        *held = (renewed.map_err(not_renewed)?, at);
        Ok(())
    }

    /// Await a request that may take longer than the lock lasts, renewing the lock meanwhile.
    async fn renewing<T>(&self, request: impl Future<Output = Result<T>> + Send) -> Result<T> {
        self.renew_if_due().await?;
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                done = &mut request => return done,
                () = tokio::time::sleep(RENEW_AFTER) => self.renew_if_due().await?,
            }
        }
    }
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

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.renew_if_due().await?;
        let mut request = self.inner.put(key, body, condition);
        loop {
            tokio::select! {
                biased;
                done = &mut request => return done,
                () = tokio::time::sleep(RENEW_AFTER) => {}
            }
            // Not abandoned without the lock: whether a lease was written must not stay open.
            // The next request then finds that the lock is lost.
            if let Err(err) = self.renew_if_due().await {
                tracing::warn!(error = %err, "refs/git_lock.sealed not renewed during a PUT");
                return request.await;
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.renewing(self.inner.delete(key)).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.renewing(self.inner.list(prefix)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packlets::is_damage;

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

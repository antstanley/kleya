//! Old claims that no longer count.
//!
//! A claim names no other object, so one that cannot be read or verified is deleted by its age
//! alone and does not stop the run. Whoever replaces a record of nearly this age holds
//! `refs/git_lock.sealed`, as this run does, so none of these keys gets a new claim meanwhile.

use super::Scan;
use crate::packlets::{all_done, lock, Reader};
use space_core::{
    claims::ClaimManager,
    crypto::s3_keys::CLAIMS_PREFIX,
    limits::{CLAIM_RETENTION_SECONDS, RECOVER_READS_MAX},
    model::Blake3Digest,
    ports::ObjectMeta,
    Result,
};
use std::sync::{Mutex, PoisonError};

/// Whether `key` is one that a claim can have. Nothing else there is ever deleted.
fn is_claim_key(key: &str) -> bool {
    let mac = key
        .strip_prefix(CLAIMS_PREFIX)
        .and_then(|name| name.strip_suffix(".sealed"));
    mac.is_some_and(|mac| Blake3Digest::from_hex(mac).is_ok())
}

impl Scan<'_> {
    /// Keys of the records that have reached `CLAIM_RETENTION_SECONDS` and do not count, in
    /// order.
    pub(super) async fn expired_claims(&self) -> Result<Vec<String>> {
        let listed = self.store.list(CLAIMS_PREFIX).await;
        let mut old = listed.map_err(|e| self.stop(CLAIMS_PREFIX, &e))?;
        old.retain(|meta| is_claim_key(&meta.key) && self.has_expired(meta));
        let count = old.len();
        let (unread, dead) = (Mutex::new(old), Mutex::new(Vec::new()));
        let claims = ClaimManager::new(self.authority, self.store);
        let read_all = || async {
            loop {
                let next = lock(&unread).pop();
                let Some(meta) = next else {
                    return Ok(());
                };
                let read = claims.read_listed(&meta).await;
                let read = read.map_err(|e| self.stop(&meta.key, &e))?;
                let revocations = self.authority.revocations();
                // One that is gone by now needs no deletion.
                if read.is_some_and(|claim| claim.live(revocations, self.started_at).is_none()) {
                    lock(&dead).push(meta.key);
                }
            }
        };
        let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_all()) });
        all_done(readers.collect()).await?;
        assert!(lock(&unread).is_empty());
        let mut dead = dead.into_inner().unwrap_or_else(PoisonError::into_inner);
        assert!(dead.len() <= count);
        dead.sort_unstable();
        Ok(dead)
    }

    const fn has_expired(&self, meta: &ObjectMeta) -> bool {
        self.started_at.saturating_sub(meta.stored_at_unix) >= CLAIM_RETENTION_SECONDS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_key_of_a_claim_is_one() {
        let mac = "0a".repeat(32);
        assert!(is_claim_key(&format!("refs/claims/{mac}.sealed")));
        for other in [
            format!("refs/claims/{mac}"),
            format!("refs/claims/{}.sealed", &mac[1..]),
            format!("refs/claims/{}.sealed", mac.to_uppercase()),
            format!("refs/claims/x/{mac}.sealed"),
            format!("refs/op_heads/{mac}.sealed"),
        ] {
            assert!(!is_claim_key(&other), "{other}");
        }
    }
}

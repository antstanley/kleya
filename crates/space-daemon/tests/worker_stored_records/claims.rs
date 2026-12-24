//! Old claims in a collection.

use super::*;
use space_core::{
    authority::CLAIM_AAD,
    crypto::sign_claim_record,
    limits::CLAIM_RETENTION_SECONDS,
    model::{ClaimName, ClaimState},
};

impl Fixture {
    async fn put_claim(&self, name: &str, state: ClaimState, grant: SpaceGrant) -> String {
        let name = ClaimName::new(name).unwrap();
        let key = s3_keys::claim(&self.keys, &name);
        let (id, ws) = (self.root.space_id(), Some(self.ws.clone()));
        let claim = sign_claim_record(&self.member, id, name, ws, state, b"mine", T0, grant);
        self.put(&key, CLAIM_AAD, &claim.unwrap()).await;
        key
    }

    /// Number of expired claims in the report, and what a run that is not dry has deleted.
    async fn collected(&self, dry_run: bool) -> (u64, Vec<String>) {
        self.bucket.take_changes();
        let WorkerResponse::GcReport {
            expired_claims,
            deleted,
            ..
        } = self.gc(dry_run).await.unwrap()
        else {
            panic!("expected a gc-report");
        };
        let mut changes = self.bucket.take_changes();
        changes.retain(|key| key != s3_keys::git_lock());
        assert_eq!(deleted, changes.len() as u64);
        (expired_claims, changes)
    }
}

#[tokio::test]
async fn gc_deletes_claims_that_ended_at_thirty_days_and_not_a_second_before() {
    let f = Fixture::new();
    f.put_manifest().await;
    let held = ClaimState::Held;
    let long = f.grant_until(T0 + 2 * CLAIM_RETENTION_SECONDS);
    let live = f.put_claim("live", held, long.clone()).await;
    let mut ended = vec![
        f.put_claim("released", ClaimState::Released, long).await,
        f.put_claim("lapsed", held, f.grant()).await,
        f.put_claim("damaged", held, f.grant()).await,
        f.put_claim("in-parts", held, f.grant()).await,
    ];
    let any = PutCondition::Unconditional;
    let noise = b"noise".to_vec();
    f.bucket.put(&ended[2], noise, any.clone()).await.unwrap();
    f.bucket.inner.set_multipart(&ended[3], true).unwrap();
    // This is no key of a claim, so nothing says what it is.
    let stray = "refs/claims/notes.sealed";
    f.bucket.put(stray, b"notes".to_vec(), any).await.unwrap();
    ended.sort_unstable();

    f.clock.advance(CLAIM_RETENTION_SECONDS - 1);
    assert_eq!(f.collected(false).await, (0, vec![]));
    f.clock.advance(1);
    assert_eq!(f.collected(true).await, (4, vec![]));
    assert_eq!(f.collected(false).await, (4, ended));
    assert_eq!(f.collected(false).await, (0, vec![]));
    for kept in [live.as_str(), stray] {
        assert!(f.bucket.get(kept).await.unwrap().is_some(), "{kept}");
    }
}

#[tokio::test]
async fn a_claim_that_cannot_be_verified_does_not_stop_gc_and_is_not_checked() {
    let f = Fixture::filled().await;
    let checked = f.check().await.unwrap().checked;
    let key = f.put_claim("task", ClaimState::Held, f.grant()).await;
    f.bucket.inner.set_stored_at(&key, T0 + 301).unwrap();
    assert_eq!(f.collected(false).await.0, 0);
    let report = f.check().await.unwrap();
    assert_eq!((report.checked, report.failures.len()), (checked, 0));
}

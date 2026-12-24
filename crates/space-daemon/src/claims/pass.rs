//! What is done for all claims every `SHARED_POLL_SECONDS`: undo creations that have failed, find
//! out what other hosts have changed, and sign this host's claims again with a new grant.

use super::{
    board::{Finished, Origin},
    intents, Claims, Failure, Judge,
};
use crate::{
    limits::{CLAIM_RECORDS_MAX, CLAIM_REPEAT_LIMIT},
    packlets::{all_done, lock, Reader},
};
use space_core::{
    claims::{may_change, ClaimDraft},
    crypto::s3_keys::CLAIMS_PREFIX,
    limits::{RECOVER_READS_MAX, SHARED_POLL_SECONDS},
    model::{ClaimName, ClaimState},
    ports::ObjectMeta,
    Result,
};
use std::{collections::BTreeSet, sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const INTERVAL: Duration = Duration::from_secs(SHARED_POLL_SECONDS);

impl Claims {
    /// Do a pass every `SHARED_POLL_SECONDS`, and when something calls for one.
    pub(crate) async fn run(&self, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.due.notified() => {}
                () = tokio::time::sleep(INTERVAL) => {}
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.pass() => {}
            }
        }
    }

    /// The store can be reached again.
    pub(crate) fn wake(&self) {
        self.due.notify_one();
    }

    /// Do everything once, unless the Space is not attached or the store cannot be reached. What
    /// fails is left for the next pass.
    pub(crate) async fn pass(&self) {
        let ended = lock(&self.attached).as_ref().map(|it| it.ended.clone());
        let Some(ended) = ended.filter(|_| self.leases.is_online()) else {
            return;
        };
        let work = async {
            let _one = self.passing.lock().await;
            self.undo_failed_creations().await;
            if let Err(err) = self.poll().await {
                debug!(error = %err, "refs/claims was not read");
            }
            self.release_abandoned().await;
            self.sign_again().await;
        };
        tokio::select! {
            () = ended.cancelled() => {}
            () = work => {}
        }
    }

    /// Release what is in the store of creations that have failed for whoever asked for them.
    pub(crate) async fn undo_failed_creations(&self) {
        let Some(source) = self.source() else {
            return;
        };
        let open = match intents::all(&source.local) {
            Ok(open) => open,
            Err(err) => {
                debug!(error = %err, "the open claims were not read");
                return;
            }
        };
        for name in open.into_keys() {
            let undone = tokio::time::timeout(super::TIMEOUT, async {
                // One that is still going on has the lock.
                let _lock = self.names.lock(&name).await;
                let judge = self.writer()?;
                self.settle_intent(&judge, &name).await
            });
            if let Ok(Err(failure)) = undone.await {
                note_failure(&name, failure);
            }
        }
    }

    /// Read what has changed in `refs/claims/`.
    async fn poll(&self) -> Result<()> {
        let Some(judge) = self.judge() else {
            return Ok(());
        };
        let version = self.board().version();
        let listed = judge.source.access.store.list(CLAIMS_PREFIX).await?;
        let mut listed = newest(listed);
        let keys: BTreeSet<String> = listed.iter().map(|meta| meta.key.clone()).collect();
        let gone = self.board().keys();
        for key in gone.iter().filter(|key| !keys.contains(*key)) {
            self.see(&judge, key, None, Origin::Listed(version));
        }
        {
            let board = self.board();
            listed.retain(|meta| board.etag(&meta.key) != Some(&meta.etag));
        }
        self.read_changed(&judge, listed, version).await
    }

    async fn read_changed(
        &self,
        judge: &Judge,
        changed: Vec<ObjectMeta>,
        version: u64,
    ) -> Result<()> {
        let unread = Mutex::new(changed);
        let claims = judge.manager();
        let read_all = || async {
            loop {
                let next = lock(&unread).pop();
                let Some(meta) = next else {
                    return Ok(());
                };
                if let Some(found) = claims.read_listed(&meta).await? {
                    self.see(judge, &meta.key, Some(found), Origin::Listed(version));
                }
            }
        };
        let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_all()) });
        all_done(readers.collect()).await?;
        assert!(lock(&unread).is_empty());
        Ok(())
    }

    /// Release claims that were created for a caller that has gone and has not asked again.
    async fn release_abandoned(&self) {
        let now = self.clock.moment();
        let untold = lock(&self.board).untold_since(CLAIM_REPEAT_LIMIT, now);
        for (name, finished) in untold {
            let Finished::Created(number) = finished else {
                lock(&self.board).forget_outcome(&name, finished);
                continue;
            };
            let is_there = {
                let board = self.board();
                let shown = board.by_name(&name);
                shown.is_some_and(|shown| shown.number == number)
            };
            if !is_there {
                lock(&self.board).forget_outcome(&name, finished);
                continue;
            }
            let released = tokio::time::timeout(super::TIMEOUT, self.release_claim(&name));
            if matches!(released.await, Ok(Ok(_))) {
                warn!(claim = %name, "released a claim that nobody waited for");
                lock(&self.board).forget_outcome(&name, Finished::Released);
            }
        }
    }

    /// Sign the claims of this host again that were signed with another grant than it has now, so
    /// that they last as long as the new one.
    async fn sign_again(&self) {
        let Some(judge) = self.judge() else {
            return;
        };
        let (own, grant) = (&judge.source.endpoint, &judge.source.grant);
        let names: Vec<ClaimName> = {
            let board = self.board();
            let old = board.shown().filter(|shown| {
                let record = shown.record;
                record.author_endpoint == *own
                    && record.grant != *grant
                    && may_change(grant, record.workspace.as_ref())
            });
            old.map(|shown| shown.record.name.clone()).collect()
        };
        for name in names {
            let signed = tokio::time::timeout(super::TIMEOUT, self.sign_one_again(&name));
            if let Ok(Err(failure)) = signed.await {
                note_failure(&name, failure);
            }
        }
    }

    async fn sign_one_again(&self, name: &ClaimName) -> std::result::Result<(), Failure> {
        let _lock = self.names.lock(name).await;
        let judge = self.writer()?;
        let time = judge.manager().time().await?;
        let (stored, content, workspace) = {
            let board = self.board();
            let Some(shown) = board.by_name(name) else {
                return Ok(());
            };
            if shown.record.author_endpoint != judge.source.endpoint {
                return Ok(());
            }
            let workspace = shown.record.workspace.clone();
            (shown.stored.clone(), shown.content.to_vec(), workspace)
        };
        let draft = ClaimDraft {
            name,
            workspace: workspace.as_ref(),
            state: ClaimState::Held,
            content: &content,
        };
        let signed = judge.replace(&draft, Some(&stored), time, |_| Ok(()));
        let signed = signed.await?;
        assert!(signed.record.is_some());
        let key = space_core::crypto::s3_keys::claim(&judge.source.keys, name);
        self.see(&judge, &key, Some(signed), Origin::Changed);
        Ok(())
    }
}

/// The `CLAIM_RECORDS_MAX` objects that were stored last.
pub(super) fn newest(mut listed: Vec<ObjectMeta>) -> Vec<ObjectMeta> {
    if listed.len() > CLAIM_RECORDS_MAX {
        warn!(
            records = listed.len(),
            max = CLAIM_RECORDS_MAX,
            "shared/claims shows only the claims that were stored last"
        );
        listed.sort_unstable_by_key(|meta| std::cmp::Reverse(meta.stored_at_unix));
        listed.truncate(CLAIM_RECORDS_MAX);
    }
    assert!(listed.len() <= CLAIM_RECORDS_MAX);
    listed
}

fn note_failure(name: &ClaimName, failure: Failure) {
    match failure {
        Failure::Refused(refusal) => debug!(claim = %name, ?refusal, "left as it is"),
        Failure::Error(err) => debug!(claim = %name, error = %err, "left for the next pass"),
    }
}

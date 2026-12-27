//! Bounded waits for what AWS has accepted and does not show everywhere yet.

use crate::{ec2::has_code, AwsPluginError, Result};
use aws_sdk_ec2::error::{ProvideErrorMetadata, SdkError};
use kleya_core::util::wait_or_cancel;
use std::{future::Future, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Pause between two attempts.
const PAUSE: Duration = Duration::from_secs(2);

/// How long to try again, and who can end that.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience<'a> {
    deadline: Instant,
    cancel: &'a CancellationToken,
}

impl<'a> Patience<'a> {
    /// Try again for `seconds` from now.
    pub fn of(seconds: u64, cancel: &'a CancellationToken) -> Self {
        assert!(seconds > 0, "one attempt needs no patience");
        let deadline = Instant::now() + Duration::from_secs(seconds);
        Self { deadline, cancel }
    }

    /// Pause before another attempt. Returns `false` if the time is over.
    ///
    /// The last attempt is made exactly at the end of the time.
    pub async fn again(&self) -> Result<bool> {
        let cancelled = || AwsPluginError::Cancelled("interrupted while waiting for AWS".into());
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        if wait_or_cancel(left.min(PAUSE), Some(self.cancel)).await {
            return Err(cancelled());
        }
        Ok(true)
    }

    /// Repeat `call` while it fails with one of `unseen`, the codes that mean "not visible yet".
    ///
    /// The inner result is that of the last attempt.
    pub async fn persist<T, E, R, F>(
        &self,
        unseen: &[&str],
        mut call: impl FnMut() -> F,
    ) -> Result<Result<T, SdkError<E, R>>>
    where
        E: ProvideErrorMetadata,
        F: Future<Output = Result<T, SdkError<E, R>>>,
    {
        loop {
            let result = call().await;
            let early = |err: &SdkError<E, R>| unseen.iter().any(|code| has_code(err, code));
            if !result.as_ref().is_err_and(early) || !self.again().await? {
                return Ok(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_last_attempt_is_made_when_the_time_is_over() {
        for (visible, seen) in [(0, true), (59, true), (60, true), (61, false)] {
            let cancel = CancellationToken::new();
            let start = Instant::now();
            let patience = Patience::of(60, &cancel);
            let found = loop {
                if start.elapsed().as_secs() >= visible {
                    break true;
                }
                if !patience.again().await.unwrap() {
                    break false;
                }
            };
            assert_eq!(found, seen, "visible after {visible} s");
            assert!(start.elapsed().as_secs() <= 60);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancellation_ends_the_wait() {
        let cancel = CancellationToken::new();
        let patience = Patience::of(60, &cancel);
        let start = Instant::now();
        let (waited, ()) = tokio::join!(patience.again(), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        });
        assert!(matches!(waited, Err(AwsPluginError::Cancelled(_))));
        assert_eq!(start.elapsed().as_secs(), 1);
        assert!(patience.again().await.is_err());
    }
}

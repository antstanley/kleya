//! Time limits for transfers: a slow one is allowed to go on, one that has stopped is not.

use std::{future::Future, pin::pin, time::Duration};
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};

/// Tells whoever waits for a transfer that bytes have arrived.
#[derive(Debug, Default)]
pub struct Progress(Notify);

impl Progress {
    /// Note that bytes have arrived.
    pub fn advanced(&self) {
        self.0.notify_one();
    }

    /// Wait until bytes have arrived since this was called last. Several arrivals may count as
    /// one.
    pub async fn arrived(&self) {
        self.0.notified().await;
    }

    /// Wait for `transfer`, which reports its progress here. Returns `None`, and drops it, once
    /// nothing has arrived for `idle`, or if it has not ended after `total`.
    pub async fn limit<T>(
        &self,
        idle: Duration,
        total: Duration,
        transfer: impl Future<Output = T>,
    ) -> Option<T> {
        assert!(!idle.is_zero() && idle <= total);
        let mut transfer = pin!(transfer);
        let watched = async {
            loop {
                tokio::select! {
                    biased;
                    ended = &mut transfer => return Some(ended),
                    () = self.arrived() => {}
                    () = sleep(idle) => return None,
                }
            }
        };
        timeout(total, watched).await.ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    const IDLE: Duration = Duration::from_secs(5);
    const TOTAL: Duration = Duration::from_secs(30);

    /// Transfer that reports `steps` times, each after `pause`, and then ends after another one.
    async fn run(steps: u32, pause: Duration) -> (Option<u32>, Duration) {
        let progress = Progress::default();
        let transfer = async {
            for _ in 0..steps {
                sleep(pause).await;
                progress.advanced();
            }
            sleep(pause).await;
            steps
        };
        let started = Instant::now();
        let ended = progress.limit(IDLE, TOTAL, transfer).await;
        (ended, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_transfer_may_last_as_long_as_it_advances() {
        let ms = Duration::from_millis(1);
        let short = IDLE.saturating_sub(ms);
        assert_eq!(run(0, short).await, (Some(0), short));
        assert_eq!(run(0, IDLE + ms).await, (None, IDLE));
        assert_eq!(run(4, short).await, (Some(4), 5 * short));
        assert_eq!(run(4, IDLE + ms).await, (None, IDLE));
    }

    #[tokio::test(start_paused = true)]
    async fn no_transfer_lasts_for_ever() {
        let second = Duration::from_secs(1);
        assert_eq!(run(28, second).await, (Some(28), 29 * second));
        assert_eq!(run(30, second).await, (None, TOTAL));
    }
}

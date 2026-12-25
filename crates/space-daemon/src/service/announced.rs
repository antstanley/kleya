//! What a host does when a peer announces that it has stored something.
//!
//! An announcement says only that there may be something new. What it is, each follower reads from
//! the bucket, as it does without announcements every `SHARED_POLL_SECONDS`.

use super::SpaceDaemon;
use crate::limits::ANNOUNCEMENT_GAP;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl SpaceDaemon {
    /// Have everything looked at that other hosts change, whenever a peer announces something,
    /// until `shutdown`.
    pub(crate) async fn follow_announcements(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = self.content.announced().notified() => self.look_now(),
            }
            // Many hosts can announce something at the same time.
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(ANNOUNCEMENT_GAP) => {}
            }
        }
    }

    /// Wake everything that polls the bucket for the changes of other hosts.
    fn look_now(&self) {
        self.contributions.wanted.notify_one();
        self.publications.ask();
        self.claims.wake();
    }
}

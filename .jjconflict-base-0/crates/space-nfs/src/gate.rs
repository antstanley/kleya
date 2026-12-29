//! Port through which whoever checks the leases stops writes to a workspace for a while.
//!
//! This is apart from [`crate::SpaceVfs::fence_workspace`], which a workspace that was taken by
//! another host never leaves under the same lease. A stop at this gate ends by itself.

use space_core::model::WorkspaceName;
use tokio::sync::watch;

/// Whether a held workspace takes changes now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    /// It does.
    Allowed,
    /// It may again in a moment. The client is to repeat the change, or waits for the reply.
    Held,
    /// It does not until its lease has been checked: `NFS3ERR_ROFS`.
    Refused,
}

/// Decides on changes to the workspaces that this host holds.
pub trait LeaseGate: Send + Sync {
    /// Whether `workspace` takes changes now. It is asked before every change, under the lock
    /// that orders them, so it has to answer at once.
    fn writes(&self, workspace: &WorkspaceName) -> Writes;

    /// Whether [`Writes::Held`] is the answer for any workspace. It is true before the first such
    /// answer is given, and soon false again.
    fn holds(&self) -> watch::Receiver<bool>;
}

/// Wait until nothing is held, for a change that was refused with `NFS3ERR_JUKEBOX` since `holds`
/// was last looked at. Returns whether a hold can have been the reason.
pub(crate) async fn hold_has_ended(holds: &mut watch::Receiver<bool>) -> bool {
    // An error means that the gate is gone, and that nothing will change any more.
    let is_held = *holds.borrow();
    let had_one = is_held || holds.has_changed().unwrap_or(false);
    had_one && holds.wait_for(|held| !held).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_a_hold_since_the_last_look_is_waited_for() {
        let (sender, mut holds) = watch::channel(false);
        assert!(!hold_has_ended(&mut holds).await, "there was none");

        // It began and ended meanwhile.
        sender.send_replace(true);
        sender.send_replace(false);
        assert!(hold_has_ended(&mut holds).await);
        assert!(!hold_has_ended(&mut holds).await, "it was seen already");

        sender.send_replace(true);
        let limit = std::time::Duration::from_secs(1);
        let waited = tokio::time::timeout(limit, hold_has_ended(&mut holds)).await;
        assert!(waited.is_err(), "it has not ended");
        sender.send_replace(false);
        assert!(hold_has_ended(&mut holds).await);

        sender.send_replace(true);
        drop(sender);
        assert!(!hold_has_ended(&mut holds).await);
    }
}

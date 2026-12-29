//! What this host still has to tell its peers.
//!
//! Whoever stores something only leaves the announcement here, and goes on. A peer that takes
//! long to read therefore delays neither a flush nor a publication.

use crate::packlets::lock;
use space_core::model::{ControlFrame, SliceKind, WorkspaceName};
use std::sync::Mutex;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify};

/// Announcements that are not sent yet: the newest about each subject, the oldest first.
#[derive(Default)]
pub struct Announcements {
    waiting: Mutex<Vec<ControlFrame>>,
    wanted: Notify,
    turn: AsyncMutex<()>,
}

/// What an announcement is about. Peers read the store whatever it says, so they need only the
/// newest one about the same thing. This also limits how many can wait.
fn subject(frame: &ControlFrame) -> (u8, Option<SliceKind>, Option<&WorkspaceName>) {
    match frame {
        ControlFrame::AnnounceSnapshot {
            slice, workspace, ..
        } => (0, Some(*slice), workspace.as_ref()),
        ControlFrame::AnnounceOpHeads { .. } => (1, None, None),
        ControlFrame::AnnounceCredentials { .. } => (2, None, None),
        ControlFrame::RevokeCredentials { .. } => (3, None, None),
    }
}

impl Announcements {
    /// Leave `frame` to whoever sends the announcements. Never waits.
    pub fn add(&self, frame: ControlFrame) {
        let mut waiting = lock(&self.waiting);
        waiting.retain(|other| subject(other) != subject(&frame));
        waiting.push(frame);
        drop(waiting);
        self.wanted.notify_one();
    }

    /// Notified when there is something to send.
    pub const fn wanted(&self) -> &Notify {
        &self.wanted
    }

    /// Held by whoever sends them. What was taken before is sent once this is free.
    pub async fn turn(&self) -> AsyncMutexGuard<'_, ()> {
        self.turn.lock().await
    }

    /// Take the oldest announcement.
    pub fn take(&self) -> Option<ControlFrame> {
        let mut waiting = lock(&self.waiting);
        (!waiting.is_empty()).then(|| waiting.remove(0))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::Blake3Digest;

    fn snapshot(slice: SliceKind, workspace: Option<&str>, seq: u64) -> ControlFrame {
        ControlFrame::AnnounceSnapshot {
            slice,
            workspace: workspace.map(|name| WorkspaceName::new(name).unwrap()),
            epoch: u64::from(workspace.is_some()),
            seq,
            snapshot_b3: Blake3Digest::hash(&seq.to_le_bytes()),
            inline_small_tree: None,
        }
    }

    #[tokio::test]
    async fn only_the_newest_about_each_subject_waits() {
        let announcements = Announcements::default();
        assert_eq!(announcements.take(), None);
        let heads = |added| ControlFrame::AnnounceOpHeads {
            added,
            removed: vec![],
        };
        let one = |seq| snapshot(SliceKind::LeasedWorkspace, Some("agent-1"), seq);
        let other = snapshot(SliceKind::LeasedWorkspace, Some("agent-2"), 1);
        let coord = |seq| snapshot(SliceKind::Coord, None, seq);
        let union = snapshot(SliceKind::UnionCas, None, 1);
        let id = space_core::model::OpId::new("ab".repeat(64)).unwrap();
        for frame in [
            one(1),
            coord(1),
            heads(vec![]),
            other.clone(),
            union.clone(),
        ] {
            announcements.add(frame);
        }
        for frame in [heads(vec![id.clone()]), coord(2), one(2)] {
            announcements.add(frame);
        }
        announcements.wanted().notified().await;
        for expected in [other, union, heads(vec![id]), coord(2), one(2)] {
            assert_eq!(announcements.take(), Some(expected));
        }
        assert_eq!(announcements.take(), None);
    }
}

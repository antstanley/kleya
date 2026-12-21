//! Local content served to peers, peer control-frame log, and `jj` `op_heads` OR-Set state.

use crate::{limits::CONTROL_LOG_MAX, wire::ContentSource};
use space_core::{
    limits::SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    model::{Blake3Digest, ControlFrame, IrohEndpointId, OpId},
    vcs::OpHeadsReconciler,
    Result, SpaceError,
};
use space_nfs::EncryptedLocalStore;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, PoisonError, RwLock},
};

/// Content-addressed chunks (encrypted `NVMe` cache) and sealed snapshots served to peers.
#[derive(Default)]
pub struct ContentStore {
    local: RwLock<Option<Arc<EncryptedLocalStore>>>,
    snapshots: Mutex<BTreeMap<Blake3Digest, Vec<u8>>>,
    control_log: Mutex<VecDeque<(IrohEndpointId, ControlFrame)>>,
    revoked_generation: Mutex<Option<u64>>,
    op_heads: Mutex<OpHeadsReconciler>,
}

impl ContentStore {
    /// Create an empty content store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach (or detach) the encrypted local store backing chunk lookups.
    pub fn set_local(&self, local: Option<Arc<EncryptedLocalStore>>) {
        *self.local.write().unwrap_or_else(PoisonError::into_inner) = local;
    }

    fn local(&self) -> Option<Arc<EncryptedLocalStore>> {
        self.local
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Seal `bytes` into the encrypted local chunk cache and return its `BLAKE3` digest.
    pub fn publish_chunk(&self, bytes: &[u8]) -> Result<Blake3Digest> {
        let local = self.local().ok_or_else(|| SpaceError::Validation {
            reason: "space is not attached; no local chunk store".into(),
        })?;
        let digest = Blake3Digest::hash(bytes);
        local.put_cached_chunk(&digest, bytes)?;
        Ok(digest)
    }

    /// Retain a sealed `.snap` object for `FETCH_SNAPSHOT` (bounded to 64 MiB total).
    pub fn publish_snapshot(&self, bytes: Vec<u8>) -> Result<Blake3Digest> {
        let digest = Blake3Digest::hash(&bytes);
        let mut map = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let total: usize = map.values().map(Vec::len).sum::<usize>() + bytes.len();
        if total > SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "retained snapshots",
                bytes: total,
                max: SNAPSHOT_DECOMPRESSED_BYTES_MAX,
            });
        }
        map.insert(digest, bytes);
        Ok(digest)
    }

    /// Drop every retained snapshot and detach the local store (unmount / revoke).
    pub fn clear(&self) {
        self.set_local(None);
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Record an authenticated peer control frame, applying `op_heads` and revocations.
    pub fn record_control(&self, peer: IrohEndpointId, frame: ControlFrame) {
        match &frame {
            ControlFrame::AnnounceOpHeads { added, removed } => {
                self.op_heads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .apply_delta(added.iter().cloned(), removed.iter().cloned());
            }
            ControlFrame::RevokeCredentials { generation } => {
                let mut revoked = self
                    .revoked_generation
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *revoked = Some(revoked.map_or(*generation, |g| g.max(*generation)));
            }
            ControlFrame::AnnounceSnapshot { .. } | ControlFrame::AnnounceCredentials { .. } => {}
        }
        let mut log = self
            .control_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if log.len() >= CONTROL_LOG_MAX {
            log.pop_front();
        }
        log.push_back((peer, frame));
    }

    /// Snapshot of recently received peer control frames (oldest first).
    #[must_use]
    pub fn control_log(&self) -> Vec<(IrohEndpointId, ControlFrame)> {
        self.control_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Highest credential generation revoked by an authenticated peer, if any.
    #[must_use]
    pub fn revoked_generation(&self) -> Option<u64> {
        *self
            .revoked_generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a local `jj` operation head (and the heads it supersedes).
    pub fn observe_local_op_heads(&self, added: &[OpId], removed: &[OpId]) {
        self.op_heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply_delta(added.iter().cloned(), removed.iter().cloned());
    }

    /// Current OR-Set active `jj` operation heads.
    #[must_use]
    pub fn op_heads(&self) -> BTreeSet<OpId> {
        self.op_heads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_heads()
    }
}

#[async_trait::async_trait]
impl ContentSource for ContentStore {
    async fn chunk(&self, digest: &Blake3Digest) -> Option<Vec<u8>> {
        let local = self.local()?;
        local.get_cached_chunk(digest).ok().flatten()
    }

    async fn snapshot(&self, digest: &Blake3Digest) -> Option<Vec<u8>> {
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(digest)
            .cloned()
    }
}

//! Local content served to peers, zeroizing active credentials, peer control-frame log,
//! and `jj` `op_heads` OR-Set state.

use crate::{limits::CONTROL_LOG_MAX, wire::ContentSource};
use space_core::{
    limits::SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    model::{
        Blake3Digest, ControlFrame, GrantRole, IrohEndpointId, OpId, SliceKind, SpaceGrant,
        WorkspaceName,
    },
    vcs::OpHeadsReconciler,
    Result, SpaceError,
};
use space_nfs::{ChunkOrigin, EncryptedLocalStore};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, PoisonError, RwLock},
};
use zeroize::Zeroize;

/// In-memory decrypted session credentials whose keys and secret values are zeroized on drop.
struct ActiveCreds {
    generation: u64,
    expires: u64,
    values: BTreeMap<String, String>,
}

impl Drop for ActiveCreds {
    fn drop(&mut self) {
        let entries: Vec<(String, String)> = std::mem::take(&mut self.values).into_iter().collect();
        for (mut key, mut val) in entries {
            key.zeroize();
            val.zeroize();
        }
        self.generation = 0;
        self.expires = 0;
    }
}

/// Content-addressed chunks (encrypted `NVMe` cache), sealed snapshots, zeroizing credentials,
/// and peer control-frame state.
#[derive(Default)]
pub struct ContentStore {
    local: RwLock<Option<Arc<EncryptedLocalStore>>>,
    /// The newest sealed snapshot of each workspace that was flushed here.
    snapshots: Mutex<BTreeMap<WorkspaceName, (Blake3Digest, Vec<u8>)>>,
    creds: Mutex<Option<ActiveCreds>>,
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
        local.put_cached_chunk(&digest, bytes, ChunkOrigin::Read)?;
        Ok(digest)
    }

    /// Retain the newest sealed `.snap` of a workspace for peer `FETCH_SNAPSHOT` streams, in place
    /// of the one before. Peers that find none here read it from the bucket, so one that takes too
    /// much memory with the others is not kept.
    pub fn publish_snapshot(&self, workspace: &WorkspaceName, bytes: Vec<u8>) -> Blake3Digest {
        let digest = Blake3Digest::hash(&bytes);
        let mut newest = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        newest.remove(workspace);
        let others: usize = newest.values().map(|(_, bytes)| bytes.len()).sum();
        if others.saturating_add(bytes.len()) <= SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            newest.insert(workspace.clone(), (digest, bytes));
        }
        digest
    }

    /// Install decrypted session credentials into memory unless `generation` was already revoked.
    pub fn install_creds(
        &self,
        generation: u64,
        expires: u64,
        mut values: BTreeMap<String, String>,
    ) -> Result<()> {
        let revoked = *self
            .revoked_generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if revoked.is_some_and(|rev| generation <= rev) {
            for (_, mut v) in std::mem::take(&mut values) {
                v.zeroize();
            }
            return Err(SpaceError::Unauthorized {
                reason: format!("credential generation {generation} is revoked"),
            });
        }
        *self.creds.lock().unwrap_or_else(PoisonError::into_inner) = Some(ActiveCreds {
            generation,
            expires,
            values,
        });
        Ok(())
    }

    /// Immediately drop & zeroize active credentials locally, advance `revoked_generation`,
    /// and record the local revocation frame.
    pub fn revoke_local_creds(&self, host_endpoint: IrohEndpointId) -> u64 {
        let removed_gen = self
            .creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map(|c| c.generation);
        let generation = {
            let mut revoked = self
                .revoked_generation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let next = removed_gen.unwrap_or_else(|| revoked.unwrap_or(0).saturating_add(1));
            *revoked = Some(revoked.map_or(next, |g| g.max(next)));
            next
        };
        self.push_control_log(
            host_endpoint,
            ControlFrame::RevokeCredentials { generation },
        );
        generation
    }

    /// Return currently valid, non-revoked credential values at `now_unix`, immediately
    /// zeroizing any expired or revoked in-memory packet.
    #[must_use]
    pub fn active_creds_values(&self, now_unix: u64) -> BTreeMap<String, String> {
        let revoked = *self
            .revoked_generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(creds) = guard.as_ref() else {
            return BTreeMap::new();
        };
        if now_unix >= creds.expires || revoked.is_some_and(|rev| creds.generation <= rev) {
            let _ = guard.take();
            return BTreeMap::new();
        }
        creds.values.clone()
    }

    /// Whether an unrevoked credential packet is currently resident in memory.
    #[must_use]
    pub fn has_active_creds(&self) -> bool {
        self.creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Drop every retained snapshot, detach the local store, and zeroize active credentials.
    pub fn clear(&self) {
        self.set_local(None);
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let _ = self
            .creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    fn authorize_peer_control(peer_grant: &SpaceGrant, frame: &ControlFrame) -> Result<()> {
        if peer_grant.role != GrantRole::Writer {
            return Err(SpaceError::Unauthorized {
                reason: "reader SpaceGrant is not authorized to broadcast ControlFrames".into(),
            });
        }
        match frame {
            ControlFrame::AnnounceSnapshot {
                slice: SliceKind::LeasedWorkspace,
                workspace: Some(ws),
                ..
            } => {
                if !peer_grant.allows_workspace_write(ws) {
                    return Err(SpaceError::Unauthorized {
                        reason: format!("peer SpaceGrant is not authorized for workspace '{ws}'"),
                    });
                }
            }
            ControlFrame::AnnounceCredentials { .. } | ControlFrame::RevokeCredentials { .. } => {
                if !peer_grant.workspaces.is_empty() {
                    return Err(SpaceError::Unauthorized {
                        reason:
                            "workspace-scoped SpaceGrant is not authorized to manage credentials"
                                .into(),
                    });
                }
            }
            ControlFrame::AnnounceSnapshot { .. } | ControlFrame::AnnounceOpHeads { .. } => {}
        }
        Ok(())
    }

    fn push_control_log(&self, peer: IrohEndpointId, frame: ControlFrame) {
        let mut log = self
            .control_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if log.len() >= CONTROL_LOG_MAX {
            log.pop_front();
        }
        log.push_back((peer, frame));
    }

    /// Authorize and record an authenticated peer control frame, applying `op_heads` and
    /// immediately zeroizing active in-memory credentials on `RevokeCredentials`.
    pub fn record_control(&self, peer_grant: &SpaceGrant, frame: ControlFrame) -> Result<()> {
        Self::authorize_peer_control(peer_grant, &frame)?;
        match &frame {
            ControlFrame::AnnounceOpHeads { added, removed } => {
                self.op_heads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .apply_delta(added.iter().cloned(), removed.iter().cloned());
            }
            ControlFrame::RevokeCredentials { generation } => {
                {
                    let mut revoked = self
                        .revoked_generation
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *revoked = Some(revoked.map_or(*generation, |g| g.max(*generation)));
                }
                let mut creds_guard = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
                if creds_guard
                    .as_ref()
                    .is_some_and(|c| c.generation <= *generation)
                {
                    // Immediately drop and zeroize the in-memory credential packet.
                    let _ = creds_guard.take();
                }
            }
            ControlFrame::AnnounceSnapshot { .. } | ControlFrame::AnnounceCredentials { .. } => {}
        }
        self.push_control_log(peer_grant.member, frame);
        Ok(())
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
        let newest = self.snapshots.lock();
        let newest = newest.unwrap_or_else(PoisonError::into_inner);
        let mut found = newest.values().filter(|(of, _)| of == digest);
        found.next().map(|(_, bytes)| bytes.clone())
    }
}

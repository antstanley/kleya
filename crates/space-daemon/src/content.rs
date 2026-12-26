//! Local content served to peers, zeroizing active credentials, and peer control-frame log.

use crate::{limits::CONTROL_LOG_MAX, wire::ContentSource};
use space_core::{
    limits::SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    model::{
        Blake3Digest, ControlFrame, GrantRole, IrohEndpointId, SliceKind, SpaceGrant, WorkspaceName,
    },
    Result, SpaceError,
};
use space_nfs::{ChunkOrigin, EncryptedLocalStore};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock},
};
use tokio::sync::Notify;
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

/// Sealed objects of the newest snapshot of a workspace, in the order in which they are needed.
struct KeptSnapshot {
    workspace: WorkspaceName,
    objects: Vec<(Blake3Digest, Vec<u8>)>,
}

impl KeptSnapshot {
    fn size(&self) -> usize {
        self.objects.iter().map(|(_, bytes)| bytes.len()).sum()
    }
}

/// Content-addressed chunks (encrypted `NVMe` cache), sealed snapshots, zeroizing credentials,
/// and peer control-frame state.
#[derive(Default)]
pub struct ContentStore {
    local: RwLock<Option<Arc<EncryptedLocalStore>>>,
    /// The newest snapshots that were stored or read here, the one that came last at the end.
    snapshots: Mutex<VecDeque<KeptSnapshot>>,
    creds: Mutex<Option<ActiveCreds>>,
    control_log: Mutex<VecDeque<(IrohEndpointId, ControlFrame)>>,
    revoked_generation: Mutex<Option<u64>>,
    /// Notified when a peer has stored something new.
    announced: Arc<Notify>,
}

impl ContentStore {
    /// Create an empty content store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Notified when a peer says that it has stored a snapshot or operation heads. What it has
    /// stored is read from the bucket, and not taken from the peer.
    #[must_use]
    pub const fn announced(&self) -> &Arc<Notify> {
        &self.announced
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

    /// Retain a sealed `.snap` of a workspace that has no other parts. See
    /// [`Self::keep_snapshot`].
    pub fn publish_snapshot(&self, workspace: &WorkspaceName, bytes: Vec<u8>) -> Blake3Digest {
        let digest = Blake3Digest::hash(&bytes);
        self.keep_snapshot(workspace, &[digest], BTreeMap::from([(digest, bytes)]));
        digest
    }

    /// Retain the newest snapshot of a workspace in place of the one before, for peer
    /// `FETCH_SNAPSHOT` streams and because the next one has most of its parts.
    ///
    /// `objects` are the digests of the snapshot and its parts, what is needed most first. They are
    /// taken from `new`, or from what is kept of the workspace. Whoever finds one missing reads it
    /// from the bucket. So if all of them take too much memory, the last ones are not kept, and
    /// then the snapshots of other workspaces that were not used for longest.
    pub(crate) fn keep_snapshot(
        &self,
        workspace: &WorkspaceName,
        objects: &[Blake3Digest],
        mut new: BTreeMap<Blake3Digest, Vec<u8>>,
    ) {
        let mut kept = self.lock_snapshots();
        let before = kept.iter().position(|it| it.workspace == *workspace);
        let before = before.and_then(|at| kept.remove(at));
        for (digest, bytes) in before.into_iter().flat_map(|before| before.objects) {
            new.entry(digest).or_insert(bytes);
        }
        let objects = objects.iter();
        let objects = objects.filter_map(|digest| new.remove_entry(digest));
        let mut newest = KeptSnapshot {
            workspace: workspace.clone(),
            objects: objects.collect(),
        };
        while newest.size() > SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            newest.objects.pop();
        }
        kept.push_back(newest);
        while kept.iter().map(KeptSnapshot::size).sum::<usize>() > SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            kept.pop_front();
        }
        assert!(kept.back().is_some_and(|it| it.workspace == *workspace));
    }

    /// A sealed `.snap` that is kept in memory.
    #[must_use]
    pub fn kept_snapshot(&self, digest: &Blake3Digest) -> Option<Vec<u8>> {
        let kept = self.lock_snapshots();
        let mut objects = kept.iter().flat_map(|it| &it.objects);
        let found = objects.find(|(of, _)| of == digest);
        found.map(|(_, bytes)| bytes.clone())
    }

    /// Drop every retained snapshot, as if none had fitted into the memory.
    pub fn forget_snapshots(&self) {
        self.lock_snapshots().clear();
    }

    fn lock_snapshots(&self) -> MutexGuard<'_, VecDeque<KeptSnapshot>> {
        let kept = self.snapshots.lock();
        kept.unwrap_or_else(PoisonError::into_inner)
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

    /// Wipe the packet in memory once its time is over.
    pub fn wipe_expired_creds(&self, now_unix: u64) {
        let mut guard = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = guard.take_if(|creds| now_unix >= creds.expires);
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
        self.lock_snapshots().clear();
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

    /// Authorize and record an authenticated peer control frame, and
    /// immediately zeroize active in-memory credentials on `RevokeCredentials`.
    pub fn record_control(&self, peer_grant: &SpaceGrant, frame: ControlFrame) -> Result<()> {
        Self::authorize_peer_control(peer_grant, &frame)?;
        match &frame {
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
            ControlFrame::AnnounceSnapshot { .. } | ControlFrame::AnnounceOpHeads { .. } => {
                self.announced.notify_one();
            }
            ControlFrame::AnnounceCredentials { .. } => {}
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
}

#[async_trait::async_trait]
impl ContentSource for ContentStore {
    async fn chunk(&self, digest: &Blake3Digest) -> Option<Vec<u8>> {
        let local = self.local()?;
        local.get_cached_chunk(digest).ok().flatten()
    }

    async fn snapshot(&self, digest: &Blake3Digest) -> Option<Vec<u8>> {
        self.kept_snapshot(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = SNAPSHOT_DECOMPRESSED_BYTES_MAX;

    fn name(workspace: &str) -> WorkspaceName {
        WorkspaceName::new(workspace).unwrap()
    }

    /// Objects of these sizes. The digests are made up.
    fn objects(first: u8, sizes: &[usize]) -> Vec<(Blake3Digest, Vec<u8>)> {
        let objects = (first..).zip(sizes);
        objects
            .map(|(n, size)| (Blake3Digest::from_bytes([n; 32]), vec![n; *size]))
            .collect()
    }

    fn keep(store: &ContentStore, workspace: &str, objects: &[(Blake3Digest, Vec<u8>)]) {
        let digests: Vec<_> = objects.iter().map(|(digest, _)| *digest).collect();
        let new = objects.iter().cloned().collect();
        store.keep_snapshot(&name(workspace), &digests, new);
    }

    fn kept(store: &ContentStore, objects: &[(Blake3Digest, Vec<u8>)]) -> Vec<bool> {
        let is_kept = |(digest, bytes): &(Blake3Digest, Vec<u8>)| {
            let found = store.kept_snapshot(digest);
            assert!(found.is_none() || found.as_ref() == Some(bytes));
            found.is_some()
        };
        objects.iter().map(is_kept).collect()
    }

    #[test]
    fn the_next_snapshot_keeps_the_parts_that_it_has_as_well() {
        let store = ContentStore::new();
        let all = objects(1, &[10, 20, 30, 40]);
        keep(&store, "a", &all[..3]);
        assert_eq!(kept(&store, &all), [true, true, true, false]);
        // The new one has a new top and the second of the parts. It is not told their bytes.
        let next = [all[3].0, all[2].0, Blake3Digest::from_bytes([9; 32])];
        store.keep_snapshot(&name("a"), &next, all[3..].iter().cloned().collect());
        assert_eq!(kept(&store, &all), [false, false, true, true]);
        store.clear();
        assert_eq!(kept(&store, &all), [false; 4]);
    }

    #[test]
    fn what_is_needed_least_is_not_kept_if_a_snapshot_is_too_large() {
        for (last, is_kept) in [(MAX - 101, true), (MAX - 100, true), (MAX - 99, false)] {
            let store = ContentStore::new();
            let all = objects(1, &[60, 40, last]);
            keep(&store, "a", &all);
            assert_eq!(kept(&store, &all), [true, true, is_kept], "{last}");
        }
    }

    #[test]
    fn the_workspace_that_was_not_used_for_longest_gives_way() {
        let store = ContentStore::new();
        let (a, b, c) = (
            objects(1, &[MAX / 2]),
            objects(2, &[MAX / 4]),
            objects(3, &[MAX / 4]),
        );
        keep(&store, "a", &a);
        keep(&store, "b", &b);
        keep(&store, "c", &c);
        assert!([&a, &b, &c].iter().all(|it| kept(&store, it) == [true]));
        // Used again, so another one is the oldest.
        keep(&store, "a", &a);
        let d = objects(4, &[1]);
        keep(&store, "d", &d);
        assert_eq!(kept(&store, &b), [false]);
        assert!([&a, &c, &d].iter().all(|it| kept(&store, it) == [true]));
    }

    /// The timer of the daemon calls this, so a value does not wait for the next program.
    #[test]
    fn credentials_are_wiped_at_their_end_without_a_question() {
        let store = ContentStore::new();
        let values = BTreeMap::from([("NPM_TOKEN".to_owned(), "example".to_owned())]);
        store.install_creds(1, 100, values).unwrap();
        store.wipe_expired_creds(99);
        assert!(store.has_active_creds());
        store.wipe_expired_creds(100);
        assert!(!store.has_active_creds());
    }
}

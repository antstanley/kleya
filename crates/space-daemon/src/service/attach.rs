//! Attaching a Space: for the first time, with a renewed grant, or after it was unmounted or
//! suspended.

use super::durable::{put_carry, restore};
use super::heartbeat::Watching;
use super::place::Place;
use super::state::{AttachedSpace, DaemonState, GrantEnd, SpaceState, SuspendedSpace};
use super::{build_object_store, not_attached, ActiveLease, CommitSigner, PresenceOf, SpaceDaemon};
use crate::{
    access::{in_time, AccessSource, Followed},
    claims::ClaimSource,
    contributions::{
        apply::{correct_config, create_repository, renew_exclude},
        earlier::copy_earlier_refs,
        excludes::link_excludes,
        Unrestored,
    },
    lease_marks::LeaseMarksFile,
    limits::{BYTES_PER_GIB, HAND_BACK_TIMEOUT},
    local_store::LocalStore,
    peers::PeerSource,
    prefix::first_in_use,
    records::read_manifest,
    snapshot_sync::{empty_workspace_digest, load_snapshot, LoadedSnapshot, SnapshotSource},
    sources::S3Access,
    store_time::SampledStore,
    wire::PeerAuth,
};
use space_core::{
    authority::AcceptedLease,
    crypto::{open_attach_subkeys, s3_keys, verify_space_grant, AttachSubkeys},
    leases::{CurrentLease, HeldLease},
    limits::CLAIM_TIMEOUT_SECONDS,
    model::{
        IrohEndpointId, LeaseMode, ReaderIdentity, RefusedWrites, SpaceConfig, SpaceGrant,
        SpaceIpcResponse, SpaceName, StoreCopyWindow, VcsMode, WorkspaceName,
        DAEMON_STOPPING_REASON,
    },
    ports::{Moment, ObjectStore},
    record_time::StoreTime,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{
    crash_point, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, LeaseGate, MountRequest,
    NameStore, NfsServer, SharedClaims, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;
use tokio::{
    sync::{MappedMutexGuard, MutexGuard},
    time::timeout,
};
use tracing::{info, warn};

/// Content of an `AttachGrant` request.
pub(super) struct AttachRequest {
    pub(super) config: SpaceConfig,
    pub(super) grant: SpaceGrant,
    pub(super) mlkem768_ciphertext_b64: String,
    pub(super) sealed_subkeys_b64: String,
    pub(super) place: Place,
    pub(super) workspace: Option<WorkspaceName>,
    pub(super) lease_mode: Option<LeaseMode>,
}

/// What a verified grant gives access to.
struct Access {
    config: SpaceConfig,
    grant: SpaceGrant,
    subkeys: AttachSubkeys,
    followed: Arc<Followed>,
    source: Arc<AccessSource>,
    settings: SpaceSettings,
    store: Arc<dyn ObjectStore>,
    host_endpoint: IrohEndpointId,
    /// `updated_at` of the presence stored with this grant.
    presence_updated_at: u64,
}

/// What `manifest.sealed` and this host's marks contribute to an attach.
struct SpaceSettings {
    /// Whether there is no manifest, so that everything else but the marks is the default.
    manifest_missing: bool,
    default_vcs: VcsMode,
    ignore: SpaceIgnore,
    store_copies: Vec<StoreCopyWindow>,
    marks: LeaseMarksFile,
}

/// The mount belongs to whoever owns the local files, which has to be the user of this daemon.
/// Some network and mapped file systems give new files to another user.
fn check_owner(owner_uid: u32, daemon_uid: u32) -> Result<()> {
    if owner_uid == daemon_uid {
        return Ok(());
    }
    Err(SpaceError::Validation {
        reason: format!(
            "files of the local store belong to uid {owner_uid} and not to uid {daemon_uid}, \
             which runs kleya-spaced; its place has to be on another file system"
        ),
    })
}

impl SpaceDaemon {
    pub(super) async fn handle_attach_grant(
        &self,
        request: AttachRequest,
    ) -> Result<SpaceIpcResponse> {
        let (place, workspace) = (request.place.clone(), request.workspace.clone());
        let lease_mode = request.lease_mode;
        self.check_place(&place).await?;
        self.settle_for_attach(&place).await?;
        let access = self.open_access(request).await?;
        // Another grant could let programs edit what this one is about to leave out.
        let _alone = self.attaching.lock().await;
        let used = async {
            // One that was before this one may have mounted the Space.
            self.check_place(&place).await?;
            if matches!(place, Place::CopiedTo(_)) {
                self.check_grant_of_copy(&access.grant).await?;
            }
            self.store_left_out(&access.grant).await?;
            Box::pin(self.use_access(access, place, workspace, lease_mode)).await
        }
        .await;
        if used.is_err() {
            self.go_on_with_grant().await;
        }
        used
    }

    /// Replace what this daemon holds of the Space by `access`, mount it and attach `workspace`.
    async fn use_access(
        &self,
        access: Access,
        place: Place,
        workspace: Option<WorkspaceName>,
        lease_mode: Option<LeaseMode>,
    ) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.enter_and_recover(access, &place).await?;
        let attached = guard.attached_mut(&self.options.space, now)?;
        if lease_mode.is_some() && attached.lease_mode != lease_mode {
            attached.lease_mode = lease_mode;
            attached.save(|_| Ok(()))?;
        }
        self.access.set_source(Some(Arc::clone(&attached.source)));
        // The record may have been read again since this grant was checked.
        if let Some(followed) = self.access.followed() {
            self.adopt(attached, followed).await?;
        }
        if !attached.has_joined {
            self.join_mesh(attached).await?;
        }
        attached.check_writable()?;
        // So that programs find the claims there that others hold.
        let limit = Duration::from_secs(CLAIM_TIMEOUT_SECONDS);
        if timeout(limit, self.claims.pass()).await.is_err() {
            warn!("the claims in the store are still being read");
        }
        // Before the mount, so that nobody works in a tree that is about to be replaced.
        let unsettled = self.take_up_workspaces(attached).await;
        drop(guard);
        for (workspace, left) in unsettled {
            self.settle_workspace(&workspace, left).await;
        }
        self.finish_attach(&place).await?;
        let mut attached = match (workspace, &place) {
            (Some(workspace), Place::CopiedTo(path)) => {
                let path = self.copy_path(path.as_deref())?;
                self.attach_copied(workspace, lease_mode, false, &path)
                    .await?
            }
            (Some(workspace), _) => self.attach_workspace(workspace, lease_mode, false).await?,
            (None, _) => self.lock_attached().await?,
        };
        self.publish_peer_presence(&mut attached).await;
        drop(attached);
        self.await_restored().await;
        // What made flushes fail may be the grant that was replaced.
        self.flushes.try_again();
        self.publications.try_again();
        Ok(SpaceIpcResponse::Ok)
    }

    /// Make `access` the current one, and go on with the files of a local copy that was left. The
    /// state is not locked while they are read.
    async fn enter_and_recover(
        &self,
        access: Access,
        place: &Place,
    ) -> Result<MutexGuard<'_, DaemonState>> {
        let mut state = self.state.lock().await;
        if state.ended || state.closing {
            if state.ended {
                withdraw_presence(&access).await;
            }
            return Err(daemon_is_stopping());
        }
        self.enter(&mut state, access, place).await?;
        if !matches!(place, Place::CopiedTo(_)) {
            return Ok(state);
        }
        let now = self.options.clock.now_unix();
        let attached = state.attached_mut(&self.options.space, now)?;
        let Some(copy) = self.find_left_copy(attached)? else {
            return Ok(state);
        };
        drop(state);
        self.recover_copy(&copy).await?;
        let state = self.state.lock().await;
        if state.closing {
            return Err(daemon_is_stopping());
        }
        Ok(state)
    }

    /// Let programs use an attached Space.
    async fn finish_attach(&self, place: &Place) -> Result<()> {
        let mut attached = self.lock_open().await?;
        let attached = &mut *attached;
        self.adopt_winners(attached).await;
        self.apply_grant_to_leases(attached)?;
        // Commits signed before the previous grant expired may still be in time.
        if let Err(err) = self.upload_attestations(attached).await {
            warn!(error = %err, "journaled commit attestations not stored yet");
        }
        if attached.nfs.is_some() {
            return Ok(());
        }
        let earlier = attached.mountpoint.as_deref();
        match self.mountpoint_for(place, earlier)? {
            Some(target) => self.mount_attached(attached, &target).await,
            None => attached.forget_mountpoint(),
        }
    }

    /// The attached Space, unless it is being torn down.
    async fn lock_open(&self) -> Result<MappedMutexGuard<'_, AttachedSpace>> {
        let state = self.state.lock().await;
        if state.closing {
            return Err(daemon_is_stopping());
        }
        self.map_attached(state)
    }

    /// Attach a workspace, or go on with one that is already held. Returns the Space with it.
    ///
    /// A workspace that is being released is waited for, and is then attached again.
    pub(super) async fn attach_workspace(
        &self,
        workspace: WorkspaceName,
        mode: Option<LeaseMode>,
        takeover: bool,
    ) -> Result<MappedMutexGuard<'_, AttachedSpace>> {
        let mut gave_way = false;
        loop {
            let mut attached = self.lock_open().await?;
            if self.flushes.is_releasing(&workspace) {
                drop(attached);
                drop(self.flushes.turn(&workspace).await);
                continue;
            }
            let attach = self.attach_workspace_locked(&mut attached, &workspace, mode, takeover);
            if attach.await? == Held::Yes {
                return Ok(attached);
            }
            drop(attached);
            if std::mem::replace(&mut gave_way, true) {
                return Err(SpaceError::Conflict {
                    reason: format!("workspace '{workspace}' changes hands; repeat the command"),
                });
            }
            // This finds the other host as well, fences the workspace and fails.
            self.flush_workspace(&workspace).await?;
        }
    }

    /// The same for a host with a local copy, which gets the files of the workspace afterwards.
    pub(super) async fn attach_copied(
        &self,
        workspace: WorkspaceName,
        mode: Option<LeaseMode>,
        takeover: bool,
        path: &Path,
    ) -> Result<MappedMutexGuard<'_, AttachedSpace>> {
        let is_new = !self.lock_open().await?.leases.contains_key(&workspace);
        self.clear_of_copy(&workspace).await?;
        let attached = self.attach_workspace(workspace.clone(), mode, takeover);
        let mut attached = attached.await?;
        self.copy_in(&mut attached, &workspace, path, is_new)
            .await?;
        Ok(attached)
    }

    /// Check a request and open what it is sealed around.
    ///
    /// This stores the presence with the new grant and only then reads the access record. The
    /// writer of a new record looks for presences before and after it stores one, so it either
    /// sees this host, or this host finds the record.
    async fn open_access(&self, request: AttachRequest) -> Result<Access> {
        let AttachRequest { config, grant, .. } = request;
        let host_endpoint = self.resolve_host_endpoint().await?;
        self.check_addressee(&config, &grant, &host_endpoint)?;
        let subkeys = self
            .with_encapsulation_key(|kem| {
                let ciphertext = &request.mlkem768_ciphertext_b64;
                open_attach_subkeys(kem, &grant, ciphertext, &request.sealed_subkeys_b64)
            })?
            .map_err(|err| match err {
                SpaceError::Crypto { .. } => SpaceError::Unauthorized {
                    reason: "the AttachGrant is not sealed for this daemon's current key; repeat \
                             the command"
                        .into(),
                },
                other => other,
            })?;
        if subkeys.root_public_key.space_id()? != config.space_id {
            return Err(SpaceError::Unauthorized {
                reason: "AttachSubkeys.root_public_key does not match SpaceId".into(),
            });
        }
        if subkeys.domain_keys.key_id != grant.key_id {
            return Err(SpaceError::Unauthorized {
                reason: "AttachSubkeys holds keys of another generation than SpaceGrant names"
                    .into(),
            });
        }
        self.check_same_space(&config).await?;
        let source = self.open_source(&config, &subkeys).await?;
        self.access.load(&source).await?;
        self.verify_new_grant(&grant, &source).await?;
        self.check_is_somewhere(&config, source.store.as_ref())
            .await?;
        let presence_updated_at = self.announce_grant(&grant, &source).await?;
        let followed = self.access.refresh(&source).await?;
        self.read_format(&source).await?;
        let subkeys = self.current_keys(&grant, subkeys, &followed)?;
        let store = Arc::clone(&source.store);
        let settings = self.load_settings(&config, &subkeys, store.as_ref()).await;
        if settings.is_err() {
            // A manifest that this host cannot read may be newer, and the user has to hear that.
            source.check_format().await?;
        }
        Ok(Access {
            settings: settings?,
            config,
            grant,
            subkeys,
            followed,
            source,
            store,
            host_endpoint,
            presence_updated_at,
        })
    }

    /// Fail before anything is read for another Space than the one this daemon holds, or by a
    /// daemon that ends.
    async fn check_same_space(&self, config: &SpaceConfig) -> Result<()> {
        let state = self.state.lock().await;
        if state.ended || state.closing {
            return Err(daemon_is_stopping());
        }
        let held = match &state.space {
            SpaceState::Attached(attached) => attached.config.space_id,
            SpaceState::Suspended(suspended) => suspended.config.space_id,
            SpaceState::Detached => {
                drop(state);
                let space_id = config.space_id;
                return self.beside(move |dir| dir.check_space(&space_id)).await;
            }
        };
        if held == config.space_id {
            Ok(())
        } else {
            Err(other_space())
        }
    }

    /// Fail for a Space of which neither the bucket nor this host has anything, before this
    /// attach stores the first thing there.
    ///
    /// In doubt the Space is attached, so that no owner is kept from work that is there.
    async fn check_is_somewhere(
        &self,
        config: &SpaceConfig,
        store: &dyn ObjectStore,
    ) -> Result<()> {
        let is_held = !matches!(self.state.lock().await.space, SpaceState::Detached);
        if is_held || self.store_dir.has_store() {
            return Ok(());
        }
        if store.get(s3_keys::manifest()).await?.is_some() {
            return Ok(());
        }
        match in_time(first_in_use(store)).await {
            Ok(None) => {}
            Ok(Some(_)) => return Ok(()),
            Err(err) => {
                warn!(error = %err, "cannot tell whether the prefix of the Space is empty");
                return Ok(());
            }
        }
        let (space, bucket) = (&config.space_name, &config.bucket);
        Err(SpaceError::Validation {
            reason: format!(
                "there is nothing of the Space '{space}' in '{}'. If it already holds work, \
                 check \"bucket\" and \"prefix\" in '{space}.json'. If its init did not finish, \
                 run: kleya space init {space} --bucket {bucket}",
                config.location()
            ),
        })
    }

    async fn open_source(
        &self,
        config: &SpaceConfig,
        subkeys: &AttachSubkeys,
    ) -> Result<Arc<AccessSource>> {
        let override_store = self.options.object_store_override.as_ref();
        let store = build_object_store(config, subkeys, override_store).await?;
        let store = SampledStore::new(store, Arc::clone(&self.store_clock));
        Ok(Arc::new(AccessSource {
            store: Arc::new(store),
            space_id: config.space_id,
            root_public_key: subkeys.root_public_key.clone(),
            keys: subkeys.domain_keys.clone(),
            format: Arc::clone(&self.format),
        }))
    }

    /// Read the format of the Space for a new attach. A host that is outdated is attached too,
    /// because it goes on with its own work.
    async fn read_format(&self, source: &AccessSource) -> Result<()> {
        source.format.load(&source.root_public_key).await?;
        match source.check_format().await {
            Err(SpaceError::Outdated(outdated)) => {
                warn!(%outdated, "this host shares nothing");
                Ok(())
            }
            checked => checked,
        }
    }

    /// Check a grant by the copy of the access record that this host has.
    ///
    /// If the copy ends the grant, the owner may not know that record. Then it is put where the
    /// owner's machines find it, and the refusal says what to do.
    async fn verify_new_grant(&self, grant: &SpaceGrant, source: &AccessSource) -> Result<()> {
        let now = self.options.clock.now_unix();
        let (id, root) = (&source.space_id, &source.root_public_key);
        let verify = |followed: &Followed| {
            verify_space_grant(grant, id, root, followed.state().revocations(), now)
        };
        let followed = self.access.followed();
        let followed = followed.ok_or_else(|| not_attached(&self.options.space))?;
        match verify(&followed) {
            Err(SpaceError::GrantRevoked { .. }) => {
                let followed = self.access.refresh(source).await?;
                followed.check_no_conflict()?;
                verify(&followed)
            }
            verified => verified,
        }
    }

    /// Store this host's presence with `grant`. The attach fails if that fails.
    async fn announce_grant(&self, grant: &SpaceGrant, source: &AccessSource) -> Result<u64> {
        let mut leased_workspaces: Vec<WorkspaceName> = {
            let state = self.state.lock().await;
            match &state.space {
                SpaceState::Attached(attached) => attached.leases.keys().cloned().collect(),
                SpaceState::Suspended(suspended) => suspended.leases.keys().cloned().collect(),
                SpaceState::Detached => Vec::new(),
            }
        };
        leased_workspaces.retain(|workspace| grant.allows_workspace_write(workspace));
        let store = source.store.as_ref();
        let time = StoreTime::sample_only(store, None).await?;
        let presence = PresenceOf {
            store,
            keys: &source.keys,
            grant,
            leased_workspaces,
        };
        self.put_presence(presence, time, None).await
    }

    /// Check a new grant by the access record as it is now, and complete its keys.
    fn current_keys(
        &self,
        grant: &SpaceGrant,
        mut subkeys: AttachSubkeys,
        followed: &Followed,
    ) -> Result<AttachSubkeys> {
        followed.check_no_conflict()?;
        let state = followed.state();
        state.admit(grant)?;
        let signing_key = self.member_signer.public_key();
        let held = &subkeys.domain_keys;
        subkeys.domain_keys = self.with_encapsulation_key(|kem| {
            state.collect_keys(held, &grant.member, signing_key, kem)
        })??;
        assert_eq!(subkeys.domain_keys.key_id, state.key_id());
        Ok(subkeys)
    }

    fn check_addressee(
        &self,
        config: &SpaceConfig,
        grant: &SpaceGrant,
        host_endpoint: &IrohEndpointId,
    ) -> Result<()> {
        if config.space_name != self.options.space {
            return Err(SpaceError::Validation {
                reason: format!(
                    "config space '{}' does not match daemon space '{}'",
                    config.space_name, self.options.space
                ),
            });
        }
        if config.space_id != grant.space_id {
            return Err(SpaceError::Validation {
                reason: "config.space_id does not match grant.space_id".into(),
            });
        }
        if grant.member != *host_endpoint {
            return Err(SpaceError::Unauthorized {
                reason: "SpaceGrant.member does not match this host's endpoint_id".into(),
            });
        }
        if grant.member_public_key != *self.member_signer.public_key() {
            return Err(SpaceError::Unauthorized {
                reason: "SpaceGrant.member_public_key does not match this daemon".into(),
            });
        }
        Ok(())
    }

    /// Read what the bucket and this host say about the Space before anything else is read.
    async fn load_settings(
        &self,
        config: &SpaceConfig,
        subkeys: &AttachSubkeys,
        store: &dyn ObjectStore,
    ) -> Result<SpaceSettings> {
        let keys = &subkeys.domain_keys;
        let marks = LeaseMarksFile::open(
            &self.options.state_dir,
            &self.options.space,
            config.space_id,
            keys,
        )?;
        let mut settings = SpaceSettings {
            manifest_missing: true,
            default_vcs: VcsMode::Git,
            ignore: SpaceIgnore::with_defaults(),
            store_copies: Vec::new(),
            marks,
        };
        if let Some(stored) = read_manifest(store, keys, &config.space_id).await? {
            settings.manifest_missing = false;
            settings.default_vcs = stored.manifest.vcs;
            settings.store_copies = stored.manifest.store_copies;
            if !stored.manifest.default_ignore.is_empty() {
                settings.ignore = SpaceIgnore::from_patterns(stored.manifest.default_ignore);
            }
        }
        Ok(settings)
    }

    /// Make `access` the current one, whatever this daemon or an earlier one holds of the Space.
    ///
    /// A first attach is mounted here, because it leaves nothing behind if that fails.
    async fn enter(&self, state: &mut DaemonState, access: Access, place: &Place) -> Result<()> {
        let attached = match &mut state.space {
            SpaceState::Attached(existing) => {
                if existing.config.space_id != access.config.space_id {
                    return Err(other_space());
                }
                return renew(existing, access);
            }
            SpaceState::Suspended(suspended) => {
                if suspended.config.space_id != access.config.space_id {
                    return Err(other_space());
                }
                if suspended.is_ending() {
                    return Err(SpaceError::Io(io::Error::other(
                        "the last grant has ended, and what programs have written before is still \
                         being stored on this host; repeat the command in a minute",
                    )));
                }
                self.resume(suspended, access).await?
            }
            SpaceState::Detached => self.attach_store(access, place).await?,
        };
        // Programs may have written to the old ones after the last deletion.
        self.host_files.give_up(attached.config.space_id, None);
        state.space = SpaceState::Attached(Box::new(attached));
        Ok(())
    }

    /// Open the local store that an earlier run has left, or attach with an empty one.
    async fn attach_store(&self, mut access: Access, place: &Place) -> Result<AttachedSpace> {
        let cache_max_bytes = self.options.cache_max_bytes_override.unwrap_or_else(|| {
            u64::from(access.config.cache_max_gib).saturating_mul(BYTES_PER_GIB)
        });
        let keys = &access.subkeys.domain_keys;
        let space_id = access.config.space_id;
        // The place, and with it the marks, may have been settled again since they were read.
        let _placing = self.placing.lock().await;
        let (state_dir, space) = (&self.options.state_dir, &self.options.space);
        access.settings.marks = LeaseMarksFile::open(state_dir, space, space_id, keys)?;
        let opened = self.store_dir.open(space_id, keys, cache_max_bytes)?;
        let local = opened.local;
        let owner = check_owner(local.store().owner_uid(), nix::unistd::geteuid().as_raw());
        if !opened.is_new {
            owner?;
            let mut suspended = self.restore_suspended(local, &access).await?;
            return self.resume(&mut suspended, access).await;
        }
        let created = match owner {
            Ok(()) => self.create_attached(access, local, place).await,
            Err(err) => Err(err),
        };
        if created.is_err() {
            if let Err(err) = self.store_dir.delete() {
                warn!(error = %err, "the new local store was not removed");
            }
        }
        created
    }

    /// Attach for the first time, with an empty local store.
    async fn create_attached(
        &self,
        access: Access,
        local: LocalStore,
        place: &Place,
    ) -> Result<AttachedSpace> {
        let vfs = self.new_vfs(&access.config.space_name, local.store())?;
        local.begin_use()?;
        let ignore = access.settings.ignore.clone();
        let mut attached = self.new_attached(access, vfs, local, ignore);
        attached.save(|_| Ok(()))?;
        if let Some(mountpoint) = self.mountpoint_for(place, None)? {
            self.mount_attached(&mut attached, &mountpoint).await?;
        }
        Ok(attached)
    }

    /// Read what an earlier run has left, which is then like a Space that this one suspended.
    async fn restore_suspended(
        &self,
        local: LocalStore,
        access: &Access,
    ) -> Result<SuspendedSpace> {
        let restored = restore(local.store());
        let restored = restored.map_err(|err| self.store_dir.unusable(&err.to_string()))?;
        let mut still_mounted = false;
        if let Some(mountpoint) = &restored.mountpoint {
            let (os_mounts, space) = (&self.options.os_mounts, &self.options.space);
            still_mounted = os_mounts.is_left_mounted(space, mountpoint).await;
        }
        let expires_at = access.grant.expires_at;
        Ok(SuspendedSpace {
            config: access.config.clone(),
            ended: GrantEnd::Expired { expires_at },
            mountpoint: restored.mountpoint,
            lease_mode: restored.lease_mode,
            local,
            leases: restored.leases,
            fenced: restored.fenced,
            ignore: restored.ignore,
            vfs: None,
            durability: None,
            nfs: None,
            still_mounted,
            settled: BTreeSet::new(),
            copy: None,
            writes_until: Instant::now(),
            refused: RefusedWrites::default(),
        })
    }

    /// Continue a suspended Space with its local edits and leases.
    ///
    /// On failure it stays suspended, and its local store stays locked.
    async fn resume(
        &self,
        suspended: &mut SuspendedSpace,
        access: Access,
    ) -> Result<AttachedSpace> {
        let local = suspended.local.clone();
        local.unlock(&access.subkeys.domain_keys)?;
        let reopened = self.reopen_local_data(suspended).await;
        let vfs = match reopened.and_then(|vfs| local.begin_use().map(|()| vfs)) {
            Ok(vfs) => vfs,
            Err(err) => {
                local.store().lock();
                return Err(err);
            }
        };
        let ignore = access.settings.ignore.clone();
        let mut attached = self.new_attached(access, vfs, local, suspended.ignore.clone());
        attached.mountpoint = suspended.mountpoint.take();
        attached.lease_mode = suspended.lease_mode;
        attached.leases = std::mem::take(&mut suspended.leases);
        attached.fenced = std::mem::take(&mut suspended.fenced);
        if let Err(err) = attached.use_ignore(ignore) {
            suspended.mountpoint = attached.mountpoint;
            suspended.leases = attached.leases;
            suspended.fenced = attached.fenced;
            attached.local.store().lock();
            return Err(err);
        }
        attached.sync_watch();
        info!(
            space = %attached.config.space_name,
            workspaces = attached.leases.len(),
            "resumed the suspended Space"
        );
        Ok(attached)
    }

    /// Clear away what is left of the last mount, and read the unlocked local store.
    async fn reopen_local_data(&self, suspended: &mut SuspendedSpace) -> Result<Arc<SpaceVfs>> {
        if let Some(mountpoint) = suspended.mountpoint.as_ref() {
            if suspended.still_mounted {
                self.force_unmount(mountpoint, suspended.nfs.as_ref())
                    .await?;
                suspended.still_mounted = false;
            }
        }
        let vfs = self.new_vfs(&suspended.config.space_name, suspended.local.store())?;
        if let Some(server) = suspended.nfs.take() {
            server.shutdown().await;
        }
        assert!(suspended.nfs.is_none() && !suspended.still_mounted);
        Ok(vfs)
    }

    fn new_vfs(
        &self,
        space: &SpaceName,
        store: &Arc<EncryptedLocalStore>,
    ) -> Result<Arc<SpaceVfs>> {
        let hydrator: Arc<dyn ChunkHydrator> = Arc::clone(&self.hydrator) as Arc<dyn ChunkHydrator>;
        let policy = ColdReadPolicy::default();
        let vfs = SpaceVfs::new(space.clone(), Arc::clone(store), hydrator, policy)?;
        let (edits, areas) = (&self.flushes.wanted, self.publications.wanted());
        vfs.signal_edits(Arc::clone(edits), Arc::clone(areas));
        let gate: Arc<dyn LeaseGate> = Arc::clone(&self.leases) as Arc<dyn LeaseGate>;
        let claims: Arc<dyn SharedClaims> = Arc::clone(&self.claims) as Arc<dyn SharedClaims>;
        let names: Arc<dyn NameStore> = Arc::clone(&self.names) as Arc<dyn NameStore>;
        let vfs = vfs.with_lease_gate(gate).with_claims(claims);
        Ok(Arc::new(vfs.with_name_store(names)))
    }

    /// Serve the attached Space and mount it. On failure it stays unmounted.
    async fn mount_attached(&self, attached: &mut AttachedSpace, mountpoint: &Path) -> Result<()> {
        assert!(attached.nfs.is_none() && attached.live_copy().is_none());
        if !attached.vfs.disk_trees()?.is_empty() {
            // Nothing would say any more which files of the copy the store has.
            return Err(self.lost_copy());
        }
        attached.use_scope()?;
        let os_mounts = &self.options.os_mounts;
        let mountpoint = &os_mounts.prepare(&self.options.space, mountpoint).await?;
        self.check_mountpoint(mountpoint)?;
        let endpoint = os_mounts.endpoint(&self.options.run_dir, &self.options.space)?;
        let server = NfsServer::bind(endpoint, Arc::clone(&attached.vfs)).await?;
        let path = mountpoint.display().to_string();
        attached.vfs.set_mount_root(Some(path));
        // Noted first, so that a mount which outlives this process can be found and removed.
        attached.save_with_mountpoint(Some(mountpoint.clone()), |_| Ok(()))?;
        create_repository(&attached.vfs)?;
        if let Err(error) = correct_config(&attached.vfs) {
            warn!(%error, "the managed settings in repo/.git/config were not checked");
        }
        if let Err(error) = copy_earlier_refs(&attached.vfs) {
            warn!(%error, "the work of other hosts is not at refs/space/ yet");
        }
        if let Err(error) = renew_exclude(&attached.vfs) {
            warn!(%error, "repo/.git/info/exclude was not brought up to date");
        }
        if let Err(error) = link_excludes(&attached.vfs) {
            warn!(%error, "jj may add files that Git ignores in some workspaces");
        }
        let request = MountRequest {
            space: &attached.config.space_name,
            token: server.export_token(),
            mountpoint,
        };
        if let Err(err) = os_mounts.mount(server.address(), request).await {
            server.shutdown().await;
            return Err(err);
        }
        if let Err(err) = server.activate().await {
            // The command reported success without mounting this server.
            let _ = self.force_unmount(mountpoint, Some(&server)).await;
            server.shutdown().await;
            return Err(err);
        }
        info!(
            space = %attached.config.space_name,
            mountpoint = %mountpoint.display(),
            "mounted the Space for its owner"
        );
        attached.nfs = Some(server);
        attached.mountpoint = Some(mountpoint.clone());
        attached.sync_watch();
        self.contributions.begin_mount();
        self.publications.ask();
        Ok(())
    }

    /// Give the mesh, the hydrator and the content store the keys and data of this attachment.
    pub(super) async fn join_mesh(&self, attached: &mut AttachedSpace) -> Result<()> {
        let keys = Arc::new(attached.subkeys.domain_keys.clone());
        let peer_auth = PeerAuth {
            space_id: attached.config.space_id,
            root_public_key: attached.subkeys.root_public_key.clone(),
            grant: attached.grant.clone(),
            signer: Arc::clone(&self.member_signer),
            keys: Arc::clone(&keys),
            access: Arc::clone(self.access.current()),
        };
        self.access.admit_peers(keys.key_id, &attached.followed);
        self.content
            .set_local(Some(Arc::clone(attached.local.store())));
        let reader = ReaderIdentity {
            endpoint: attached.host_endpoint,
            site: attached.grant.site.clone(),
        };
        let policy = attached.config.hydration.clone().unwrap_or_default();
        self.hydrator.configure(policy, reader);
        self.hydrator.set_s3(Some(S3Access {
            store: Arc::clone(&attached.store),
            keys: Arc::clone(&keys),
        }));
        self.mesh.set_auth(Some(Arc::new(peer_auth))).await?;
        self.peers.set_source(Some(PeerSource {
            store: Arc::clone(&attached.store),
            keys,
            space_id: attached.config.space_id,
            space_name: attached.config.space_name.clone(),
            root_public_key: attached.subkeys.root_public_key.clone(),
            store_copies: attached.store_copies.clone(),
            known: attached.known.clone(),
            own_endpoint: attached.host_endpoint,
            clock: Arc::clone(&self.options.clock),
        }));
        attached.has_joined = true;
        self.claims.set_source(Some(ClaimSource {
            access: Arc::clone(&attached.source),
            space_name: attached.config.space_name.clone(),
            keys: attached.subkeys.domain_keys.clone(),
            store_copies: attached.store_copies.clone(),
            grant: attached.grant.clone(),
            endpoint: attached.host_endpoint,
            signer: Arc::clone(&self.member_signer),
            local: Arc::clone(attached.local.store()),
        }));
        self.names.set_source(Some(attached.job_source()));
        Ok(())
    }

    /// Attach a workspace, or go on with one that is already held.
    ///
    /// Without a `mode`, a held lease keeps its own, and a new one is `strict`.
    async fn attach_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        mode: Option<LeaseMode>,
        takeover: bool,
    ) -> Result<Held> {
        attached.check_permitted(workspace)?;
        self.prepare_write(attached).await?;
        attached.verify_grant(self.options.clock.now_unix())?;
        if attached.leases.contains_key(workspace) {
            return self.keep_held_workspace(attached, workspace, mode).await;
        }
        if attached.local.store().edits()?.is_unflushed(workspace) {
            return Err(SpaceError::Conflict {
                reason: format!(
                    "workspace '{workspace}' has unflushed edits on this host but no lease; its \
                     tree is not replaced"
                ),
            });
        }
        attached.check_no_old_files(workspace)?;
        let mode = mode.unwrap_or(LeaseMode::Strict);
        let asked = self.options.clock.moment();
        let lease = self.take_lease(attached, workspace, mode, takeover).await?;
        let snapshot = lease.lease().root_snapshot;
        let served = self.serve_workspace(attached, workspace, (mode, asked), lease);
        let Err(err) = served.await else {
            return Ok(Held::Yes);
        };
        assert!(!attached.leases.contains_key(workspace));
        // No teardown releases a lease that is not in the list, and other hosts would have to
        // take the workspace over.
        let released = self.release_lease(attached, workspace, snapshot);
        match timeout(HAND_BACK_TIMEOUT, released).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(%workspace, error = %err, "the lease still names this host"),
            Err(_) => warn!(%workspace, "the lease may still name this host: no answer in time"),
        }
        Err(err)
    }

    /// Load the workspace of a new `lease`, and let programs use it.
    ///
    /// Whatever can fail comes before the workspace is served. A program that writes to a
    /// workspace without its content, or outside the lease list, would lose its edits.
    async fn serve_workspace(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        (mode, taken_at): (LeaseMode, Moment),
        lease: AcceptedLease,
    ) -> Result<()> {
        let mut commit_signer = None;
        if attached.config.commit_signing {
            let epoch = lease.lease().epoch;
            commit_signer = Some(self.mint_commit_signer(attached, workspace, epoch).await?);
        }
        if lease.lease().root_snapshot != empty_workspace_digest() {
            // Another host may have stored a snapshot after the lease was looked at first.
            attached.source.check_format().await?;
        }
        let authority = attached.authority(&attached.subkeys);
        let store = attached.store.as_ref();
        let source = SnapshotSource::with_peers(&self.mesh, &self.content, store).await;
        let loaded = load_snapshot(&source, &authority, &lease).await?;
        attached.hold_workspace(lease, (mode, taken_at), loaded, commit_signer)?;
        crash_point();
        Ok(())
    }

    /// Go on with a workspace that this daemon holds already. Its local tree is never replaced
    /// by a stored one, unless another host has taken the workspace. It is then quarantined.
    async fn keep_held_workspace(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        mode: Option<LeaseMode>,
    ) -> Result<Held> {
        let asked = self.options.clock.moment();
        let held = &attached.active_lease(workspace)?.held;
        let manager = attached.lease_manager(&attached.subkeys);
        if matches!(manager.current(held).await?, CurrentLease::Taken(_)) {
            return Ok(Held::ByAnother);
        }
        attached.note_checked(workspace, asked);
        attached.let_edit(workspace)?;
        let signs_commits = attached.config.commit_signing;
        let active = attached.active_lease_mut(workspace)?;
        let before = active.mode;
        active.mode = mode.unwrap_or(before);
        if active.mode != before {
            attached.save(|_| Ok(()))?;
        }
        let active = attached.active_lease(workspace)?;
        if signs_commits && active.commit_signer.is_none() {
            let epoch = active.held.lease().epoch;
            let signer = self.mint_commit_signer(attached, workspace, epoch).await?;
            attached.active_lease_mut(workspace)?.commit_signer = Some(signer);
        }
        Ok(Held::Yes)
    }

    /// Make every held workspace writable that the grant permits, and the others read-only.
    ///
    /// The others stay in the lease list, because their edits may not be flushed.
    pub(super) fn apply_grant_to_leases(&self, attached: &mut AttachedSpace) -> Result<()> {
        attached.use_scope()?;
        let held: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        for workspace in &held {
            let permitted = attached.grant.allows_workspace_write(workspace);
            if !permitted {
                attached.vfs.release_workspace_lease(workspace);
            } else if !self.flushes.is_releasing(workspace) {
                attached.let_edit(workspace)?;
            }
            if !permitted || !attached.config.commit_signing {
                attached.active_lease_mut(workspace)?.commit_signer = None;
            }
        }
        Ok(())
    }
}

/// Who holds a workspace that was to be attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// This host.
    Yes,
    /// Another host, which has taken it from this one. A flush has to store the edits.
    ByAnother,
}

impl AttachedSpace {
    /// Show the tree that was loaded for a new `lease`, and let programs edit it. That it is held
    /// is noted in the same step.
    fn hold_workspace(
        &mut self,
        lease: AcceptedLease,
        (mode, taken_at): (LeaseMode, Moment),
        loaded: LoadedSnapshot,
        commit_signer: Option<CommitSigner>,
    ) -> Result<()> {
        let workspace = &lease.lease().workspace.clone();
        // A workspace without a snapshot was never shown to anybody.
        let unrestored = loaded.roots.map_or(b"".as_slice(), |roots| {
            if roots.has_linked() {
                Unrestored::All.mark()
            } else if roots.lacks_contribution {
                // What this host has shown may be all that is left of it, so it stays.
                b""
            } else {
                Unrestored::Shown.mark()
            }
        });
        let active = ActiveLease {
            confirmed: lease.lease().root_snapshot,
            held: HeldLease::new(lease),
            mode,
            seq: 0,
            carry: Arc::new(loaded.chunks),
            checked: taken_at,
            confirmed_roots: loaded.roots,
            contribution_error: None,
            last_contributed_at: None,
            last_flush_at: None,
            last_error: None,
            is_superseded: false,
            commit_signer,
        };
        let fence = self.fenced.remove(workspace);
        let replaced = self.leases.insert(workspace.clone(), active);
        assert!(replaced.is_none());
        let carry = Arc::clone(&self.active_lease(workspace)?.carry);
        self.vfs.carry_chunks(workspace, Arc::clone(&carry));
        let shown = self.record().and_then(|record| {
            let carry = carry.as_ref();
            self.vfs.publish_workspace(loaded.tree, workspace, |tx| {
                put_carry(tx, workspace, carry)?;
                tx.put_meta(&Unrestored::name(workspace), unrestored)?;
                tx.update_edits(|edits| edits.forget(workspace))?;
                record.put(tx)
            })
        });
        if shown.is_err() {
            self.leases.remove(workspace);
            self.vfs.stop_carrying(workspace, &carry, None);
            self.fenced
                .extend(fence.map(|fence| (workspace.clone(), fence)));
        } else {
            self.give_up_host_files(workspace);
        }
        self.sync_watch();
        shown
    }
}

/// The Space was torn down for good after this attach had stored its presence.
async fn withdraw_presence(access: &Access) {
    let key = s3_keys::peer_presence(&access.source.keys, &access.host_endpoint);
    if let Err(err) = access.store.delete(&key).await {
        warn!(error = %err, "the presence of this host stays until its grant expires");
    }
}

pub(super) fn daemon_is_stopping() -> SpaceError {
    SpaceError::Io(io::Error::other(DAEMON_STOPPING_REASON))
}

fn other_space() -> SpaceError {
    SpaceError::Validation {
        reason: "cannot re-attach daemon to a different SpaceId".into(),
    }
}

/// Replace the grant of an attached Space, and what is read with its keys.
fn renew(existing: &mut AttachedSpace, access: Access) -> Result<()> {
    let settings = access.settings;
    // The file was read before the lock was taken, and marks may have been saved since. A flush
    // under way saves its mark with the ones that are kept here.
    settings.marks.keep_newer(&existing.marks)?;
    existing.marks.keep_newer(&settings.marks)?;
    existing.config = access.config;
    existing.grant = access.grant;
    existing.next_grant = None;
    existing.subkeys = access.subkeys;
    existing.known = access.followed.known();
    existing.followed = access.followed;
    existing.source = access.source;
    existing.presence_updated_at = Some(access.presence_updated_at);
    existing.presence_key_id = existing.grant.key_id;
    existing.manifest_missing = settings.manifest_missing;
    existing.default_vcs = settings.default_vcs;
    existing.store_copies = settings.store_copies;
    existing.store = access.store;
    existing.has_joined = false;
    existing.sync_watch();
    existing.use_ignore(settings.ignore)
}

impl SpaceDaemon {
    /// `ignore` holds the patterns by which edits in `local` were noted so far.
    fn new_attached(
        &self,
        access: Access,
        vfs: Arc<SpaceVfs>,
        local: LocalStore,
        ignore: SpaceIgnore,
    ) -> AttachedSpace {
        vfs.set_ignore(ignore.clone());
        AttachedSpace {
            host_files: Arc::clone(&self.host_files),
            config: access.config,
            presence_key_id: access.grant.key_id,
            presence_updated_at: Some(access.presence_updated_at),
            presence_tried_at: None,
            grant: access.grant,
            next_grant: None,
            known: access.followed.known(),
            followed: access.followed,
            has_joined: false,
            source: access.source,
            subkeys: access.subkeys,
            manifest_missing: access.settings.manifest_missing,
            default_vcs: access.settings.default_vcs,
            ignore,
            store_copies: access.settings.store_copies,
            marks: Arc::new(access.settings.marks),
            store: access.store,
            host_endpoint: access.host_endpoint,
            nfs: None,
            copy: None,
            watching: Watching::new(&self.leases),
            vfs,
            local,
            mountpoint: None,
            lease_mode: None,
            leases: BTreeMap::new(),
            fenced: BTreeMap::new(),
            certs_by_id: BTreeMap::new(),
            attestations_by_payload: Arc::default(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_mount_can_only_belong_to_the_user_of_the_daemon() {
        for uid in [0, 1_000] {
            check_owner(uid, uid).unwrap();
            for other in [uid + 1, 65_534] {
                let refused = check_owner(other, uid).unwrap_err().to_string();
                assert!(refused.contains(&format!("uid {other} and not to uid {uid}")));
            }
        }
    }
}

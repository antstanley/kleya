//! What a daemon holds of its Space: nothing, everything, or only the encrypted local data.

use super::{
    durable::{Durability, Fence},
    flush::OwnAttestations,
    heartbeat::Watching,
    refused::Mount,
    ActiveLease, OwnRecord,
};
use crate::{
    access::{AccessSource, Followed},
    host_files::HostFiles,
    keep::Keeper,
    lease_marks::LeaseMarksFile,
    local_copy::keeper::LocalCopy,
    local_store::LocalStore,
    snapshot_build::Subject,
};
use space_core::{
    access::KnownAccess,
    authority::RecordAuthority,
    crypto::{verify_space_grant, AttachSubkeys},
    leases::WorkspaceLeaseManager,
    model::{
        Blake3Digest, CommitSigningCert, IrohEndpointId, KeyId, LeaseMode, RefusedWrites,
        SpaceConfig, SpaceGrant, SpaceName, StoreCopyWindow, VcsMode, WorkspaceName,
    },
    ports::ObjectStore,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{NfsServerHandle, SpaceVfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct DaemonState {
    pub(super) host_endpoint: Option<IrohEndpointId>,
    pub(super) space: SpaceState,
    /// Set once the Space has been torn down for good. Nothing is attached after that, because
    /// the daemon ends and would leave a mount behind.
    pub(super) ended: bool,
    /// Set while the Space is torn down. Its mount is gone, and its workspaces are flushed for the
    /// last time.
    pub(super) closing: bool,
}

#[derive(Default)]
pub(super) enum SpaceState {
    /// The Space is not attached, and this daemon has no key for a local store that an earlier
    /// run may have left.
    #[default]
    Detached,
    /// A live grant gives access to the Space.
    Attached(Box<AttachedSpace>),
    /// The grant has ended, and the local data waits for another.
    Suspended(Box<SuspendedSpace>),
}

impl SpaceState {
    /// The local copy of the Space. It outlives the grant.
    pub(super) fn copy(&self) -> Option<&Arc<LocalCopy>> {
        match self {
            Self::Attached(space) => space.copy.as_ref(),
            Self::Suspended(space) => space.copy.as_ref(),
            Self::Detached => None,
        }
    }

    /// Files that lack a write that the server has refused.
    pub(super) fn refused_writes(&self) -> RefusedWrites {
        match self {
            Self::Attached(space) => space.vfs.refused_writes(),
            Self::Suspended(space) => match &space.vfs {
                Some(vfs) => vfs.refused_writes(),
                None => space.refused.clone(),
            },
            Self::Detached => RefusedWrites::default(),
        }
    }
}

impl DaemonState {
    /// The attached Space, or why requests that need one are refused.
    pub(super) fn attached_mut(
        &mut self,
        space: &SpaceName,
        now: u64,
    ) -> Result<&mut AttachedSpace> {
        match &mut self.space {
            SpaceState::Attached(attached) => Ok(attached),
            SpaceState::Suspended(suspended) => Err(suspended.refusal(now)),
            SpaceState::Detached => Err(not_attached(space)),
        }
    }

    pub(super) fn attached(&self, space: &SpaceName, now: u64) -> Result<&AttachedSpace> {
        match &self.space {
            SpaceState::Attached(attached) => Ok(attached),
            SpaceState::Suspended(suspended) => Err(suspended.refusal(now)),
            SpaceState::Detached => Err(not_attached(space)),
        }
    }
}

pub(super) fn not_attached(space: &SpaceName) -> SpaceError {
    SpaceError::NotFound {
        key: format!("attached space '{space}'"),
    }
}

pub(super) struct AttachedSpace {
    /// Files of its workspaces outside the mount.
    pub(super) host_files: Arc<HostFiles>,
    pub(super) config: SpaceConfig,
    pub(super) grant: SpaceGrant,
    /// The grant that is about to replace the one above. Programs edit only what both permit.
    pub(super) next_grant: Option<SpaceGrant>,
    /// Keys of the newest generation that this host has received, and of all before it.
    pub(super) subkeys: AttachSubkeys,
    /// The access record that has taken effect here.
    pub(super) followed: Arc<Followed>,
    /// Whether the mesh, the hydrator and the content store use the keys, the grant and the
    /// access record above. Whoever changes one of these clears it.
    pub(super) has_joined: bool,
    /// Its revocations, by which stored records are judged.
    pub(super) known: KnownAccess,
    /// Where the access record is read.
    pub(super) source: Arc<AccessSource>,
    pub(super) default_vcs: VcsMode,
    pub(super) ignore: SpaceIgnore,
    /// Whether there was no manifest at the last attach, so that the settings are the defaults.
    pub(super) manifest_missing: bool,
    /// Copy windows of the manifest that was verified at the last attach.
    pub(super) store_copies: Vec<StoreCopyWindow>,
    pub(super) marks: Arc<LeaseMarksFile>,
    pub(super) store: Arc<dyn ObjectStore>,
    pub(super) host_endpoint: IrohEndpointId,
    /// Server of the current mount. `None` while the Space is not mounted.
    pub(super) nfs: Option<NfsServerHandle>,
    /// The local copy that takes the place of a mount, also one that has failed or ended.
    pub(super) copy: Option<Arc<LocalCopy>>,
    pub(super) vfs: Arc<SpaceVfs>,
    pub(super) local: LocalStore,
    /// Tells heartbeats and writes about `leases`.
    pub(super) watching: Watching,
    /// Where the Space is mounted, or was mounted last.
    pub(super) mountpoint: Option<PathBuf>,
    /// Lease mode with which the Space was last mounted or attached here.
    pub(super) lease_mode: Option<LeaseMode>,
    pub(super) leases: BTreeMap<WorkspaceName, ActiveLease>,
    /// Workspaces that another host has taken since they were attached here.
    pub(super) fenced: BTreeMap<WorkspaceName, Fence>,
    pub(super) certs_by_id: BTreeMap<Blake3Digest, OwnRecord<CommitSigningCert>>,
    pub(super) attestations_by_payload: OwnAttestations,
    /// `updated_at` of the presence record this run stored last.
    pub(super) presence_updated_at: Option<u64>,
    /// Key generation in that record.
    pub(super) presence_key_id: KeyId,
    /// When storing a presence with a new generation was tried last.
    pub(super) presence_tried_at: Option<Instant>,
}

/// Why a grant gives no access any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GrantEnd {
    Expired { expires_at: u64 },
    Revoked { revoked_at: u64 },
}

impl GrantEnd {
    pub(super) const fn refusal(self, now: u64) -> SpaceError {
        match self {
            Self::Expired { expires_at } => SpaceError::GrantExpired { expires_at, now },
            Self::Revoked { revoked_at } => SpaceError::GrantRevoked { revoked_at },
        }
    }
}

/// All that is kept of a Space whose grant has ended. No key is among it, except for a moment
/// that of the local store, which is locked once the mount is gone.
pub(super) struct SuspendedSpace {
    pub(super) config: SpaceConfig,
    /// How the last grant ended.
    pub(super) ended: GrantEnd,
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) lease_mode: Option<LeaseMode>,
    pub(super) local: LocalStore,
    /// Leases without their commit-signing keys. The next flush continues from them.
    pub(super) leases: BTreeMap<WorkspaceName, ActiveLease>,
    pub(super) fenced: BTreeMap<WorkspaceName, Fence>,
    pub(super) ignore: SpaceIgnore,
    /// The tree, until its store is locked.
    pub(super) vfs: Option<Arc<SpaceVfs>>,
    /// What exists on this host only, read just before the store was locked. `None` if that
    /// failed.
    pub(super) durability: Option<Durability>,
    /// Server of the mount, which answers `NFS3ERR_STALE` if the unmount had to be forced.
    pub(super) nfs: Option<NfsServerHandle>,
    /// Whether forcing the unmount failed as well.
    pub(super) still_mounted: bool,
    /// The local copy, also once its files are deleted or kept.
    pub(super) copy: Option<Arc<LocalCopy>>,
    /// Workspaces of which the bucket had everything and that the last grant did not permit.
    pub(super) settled: BTreeSet<WorkspaceName>,
    /// Until when the kernel may send what programs have written.
    pub(super) writes_until: Instant,
    /// Files that lacked a refused write when the store was locked.
    pub(super) refused: RefusedWrites,
}

impl SuspendedSpace {
    /// Whether the local store is still open for what programs have written.
    pub(super) const fn is_ending(&self) -> bool {
        self.vfs.is_some()
    }

    /// The mount, if programs can still write to it.
    pub(super) fn mount(&self) -> Option<Mount> {
        let at = self.mountpoint.clone().filter(|_| self.nfs.is_some())?;
        let vfs = self.vfs.clone()?;
        Some(Mount { at, vfs })
    }

    /// Why nothing can be done with the Space until it is attached again.
    pub(super) const fn refusal(&self, now: u64) -> SpaceError {
        self.ended.refusal(now)
    }
}

impl AttachedSpace {
    /// Keeps content before chunks leave the carry set of `workspace`.
    pub(super) fn keeper(&self, workspace: &WorkspaceName) -> Keeper {
        Keeper {
            vfs: Arc::clone(&self.vfs),
            subject: Subject::Workspace(workspace.clone()),
            held: self.leases.keys().cloned().collect(),
        }
    }

    /// Rules by which stored records of this Space are judged.
    pub(super) fn authority<'a>(&'a self, subkeys: &'a AttachSubkeys) -> RecordAuthority<'a> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &subkeys.root_public_key,
            keys: &subkeys.domain_keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    pub(super) fn lease_manager<'a>(
        &'a self,
        subkeys: &'a AttachSubkeys,
    ) -> WorkspaceLeaseManager<'a> {
        let marks = self.marks.as_ref();
        WorkspaceLeaseManager::new(self.authority(subkeys), self.store.as_ref(), marks)
    }

    pub(super) fn active_lease(&self, workspace: &WorkspaceName) -> Result<&ActiveLease> {
        let active = self.leases.get(workspace);
        active.ok_or_else(|| self.no_active_lease(workspace))
    }

    pub(super) fn active_lease_mut(
        &mut self,
        workspace: &WorkspaceName,
    ) -> Result<&mut ActiveLease> {
        if !self.leases.contains_key(workspace) {
            return Err(self.no_active_lease(workspace));
        }
        self.leases
            .get_mut(workspace)
            .ok_or_else(|| not_listed(workspace))
    }

    /// Why nothing can be done with a workspace that is not in the lease list.
    fn no_active_lease(&self, workspace: &WorkspaceName) -> SpaceError {
        match self.fenced.get(workspace) {
            Some(fence) => SpaceError::LeaseFenced {
                workspace: workspace.to_string(),
                local_epoch: fence.fenced_epoch,
                remote_epoch: fence.winning_epoch,
            },
            None => not_listed(workspace),
        }
    }

    /// Fail unless the grant permits changing `workspace`, and also the one that is about to
    /// replace it.
    pub(super) fn check_permitted(&self, workspace: &WorkspaceName) -> Result<()> {
        let mut grants = std::iter::once(&self.grant).chain(&self.next_grant);
        if grants.all(|grant| grant.allows_workspace_write(workspace)) {
            return Ok(());
        }
        Err(SpaceError::Unauthorized {
            reason: format!("SpaceGrant does not permit writing workspace '{workspace}'"),
        })
    }

    /// Make a held workspace writable, unless the grant does not permit it or another host has
    /// taken it.
    pub(super) fn let_edit(&self, workspace: &WorkspaceName) -> Result<()> {
        let is_held = self
            .leases
            .get(workspace)
            .is_some_and(|active| !active.is_superseded);
        if is_held && self.check_permitted(workspace).is_ok() {
            self.vfs.activate_workspace_lease(workspace)?;
        }
        Ok(())
    }

    /// How the grant has ended at `now`, if it has.
    pub(super) fn grant_end(&self, now: u64) -> Option<GrantEnd> {
        let expires_at = self.grant.expires_at;
        let revoked_at = self.known.revocations().ended_at(&self.grant);
        revoked_at
            .map(|revoked_at| GrantEnd::Revoked { revoked_at })
            .or_else(|| (now >= expires_at).then_some(GrantEnd::Expired { expires_at }))
    }

    /// Fail with `GrantRevoked` if the access record ends the grant.
    pub(super) fn check_not_revoked(&self) -> Result<()> {
        self.known.revocations().check_grant(&self.grant)
    }

    /// Check the whole grant again at `now`.
    pub(super) fn verify_grant(&self, now: u64) -> Result<()> {
        let (id, root) = (&self.config.space_id, &self.subkeys.root_public_key);
        verify_space_grant(&self.grant, id, root, self.known.revocations(), now)
    }

    /// Tell Git which of the certificates of this daemon to trust.
    pub(super) fn publish_allowed_signers(&self) -> Result<()> {
        let certs = self.certs_by_id.values().map(|own| own.record.clone());
        let certs: Vec<CommitSigningCert> = certs.collect();
        let revocations = self.known.revocations();
        self.vfs.update_allowed_signers(&certs, revocations)
    }

    /// Keys of a live grant. They may be of an older generation than the current one.
    pub(super) fn require_live_subkeys(&self, now: u64) -> Result<&AttachSubkeys> {
        self.grant_end(now)
            .map_or(Ok(&self.subkeys), |ended| Err(ended.refusal(now)))
    }

    /// Fail while access records are in conflict or this host lacks the current keys.
    pub(super) fn check_writable(&self) -> Result<()> {
        self.followed.check_no_conflict()?;
        let key_id = self.followed.state().key_id();
        if self.subkeys.domain_keys.key_id != key_id {
            return Err(SpaceError::KeysNotDelivered { key_id });
        }
        Ok(())
    }

    /// Keys of a live grant with which something may be stored now.
    pub(super) fn current_subkeys(&self, now: u64) -> Result<&AttachSubkeys> {
        let subkeys = self.require_live_subkeys(now)?;
        self.check_writable()?;
        Ok(subkeys)
    }

    /// Where the kernel serves the Space now.
    pub(super) fn mounted_at(&self) -> Option<PathBuf> {
        self.mountpoint.clone().filter(|_| self.nfs.is_some())
    }

    /// The mount, if the system has one.
    pub(super) fn mount(&self) -> Option<Mount> {
        let vfs = Arc::clone(&self.vfs);
        self.mounted_at().map(|at| Mount { at, vfs })
    }

    /// Whether the Space is where it was asked to be. One without a mountpoint always is, also one
    /// that this host has as a local copy.
    pub(super) const fn is_mounted(&self) -> bool {
        self.nfs.is_some() || self.mountpoint.is_none()
    }
}

pub(super) fn not_listed(workspace: &WorkspaceName) -> SpaceError {
    SpaceError::NotFound {
        key: format!("active lease '{workspace}'"),
    }
}

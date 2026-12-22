//! What a daemon holds of its Space: nothing, everything, or only the encrypted local data.

use super::{ActiveLease, OwnRecord};
use crate::lease_marks::LeaseMarksFile;
use space_core::{
    authority::RecordAuthority,
    crypto::AttachSubkeys,
    leases::WorkspaceLeaseManager,
    model::{
        Blake3Digest, CommitAttestation, CommitSigningCert, IrohEndpointId, SpaceConfig,
        SpaceGrant, SpaceName, StoreCopyWindow, VcsMode, WorkspaceName,
    },
    ports::ObjectStore,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{EncryptedLocalStore, NfsServerHandle, SpaceVfs};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Default)]
pub(super) struct DaemonState {
    pub(super) host_endpoint: Option<IrohEndpointId>,
    pub(super) space: SpaceState,
    /// Set once the Space has been torn down for good. Nothing is attached after that, because
    /// the daemon ends and would leave a mount behind.
    pub(super) ended: bool,
}

#[derive(Default)]
pub(super) enum SpaceState {
    /// No Space data is on this host.
    #[default]
    Detached,
    /// A live grant gives access to the Space.
    Attached(Box<AttachedSpace>),
    /// The grant has ended, and the local data waits for another.
    Suspended(Box<SuspendedSpace>),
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

/// Encrypted local data of one attachment. It can outlive the grant, but not the daemon.
#[derive(Clone)]
pub(super) struct LocalState {
    pub(super) dir: PathBuf,
    /// `local_disk_salt_32b`, which gives `k_local` together with a key from the grant.
    pub(super) salt: [u8; 32],
    pub(super) store: Arc<EncryptedLocalStore>,
}

pub(super) struct AttachedSpace {
    pub(super) config: SpaceConfig,
    pub(super) grant: SpaceGrant,
    pub(super) subkeys: AttachSubkeys,
    pub(super) default_vcs: VcsMode,
    pub(super) ignore: SpaceIgnore,
    /// Copy windows of the manifest that was verified at the last attach.
    pub(super) store_copies: Vec<StoreCopyWindow>,
    pub(super) marks: LeaseMarksFile,
    pub(super) store: Arc<dyn ObjectStore>,
    pub(super) host_endpoint: IrohEndpointId,
    /// Server of the current mount. `None` while the Space is not mounted.
    pub(super) nfs: Option<NfsServerHandle>,
    pub(super) vfs: Arc<SpaceVfs>,
    pub(super) local: LocalState,
    /// Where the Space is mounted, or was mounted last.
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) leases: BTreeMap<WorkspaceName, ActiveLease>,
    pub(super) certs_by_id: BTreeMap<Blake3Digest, OwnRecord<CommitSigningCert>>,
    pub(super) attestations_by_payload: BTreeMap<Blake3Digest, OwnRecord<CommitAttestation>>,
    /// `updated_at` of the presence record this run stored last.
    pub(super) presence_updated_at: Option<u64>,
}

/// All that is kept of a Space whose grant has ended. No key is among it, except for a moment
/// that of the local store, which is locked once the mount is gone.
pub(super) struct SuspendedSpace {
    pub(super) config: SpaceConfig,
    /// When the last grant ended.
    pub(super) expires_at: u64,
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) local: LocalState,
    /// Leases without their commit-signing keys. The next flush continues from them.
    pub(super) leases: BTreeMap<WorkspaceName, ActiveLease>,
    /// Server of the mount, which answers `NFS3ERR_STALE` if the unmount had to be forced.
    pub(super) nfs: Option<NfsServerHandle>,
    /// Whether forcing the unmount failed as well.
    pub(super) still_mounted: bool,
}

impl SuspendedSpace {
    /// Why nothing can be done with the Space until it is attached again.
    pub(super) const fn refusal(&self, now: u64) -> SpaceError {
        SpaceError::GrantExpired {
            expires_at: self.expires_at,
            now,
        }
    }
}

impl AttachedSpace {
    /// Rules by which stored records of this Space are judged.
    pub(super) fn authority<'a>(&'a self, subkeys: &'a AttachSubkeys) -> RecordAuthority<'a> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &subkeys.root_public_key,
            keys: &subkeys.domain_keys,
            store_copies: &self.store_copies,
        }
    }

    pub(super) fn lease_manager<'a>(
        &'a self,
        subkeys: &'a AttachSubkeys,
    ) -> WorkspaceLeaseManager<'a> {
        WorkspaceLeaseManager::new(self.authority(subkeys), self.store.as_ref(), &self.marks)
    }

    pub(super) fn active_lease(&self, workspace: &WorkspaceName) -> Result<&ActiveLease> {
        self.leases
            .get(workspace)
            .ok_or_else(|| no_active_lease(workspace))
    }

    pub(super) fn active_lease_mut(
        &mut self,
        workspace: &WorkspaceName,
    ) -> Result<&mut ActiveLease> {
        self.leases
            .get_mut(workspace)
            .ok_or_else(|| no_active_lease(workspace))
    }

    pub(super) fn require_live_subkeys(&self, now: u64) -> Result<&AttachSubkeys> {
        if now >= self.grant.expires_at {
            return Err(SpaceError::GrantExpired {
                expires_at: self.grant.expires_at,
                now,
            });
        }
        Ok(&self.subkeys)
    }

    /// Whether the Space is where it was asked to be. One without a mountpoint always is.
    pub(super) const fn is_mounted(&self) -> bool {
        self.nfs.is_some() || self.mountpoint.is_none()
    }
}

fn no_active_lease(workspace: &WorkspaceName) -> SpaceError {
    SpaceError::NotFound {
        key: format!("active lease '{workspace}'"),
    }
}

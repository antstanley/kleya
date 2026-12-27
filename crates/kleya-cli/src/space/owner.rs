//! A machine with the root key of a Space: its copy of the access record, the keys of the current
//! generation, and requests to the trusted worker that need them.
//!
//! Every command that signs a grant or uses domain keys goes through [`Owner`], so that none of
//! them acts on an access record that is not the newest.

use super::{
    find_trusted_spaced, invoke_spaced_worker, load_space_config_in, map_space_err,
    map_space_ipc_error, spaces_config_dir, unlock_key_envelope_in,
};
use crate::bindings::write_private_atomic;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    access::{read_saved_access, AccessHeads, AccessReading, AccessState, VerifiedAccess},
    crypto::{AttachSubkeys, DecodedKeyEnvelope, SpaceDomainKeys},
    limits::ACCESS_ATTEMPTS_MAX,
    model::{
        worker::{WorkerRequest, WorkerResponse},
        BranchKey, IrohEndpointId, KeyId, RemovedMember, SpaceAccess, SpaceConfig,
        SpaceIpcErrorCode, SpaceName,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const DAMAGED_COPY_ADVICE: &str = "before you delete it, let every other machine and host put \
    back what it knows: see \"A damaged local copy\" in docs/spaces.md";

/// The Space, its root key, its access record as this machine knows it, and the worker.
pub(super) struct Owner {
    pub(super) config: SpaceConfig,
    pub(super) root: DecodedKeyEnvelope,
    spaced: PathBuf,
    spaces_dir: PathBuf,
    /// The record in `<name>.access`. Never one that the store is not known to have.
    copy: Option<VerifiedAccess>,
}

/// The access record that is in force, and its keys.
pub(super) struct CurrentAccess {
    pub(super) state: AccessState,
    pub(super) subkeys: AttachSubkeys,
}

/// What an `access-read` looks for besides the access record.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Query<'a> {
    pub(super) with_members: bool,
    pub(super) revoked: Option<&'a IrohEndpointId>,
}

impl Owner {
    /// Load the Space and its saved access record, and unlock the root key.
    ///
    /// A key store can wait for its user. An interrupt ends that with [`Error::UserAborted`].
    pub(super) async fn open(
        cfg: &ParsedConfig,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let find_worker = || find_trusted_spaced(cfg);
        Self::open_in(spaces_config_dir()?, name, find_worker, cancel).await
    }

    pub(super) async fn open_in(
        spaces_dir: PathBuf,
        name: &str,
        find_worker: impl FnOnce() -> Result<PathBuf>,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let config = load_space_config_in(&spaces_dir, name)?;
        let spaced = find_worker()?;
        let root = unlock_key_envelope_in(&spaces_dir, &config, cancel).await?;
        let mut owner = Self {
            config,
            root,
            spaced,
            spaces_dir,
            copy: None,
        };
        let (path, id) = (owner.copy_path(), &owner.config.space_id);
        let root_key = owner.root.signer.public_key();
        let copy = read_saved_access(&path, id, root_key, DAMAGED_COPY_ADVICE);
        owner.copy = copy.map_err(map_space_err)?;
        Ok(owner)
    }

    fn copy_path(&self) -> PathBuf {
        access_copy_path(&self.spaces_dir, &self.config.space_name)
    }

    pub(super) fn name(&self) -> &str {
        self.config.space_name.as_str()
    }

    /// The keys of one generation, with none of an earlier one.
    fn keys(&self, key_id: KeyId) -> SpaceDomainKeys {
        SpaceDomainKeys::derive_from_master(&self.root.master_key, key_id)
    }

    pub(super) fn subkeys(&self, key_id: KeyId) -> AttachSubkeys {
        AttachSubkeys {
            domain_keys: self.keys(key_id),
            root_public_key: self.root.signer.public_key().clone(),
            s3_credentials: None,
        }
    }

    /// `k_obj_root` of each record in `heads`.
    pub(super) fn branches(&self, heads: &AccessHeads) -> Vec<BranchKey> {
        self.object_keys(heads.records().iter().map(VerifiedAccess::key_id))
    }

    /// `k_obj_root` of each of `generations`.
    fn object_keys(&self, generations: impl IntoIterator<Item = KeyId>) -> Vec<BranchKey> {
        let keys = generations.into_iter().map(|key_id| BranchKey {
            key_id,
            k_obj_root_b64: B64.encode(self.keys(key_id).k_obj_root),
        });
        keys.collect()
    }

    /// Ask the worker for generations that `heads` lack. It tests those in `candidates`.
    pub(super) fn search_request(
        &self,
        heads: &AccessHeads,
        candidates: &[KeyId],
        removed: &[RemovedMember],
    ) -> WorkerRequest {
        let copy = self.copy.as_ref();
        let copy_id = copy.map_or(KeyId::FIRST, VerifiedAccess::key_id);
        WorkerRequest::AccessSearch {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys(copy_id)),
            branches: self.branches(heads),
            copy: copy.map(|copy| Box::new(copy.record().clone())),
            candidates: self.object_keys(candidates.iter().copied()),
            removed: removed.to_vec(),
        }
    }

    /// Join records from the worker, the stored one first, with this machine's copy.
    fn join(&self, records: Vec<SpaceAccess>) -> Result<AccessHeads> {
        let (id, root) = (&self.config.space_id, self.root.signer.public_key());
        let verify = |record| VerifiedAccess::verify(record, id, root);
        let verified: space_core::Result<Vec<_>> = records.into_iter().map(verify).collect();
        let verified = verified.map_err(map_space_err)?;
        let (copy, keys) = (self.copy.as_ref(), self.keys(KeyId::FIRST));
        let others = verified.get(1..).unwrap_or_default();
        Ok(AccessHeads::join(copy, verified.first(), others, &keys))
    }

    /// Save a record that the store is known to have, or had, as this machine's copy.
    pub(super) fn save(&mut self, record: &VerifiedAccess) -> Result<()> {
        if self.copy.as_ref() == Some(record) {
            return Ok(());
        }
        let bytes = record.encode().map_err(map_space_err)?;
        write_private_atomic(&self.spaces_dir, &self.copy_path(), &bytes)?;
        self.copy = Some(record.clone());
        Ok(())
    }

    fn save_single(&mut self, heads: &AccessHeads) -> Result<()> {
        match heads.records() {
            [record] => self.save(record),
            _ => Ok(()),
        }
    }

    /// Read the access record until the request has the keys of exactly the records that are
    /// left, and save the newest one as this machine's copy.
    ///
    /// Without `cancel` nothing but the worker's own limits ends the read.
    pub(super) async fn read(
        &mut self,
        query: Query<'_>,
        cancel: Option<&CancellationToken>,
    ) -> Result<(AccessHeads, AccessReading)> {
        let mut heads = self.join(Vec::new())?;
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let copy_id = self
                .copy
                .as_ref()
                .map_or(KeyId::FIRST, VerifiedAccess::key_id);
            let request = WorkerRequest::AccessRead {
                config: Box::new(self.config.clone()),
                subkeys: Box::new(self.subkeys(copy_id)),
                branches: self.branches(&heads),
                copy: self.copy.as_ref().map(|c| Box::new(c.record().clone())),
                with_members: query.with_members,
                revoked: query.revoked.copied(),
            };
            match self.invoke(&request, cancel).await? {
                WorkerResponse::AccessChanged { records } => {
                    heads = self.join(records)?;
                    self.save_single(&heads)?;
                }
                WorkerResponse::AccessState(reading) => {
                    let ids: Vec<KeyId> = reading.records.iter().map(|r| r.key_id).collect();
                    if !heads.are_exactly(&ids) {
                        return Err(unexpected("access-read"));
                    }
                    self.save_single(&heads)?;
                    return Ok((heads, *reading));
                }
                _ => return Err(unexpected("access-read")),
            }
        }
        Err(overtaken())
    }

    /// The record in force with its keys. Fails while records are in conflict.
    pub(super) async fn current(&mut self, cancel: &CancellationToken) -> Result<CurrentAccess> {
        let (heads, _) = self.read(Query::default(), Some(cancel)).await?;
        self.current_of(&heads)
    }

    pub(super) fn current_of(&self, heads: &AccessHeads) -> Result<CurrentAccess> {
        let state = heads.single(&self.keys(KeyId::FIRST));
        let state = state.map_err(map_space_err)?;
        let subkeys = self.subkeys(state.key_id());
        assert_eq!(subkeys.domain_keys.key_id, state.key_id());
        Ok(CurrentAccess { state, subkeys })
    }

    /// Read the access record and send the request that `build` makes with its keys, and again
    /// each time that another record comes in between.
    pub(super) async fn ask(
        &mut self,
        build: impl Fn(&Self, CurrentAccess) -> Result<WorkerRequest>,
        cancel: &CancellationToken,
    ) -> Result<WorkerResponse> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let current = self.current(cancel).await?;
            let request = build(self, current)?;
            match self.invoke(&request, Some(cancel)).await? {
                WorkerResponse::AccessChanged { .. } => {}
                response => return Ok(response),
            }
        }
        Err(overtaken())
    }

    /// Send one request. An `error` response becomes this command's error.
    pub(super) async fn invoke(
        &self,
        request: &WorkerRequest,
        cancel: Option<&CancellationToken>,
    ) -> Result<WorkerResponse> {
        match invoke_spaced_worker(&self.spaced, request, cancel).await? {
            WorkerResponse::Error { code, reason } => Err(self.refused(code, reason)),
            response => Ok(response),
        }
    }

    fn refused(&self, code: SpaceIpcErrorCode, reason: String) -> Error {
        map_space_ipc_error(code, self.name(), None, reason)
    }
}

/// Where a machine with the root key keeps its copy of the access record of `space`.
pub(super) fn access_copy_path(spaces_dir: &Path, space: &SpaceName) -> PathBuf {
    spaces_dir.join(format!("{space}.access"))
}

pub(super) fn unexpected(request: &str) -> Error {
    let reason = format!("unexpected worker response to {request}");
    Error::Io(io::Error::other(reason))
}

/// The error of a command that another machine's changes got in the way of each time.
pub(super) fn overtaken() -> Error {
    Error::Io(io::Error::other(format!(
        "another change of the access record came first {ACCESS_ATTEMPTS_MAX} times; nothing was \
         changed, repeat the command"
    )))
}

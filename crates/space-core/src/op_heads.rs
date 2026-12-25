//! Records of the `jj` operation heads that hosts with full access have published.
//!
//! Each head has an object of its own, so that hosts that publish at the same time do not wait
//! for each other. A head that another operation has replaced is deleted by the host that saw
//! both.

use crate::{
    authority::{put_record, seal_record, Accepted, RecordAuthority, OP_HEAD_AAD},
    crypto::{s3_keys, sign_op_head_record, verify_op_head_record, HybridSigningKeyPair},
    error::{Result, SpaceError},
    model::{OpHeadRecord, OpId, SpaceGrant, WorkspaceName},
    ports::{ObjectMeta, ObjectStore, PutCondition},
    record_time::StoreTime,
};

/// Prefix of every operation-head record.
pub const OP_HEADS_PREFIX: &str = "refs/op_heads/";

/// Reads, writes and deletes operation-head records.
pub struct OpHeadManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
}

impl<'a> OpHeadManager<'a> {
    /// Construct a manager from what judges stored records, and the store.
    #[must_use]
    pub const fn new(authority: RecordAuthority<'a>, store: &'a dyn ObjectStore) -> Self {
        Self { authority, store }
    }

    /// List the records without reading them.
    pub async fn list(&self) -> Result<Vec<ObjectMeta>> {
        let mut listed = self.store.list(OP_HEADS_PREFIX).await?;
        listed.retain(|meta| meta.key.ends_with(".sealed"));
        Ok(listed)
    }

    /// Read and judge the record at `key`. `Ok(None)` if it is gone.
    pub async fn read(&self, key: &str) -> Result<Option<Accepted<OpHeadRecord>>> {
        let stored = self.store.get_record(key).await?;
        stored
            .map(|stored| self.authority.op_head(key, &stored))
            .transpose()
    }

    /// Store a record for `op_id`, and return the `ETag` of the one that is there.
    ///
    /// A record that another host has stored for the same operation is as good as a new one. One
    /// that does not count is replaced.
    pub async fn publish(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<&SpaceGrant>,
        op_id: &OpId,
        workspace: Option<&WorkspaceName>,
    ) -> Result<String> {
        let key = s3_keys::op_head(self.authority.keys, op_id);
        let body = self.sign(&key, signer, grant, op_id, workspace).await?;
        match put_record(self.store, &key, body, PutCondition::IfNoneMatchStar).await {
            Err(SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }) => {}
            done => return done,
        }
        let Some(object) = self.store.get(&key).await? else {
            // Deleted just now. The next pass finds the head missing and stores it again.
            return Err(SpaceError::PreconditionFailed { key });
        };
        match self.read(&key).await {
            Ok(Some(found)) => {
                assert_eq!(found.record().op_id, *op_id);
                return Ok(found.etag().to_owned());
            }
            Err(e @ (SpaceError::Storage { .. } | SpaceError::Io(_))) => return Err(e),
            Ok(None) | Err(_) => {}
        }
        let body = self.sign(&key, signer, grant, op_id, workspace).await?;
        put_record(self.store, &key, body, PutCondition::IfMatch(object.etag)).await
    }

    async fn sign(
        &self,
        key: &str,
        signer: &HybridSigningKeyPair,
        grant: Option<&SpaceGrant>,
        op_id: &OpId,
        workspace: Option<&WorkspaceName>,
    ) -> Result<Vec<u8>> {
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        let created_at = time.date_record(key, grant, None)?;
        let (id, grant) = (self.authority.space_id, grant.cloned());
        let (op_id, workspace) = (op_id.clone(), workspace.cloned());
        let record = sign_op_head_record(signer, id, op_id, workspace, created_at, grant)?;
        verify_op_head_record(
            &record,
            &self.authority.space_id,
            self.authority.root_public_key,
            self.authority.revocations(),
            &time.record_time(key),
        )?;
        seal_record(self.authority.keys, OP_HEAD_AAD, &record)
    }

    /// Delete the record of `op_id`, which a newer operation has replaced everywhere it matters.
    pub async fn retract(&self, op_id: &OpId) -> Result<()> {
        let key = s3_keys::op_head(self.authority.keys, op_id);
        self.store.delete(&key).await
    }
}

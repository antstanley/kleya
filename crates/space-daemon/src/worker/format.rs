//! `raise-format`, and what keeps the other worker requests from changing a Space whose data is
//! newer than this program.
//!
//! "Format of the shared data" in `03-sparse-storage-and-s3.md` specifies both.

use crate::{
    access::in_time,
    format::{put_format, saved_format_path},
    prefix::first_in_use,
};
use space_core::{
    crypto::s3_keys,
    format::{highest, number_of, read_saved_format, StoredFormat, VerifiedFormat},
    limits::{FORMAT_ATTEMPTS_MAX, SPACE_FORMAT},
    model::{
        worker::{WorkerRequest, WorkerResponse},
        HybridSigningPublicKey, SpaceFormat, SpaceId, SpaceName,
    },
    ports::ObjectStore,
    Result, SpaceError,
};
use std::path::Path;
use tracing::warn;

/// By what the format of a Space is judged on this machine.
#[derive(Clone)]
pub(super) struct FormatRule {
    space: SpaceName,
    space_id: SpaceId,
    root_public_key: HybridSigningPublicKey,
    /// The copy that the daemon of the Space has here, if there is one.
    saved: Option<VerifiedFormat>,
}

impl FormatRule {
    /// The rule for the Space of `req`.
    pub(super) fn of(req: &WorkerRequest, state_dir: &Path) -> Result<Self> {
        let (config, subkeys) = req.space();
        let (space, root) = (&config.space_name, &subkeys.root_public_key);
        let path = saved_format_path(state_dir, space);
        Ok(Self {
            space: space.clone(),
            space_id: config.space_id,
            root_public_key: root.clone(),
            saved: read_saved_format(&path, &config.space_id, root)?,
        })
    }

    /// What `store` has as `format.signed`. One that does not verify counts as none.
    async fn read(&self, store: &dyn ObjectStore) -> Result<StoredFormat> {
        let asked = store.get_if_changed(s3_keys::format_record(), None);
        let reply = in_time(asked).await?;
        let stored = StoredFormat::judge(reply.object, &self.space_id, &self.root_public_key);
        if let Some(reason) = &stored.unusable {
            warn!(%reason, "format.signed does not verify, and does not count");
        }
        Ok(stored)
    }

    /// Fail with `OutdatedCommand` if the Space has a newer format than this program knows.
    pub(super) async fn check(&self, store: &dyn ObjectStore) -> Result<()> {
        let stored = self.read(store).await?;
        let saved = number_of(self.saved.as_ref());
        let format = number_of(stored.record.as_ref()).max(saved);
        if format <= SPACE_FORMAT {
            return Ok(());
        }
        Err(SpaceError::OutdatedCommand {
            space: self.space.clone(),
            format,
            known: SPACE_FORMAT,
        })
    }

    /// Answer `raise-format`: have the store say `record` if that is higher than what it says, and
    /// return the format afterwards. Without a `record`, only read.
    ///
    /// Nothing is stored in an empty prefix, and the answer is lower than `record` then. The
    /// configuration may name a wrong place, and what attaches a Space refuses one of which
    /// nothing is there.
    pub(super) async fn raise(
        &self,
        store: &dyn ObjectStore,
        record: Option<SpaceFormat>,
    ) -> Result<WorkerResponse> {
        let is_read_only = record.is_none();
        let (id, root) = (&self.space_id, &self.root_public_key);
        let given = record.map(|record| VerifiedFormat::verify(record, id, root));
        let wanted = highest(self.saved.clone(), given.transpose()?);
        for _ in 0..FORMAT_ATTEMPTS_MAX {
            let stored = self.read(store).await?;
            let now = number_of(stored.record.as_ref());
            let format = number_of(wanted.as_ref()).max(now);
            let raised = wanted.as_ref().filter(|_| format > now && !is_read_only);
            let Some(raised) = raised else {
                return Ok(WorkerResponse::FormatState { format });
            };
            if stored.etag.is_none() && in_time(first_in_use(store)).await?.is_none() {
                return Ok(WorkerResponse::FormatState { format: now });
            }
            match put_format(store, raised, &stored).await {
                Ok(_) => return Ok(WorkerResponse::FormatState { format }),
                // Another `kleya` was faster, and may have raised it further.
                Err(SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. }) => {}
                Err(err) => return Err(err),
            }
        }
        Err(SpaceError::Io(std::io::Error::other(format!(
            "format.signed was changed by others {FORMAT_ATTEMPTS_MAX} times; repeat the command"
        ))))
    }
}

/// Whether `req` stores or deletes anything of the Space that newer data could suffer from, or
/// plans that.
pub(super) const fn may_harm(req: &WorkerRequest) -> bool {
    match req {
        WorkerRequest::Gc { .. }
        | WorkerRequest::RecoverCopied { .. }
        | WorkerRequest::RecoverLease { .. }
        | WorkerRequest::RecoverRoots { .. }
        | WorkerRequest::AccessReplace { .. } => true,
        WorkerRequest::InitCheck { .. }
        | WorkerRequest::Init { .. }
        | WorkerRequest::VerifyCommit { .. }
        | WorkerRequest::RecoverCheck { .. }
        | WorkerRequest::AccessRead { .. }
        | WorkerRequest::AccessSearch { .. }
        | WorkerRequest::RaiseFormat { .. } => false,
    }
}

#[cfg(test)]
mod tests;

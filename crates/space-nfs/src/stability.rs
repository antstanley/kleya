//! What an `NFSv3` reply promises about a power failure (RFC 1813, sections 3.3.7 and 3.3.21).
//!
//! | Call | Before the reply |
//! |---|---|
//! | `WRITE` that asks for `UNSTABLE` | nothing, unless the disk is far behind |
//! | `WRITE` that asks for `DATA_SYNC` or `FILE_SYNC`, `COMMIT` | every change so far is durable |
//! | every other call that changes something | the same, because its client cannot repeat it |
//! | calls that only read | nothing |
//!
//! A client keeps what it wrote with `UNSTABLE` until a `COMMIT` returns the same write verifier
//! as the `WRITE`. The verifier changes with each server, so a client that outlives the server
//! sends such data again.

use crate::{
    proto::{nfs_proc, NfsStat3, FH3_WIRE_BYTES_MAX, FILE_SYNC, UNSTABLE},
    rpc::RpcCall,
    storage::EncryptedLocalStore,
    volume::is_out_of_space,
    xdr::XdrReader,
};
use space_core::Result;

/// What has to be durable before a call is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Promise {
    /// The call changes nothing.
    None,
    /// The client keeps its data until a later `COMMIT`.
    Later,
    /// Every change that the reply can be based on.
    Durable,
}

impl Promise {
    /// Find out what the reply to `call` promises. A call whose arguments cannot be read changes
    /// nothing.
    pub(crate) fn of(call: &RpcCall<'_>) -> Self {
        match call.proc_num {
            nfs_proc::WRITE => match asked_stability(call.args) {
                Some(UNSTABLE) => Self::Later,
                Some(_) => Self::Durable,
                None => Self::None,
            },
            nfs_proc::SETATTR
            | nfs_proc::CREATE
            | nfs_proc::MKDIR
            | nfs_proc::SYMLINK
            | nfs_proc::REMOVE
            | nfs_proc::RMDIR
            | nfs_proc::RENAME
            | nfs_proc::LINK
            | nfs_proc::COMMIT => Self::Durable,
            _ => Self::None,
        }
    }

    /// Keep the promise, for a call that has been carried out. Nothing may be locked meanwhile.
    ///
    /// If it cannot be kept, the change may last or not, and the client learns that it failed.
    pub(crate) async fn keep(
        self,
        store: &EncryptedLocalStore,
    ) -> std::result::Result<(), NfsStat3> {
        let kept: Result<()> = match self {
            Self::None => Ok(()),
            Self::Later => store.keep_pace().await,
            Self::Durable => store.synced().await,
        };
        kept.map_err(|err| {
            tracing::warn!(error = %err, "a change is not on the disk");
            if is_out_of_space(&err) {
                NfsStat3::NoSpc
            } else {
                NfsStat3::Io
            }
        })
    }
}

/// `stable_how` in the arguments of a `WRITE`, if it is one that exists.
fn asked_stability(args: &[u8]) -> Option<u32> {
    let mut r = XdrReader::new(args);
    r.read_opaque(FH3_WIRE_BYTES_MAX).ok()?;
    let (_offset, _count) = (r.read_u64().ok()?, r.read_u32().ok()?);
    r.read_u32().ok().filter(|asked| *asked <= FILE_SYNC)
}

/// What the reply to a `WRITE` says about it. Whatever is synced is so with its attributes, so
/// `DATA_SYNC` is answered with more than it asks for.
pub(crate) fn answered_stability(asked: u32) -> u32 {
    assert!(asked <= FILE_SYNC);
    if asked == UNSTABLE {
        UNSTABLE
    } else {
        FILE_SYNC
    }
}

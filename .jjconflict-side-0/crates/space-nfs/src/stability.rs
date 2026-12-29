//! What an `NFSv3` reply promises about a power failure (RFC 1813, sections 3.3.7 and 3.3.21).
//!
//! | Call | Before the reply |
//! |---|---|
//! | `WRITE` that asks for `UNSTABLE` | nothing, unless the disk is far behind |
//! | `WRITE` that asks for `DATA_SYNC` or `FILE_SYNC`, `COMMIT` | every change so far is durable |
//! | every other call that changes something | the same, because its client cannot repeat it |
//! | calls that only read | nothing |
//!
//! A call that touches only an attribute file of macOS promises nothing, whatever it asks for.
//! The client makes one for almost every file, and what is in it stays on this host. A power
//! failure can take the last attributes, but no file or name of anything else: changes are lost
//! from the end, and a call that makes something else of such a file keeps the full promise, which
//! covers all changes before it. The client creates the file empty and writes to it afterwards, so
//! an empty file with such a name is treated the same, although it can be one of the user. Its
//! `COMMIT` keeps the full promise.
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
use std::{cell::Cell, future::Future, pin::Pin};

/// What the changes of a call have touched. The later ones count for more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Touched {
    /// Nothing that is known of.
    Nothing,
    /// Only attribute files of macOS, which were such files before as well, or did not exist.
    Attributes,
    /// Besides these only empty files that can become one. Each counts as a file of the user, but
    /// macOS makes every attribute file in this way, so nobody waits for the disk.
    Unwritten,
    /// Something of the user.
    Other,
}

tokio::task_local! {
    /// The changes of a call are made far below the place that answers it, and by the same task.
    /// If another one makes them, nothing is noted, and the call keeps its full promise.
    static TOUCHED: Cell<Touched>;
}

/// Note that the call that this task carries out has made a change.
pub(crate) fn note_touched(touched: Touched) {
    // Nobody asks about the changes that the daemon makes itself.
    let _ = TOUCHED.try_with(|noted| noted.set(noted.get().max(touched)));
}

/// Carry out a call, and find out what it touches.
pub(crate) async fn observe<T>(call: Pin<&mut impl Future<Output = T>>) -> (T, Touched) {
    let observed = async {
        let reply = call.await;
        (reply, TOUCHED.with(Cell::get))
    };
    TOUCHED.scope(Cell::new(Touched::Nothing), observed).await
}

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

    /// The promise of a call that has `touched` so much.
    pub(crate) fn after(self, touched: Touched) -> Self {
        match (self, touched) {
            // The disk must not fall far behind for these either.
            (Self::Durable, Touched::Attributes | Touched::Unwritten) => Self::Later,
            _ => self,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Nobody waits for the disk because of an attribute file, and nothing of the user is answered
    /// before it is there.
    #[test]
    fn only_what_touches_nothing_of_the_user_is_promised_less() {
        for touched in [Touched::Attributes, Touched::Unwritten] {
            assert_eq!(Promise::Durable.after(touched), Promise::Later);
        }
        // If nobody has noted what a call did, it can be anything.
        for touched in [Touched::Nothing, Touched::Other] {
            assert_eq!(Promise::Durable.after(touched), Promise::Durable);
        }
        for promise in [Promise::None, Promise::Later] {
            for touched in [Touched::Attributes, Touched::Other] {
                assert_eq!(promise.after(touched), promise);
            }
        }
    }
}

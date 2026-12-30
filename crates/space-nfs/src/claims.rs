//! Port through which the files in `shared/claims/` are read, claimed, changed and released.
//!
//! Whoever implements it asks the object store before a change counts. The files are not in the
//! local store.

use async_trait::async_trait;
use space_core::model::ClaimName;
use std::sync::Arc;

/// One file in `shared/claims/` as this host shows it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimFile {
    /// Number of the file, below 2^62. A name that is claimed again gets another one.
    pub number: u64,
    /// Name of the file.
    pub name: ClaimName,
    /// Its content, of at most `CLAIM_BYTES_MAX` bytes.
    pub content: Arc<[u8]>,
    /// Unix seconds at which the record was signed.
    pub claimed_at: u64,
    /// Differs after each change that this host has seen.
    pub change: u64,
    /// Whether this host may change and release it.
    pub is_changeable: bool,
}

/// What to do about a file that has the name already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMode {
    /// Refuse, unless a creation with the same verifier made it.
    Exclusive([u8; 8]),
    /// Refuse.
    Guarded,
    /// Return it.
    Unchecked,
}

/// A change to the content of one claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimEdit {
    /// Write `data` at `offset`.
    Write {
        /// Position of the first byte.
        offset: u64,
        /// The new bytes.
        data: Vec<u8>,
    },
    /// Cut the file off at this size, or fill it up with zeros.
    Resize(u64),
}

/// When the directory changed, in nanoseconds: before and after an operation, if nothing else
/// changed it in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirChange {
    /// [`SharedClaims::changed_at`] before it.
    pub before: u64,
    /// [`SharedClaims::changed_at`] after it.
    pub after: u64,
}

/// Why a claim was not made, changed or released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    /// The name is claimed: `NFS3ERR_EXIST`.
    Exists,
    /// There is no such claim: `NFS3ERR_NOENT`.
    NotFound,
    /// The file was released or claimed anew: `NFS3ERR_STALE`.
    Gone,
    /// The grant of this host does not allow it: `NFS3ERR_ACCES`.
    Denied,
    /// This host is outdated, and may take no name any more: `NFS3ERR_ROFS`.
    ReadOnly,
    /// This host holds `CLAIMS_PER_WORKSPACE_MAX` claims for its workspace: `NFS3ERR_DQUOT`.
    TooMany,
    /// The content would exceed `CLAIM_BYTES_MAX`: `NFS3ERR_FBIG`.
    TooLarge,
    /// The local store has no space to note the attempt: `NFS3ERR_NOSPC`.
    NoSpace,
    /// The store did not decide in time, or cannot be reached: `NFS3ERR_IO`.
    Undecided,
}

/// The claims of a Space.
///
/// A caller may stop waiting for any of the methods that wait. What it asked for goes on, and a
/// creation whose caller has gone and does not ask again is released.
#[async_trait]
pub trait SharedClaims: Send + Sync {
    /// When the set of files changed last, in nanoseconds. It is later after each change.
    fn changed_at(&self) -> u64;

    /// Every file, by name.
    fn files(&self) -> Vec<ClaimFile>;

    /// The file with this number.
    fn file(&self, number: u64) -> Option<ClaimFile>;

    /// The file with this name.
    fn find(&self, name: &ClaimName) -> Option<ClaimFile>;

    /// Create a file of `size` zeros, at most `CLAIM_BYTES_MAX`, which claims its name for this
    /// host.
    ///
    /// A file that existed already, and the directory then, are unchanged.
    async fn create(
        &self,
        name: ClaimName,
        mode: ClaimMode,
        size: usize,
    ) -> Result<(ClaimFile, DirChange), ClaimRefusal>;

    /// Change the content of a file. Returns the file before and after.
    async fn change(&self, number: u64, edit: ClaimEdit) -> Result<[ClaimFile; 2], ClaimRefusal>;

    /// Remove a file, which releases its name. Never fails with [`ClaimRefusal::Gone`], on which
    /// a client would look the name up again and remove what it finds.
    async fn release(&self, name: ClaimName) -> Result<DirChange, ClaimRefusal>;
}

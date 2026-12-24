//! The lease of a workspace as the host that holds it remembers it, also across a restart.

use crate::{
    authority::AcceptedLease,
    limits::SIGNED_EPOCHS_MAX,
    model::{HybridSigningPublicKey, IrohEndpointId, WorkspaceLease},
};
use serde::{Deserialize, Serialize};

/// An epoch under which this host may have stored a lease, and the key that signed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SignedEpoch {
    epoch: u64,
    public_key: HybridSigningPublicKey,
}

/// How a stored lease relates to what this host has signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnLease {
    /// This host stored it to hold the workspace.
    Update,
    /// This host stored it to release the workspace.
    Release,
}

/// A lease that this host holds, with every epoch and key under which it may have replaced that
/// lease since.
///
/// A signing key exists only in the memory of one daemon. The host keeps the public keys in its
/// encrypted store, so that a later daemon does not take the lease of an earlier one for that of
/// another host. A new epoch or key is noted, and that note is stored, before a lease with it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredHeldLease", into = "StoredHeldLease")]
pub struct HeldLease {
    lease: AcceptedLease,
    /// Oldest first. The key of `lease` is among them if this host has signed it.
    signed: Vec<SignedEpoch>,
}

/// What [`HeldLease`] is stored as. Whoever reads it back trusts the place where it was, as with
/// the lease marks.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredHeldLease {
    lease: WorkspaceLease,
    etag: String,
    signed: Vec<SignedEpoch>,
}

impl From<StoredHeldLease> for HeldLease {
    fn from(stored: StoredHeldLease) -> Self {
        Self {
            lease: AcceptedLease::written(stored.lease, stored.etag),
            signed: stored.signed,
        }
    }
}

impl From<HeldLease> for StoredHeldLease {
    fn from(held: HeldLease) -> Self {
        Self {
            etag: held.lease.etag().to_owned(),
            lease: held.lease.lease().clone(),
            signed: held.signed,
        }
    }
}

impl HeldLease {
    /// Hold a lease that this host has just stored.
    #[must_use]
    pub fn new(written: AcceptedLease) -> Self {
        let lease = written.lease();
        let signed = SignedEpoch {
            epoch: lease.epoch,
            public_key: lease.signer_public_key.clone(),
        };
        Self {
            lease: written,
            signed: vec![signed],
        }
    }

    /// The lease as this host knows it.
    #[must_use]
    pub const fn accepted(&self) -> &AcceptedLease {
        &self.lease
    }

    /// Its record.
    #[must_use]
    pub const fn lease(&self) -> &WorkspaceLease {
        self.lease.lease()
    }

    /// Whether `key` signed the lease. If not, an earlier daemon of this host did.
    #[must_use]
    pub fn is_signed_by(&self, key: &HybridSigningPublicKey) -> bool {
        self.lease().signer_public_key == *key
    }

    /// Note that this host is about to store a lease of `epoch` that `key` signs.
    ///
    /// Of more than `SIGNED_EPOCHS_MAX` notes the oldest go. If one of those leases should turn
    /// up after all, it counts as that of another host, and the edits here are quarantined.
    pub fn note(&mut self, epoch: u64, key: &HybridSigningPublicKey) {
        assert!(epoch >= self.lease().epoch);
        if self.has_signed(epoch, key) {
            return;
        }
        if self.signed.len() >= SIGNED_EPOCHS_MAX {
            // The first one is that of the held lease, which stays.
            self.signed.remove(1);
        }
        self.signed.push(SignedEpoch {
            epoch,
            public_key: key.clone(),
        });
        assert!(self.signed.len() <= SIGNED_EPOCHS_MAX);
    }

    /// Hold `lease`, which this host has stored in place of the held one.
    pub fn go_on_from(&mut self, lease: AcceptedLease) {
        let epoch = lease.lease().epoch;
        assert!(epoch >= self.lease().epoch);
        assert_eq!(lease.lease().workspace, self.lease().workspace);
        let mut next = Self::new(lease);
        // Leases of older epochs cannot follow this one.
        self.signed.retain(|signed| signed.epoch >= epoch);
        for signed in std::mem::take(&mut self.signed) {
            next.note(signed.epoch, &signed.public_key);
        }
        *self = next;
    }

    fn has_signed(&self, epoch: u64, key: &HybridSigningPublicKey) -> bool {
        let mut signed = self.signed.iter();
        signed.any(|signed| signed.epoch == epoch && signed.public_key == *key)
    }

    /// Whether this host has stored `lease`, by what it has noted. `None` for that of anyone else.
    ///
    /// Only an update of the same epoch may name another snapshot, because taking a workspace
    /// back and releasing it both keep the one that is stored.
    pub(super) fn recognise(&self, lease: &WorkspaceLease) -> Option<OwnLease> {
        let current = self.lease();
        let same_tree = lease.root_snapshot == current.root_snapshot;
        let is_newer = lease.epoch > current.epoch;
        if lease.workspace != current.workspace || lease.epoch < current.epoch {
            return None;
        }
        let key = &lease.signer_public_key;
        let is_holder = |holder: IrohEndpointId| current.holder == Some(holder);
        match lease.holder {
            Some(holder) if is_holder(holder) => {
                let own = self.has_signed(lease.epoch, key) && (same_tree || !is_newer);
                own.then_some(OwnLease::Update)
            }
            Some(_) => None,
            None => {
                let own = is_newer && same_tree && self.has_signed(lease.epoch - 1, key);
                own.then_some(OwnLease::Release)
            }
        }
    }
}

#[cfg(test)]
mod tests;

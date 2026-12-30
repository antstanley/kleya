//! What the access record of a Space means: who has lost access, which keys are current, and
//! which of several records is followed.
//!
//! - [`VerifiedAccess`] is a record whose root signature was checked.
//! - [`AccessState`] is what one host or machine follows. Only [`AccessState::accept`] and an
//!   [`AccessHeads`] without a conflict give one.
//! - [`AccessHeads`] are the records left on a machine with the root key when every record that
//!   another one replaces is set aside.
//! - [`LiveMembers`] says who must get keys, and [`NextAccess`] is the record that gives them.
//! - [`AccessRecovery`] is what such a record adds when older ones are lost.
//! - [`Revocations`] comes from the first two only. Every verifier of stored records takes it.

mod heads;
mod members;
mod next;
mod recovery;
pub(crate) mod saved;
mod state;
mod verified;

#[cfg(test)]
mod every_order;

pub use heads::AccessHeads;
pub use members::{
    read_lease, read_presence, FoundLease, LiveMembers, MemberFinding, MissingDelivery,
};
pub use next::{AccessChange, AccessReading, NextAccess};
pub use recovery::AccessRecovery;
pub use saved::read_saved_access;
pub use state::{Acceptance, AccessState, AccessStep, StoredAccess};
pub use verified::{AccessOrder, KnownAccess, Revocations, VerifiedAccess};

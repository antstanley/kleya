//! Creations whose outcome is open, in the encrypted local store.
//!
//! A creation is noted before its first `PUT` and forgotten once it is known that the store has
//! the claim. One that is still noted afterwards has failed for the program that asked for it. So
//! that no claim is left that nobody knows of, a released record is stored in its place.

use serde::{Deserialize, Serialize};
use space_core::{
    crypto::canonical_cbor,
    model::{Blake3Digest, ClaimName},
    Result, SpaceError,
};
use space_nfs::{EncryptedLocalStore, Room, StoreTx};
use std::collections::BTreeMap;

/// Metadata value of the local store with every open creation.
const META_CLAIM_INTENTS: &str = "claim_intents";

/// A creation that may have taken effect, or may still do so.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    /// Digest of each object that was sent.
    pub(super) digests: Vec<Blake3Digest>,
    /// `ETag` of the object that the last one was to replace. `None` if there was none.
    pub(super) over: Option<String>,
}

type Intents = BTreeMap<ClaimName, Intent>;

fn decode(raw: Option<Vec<u8>>) -> Result<Intents> {
    let Some(raw) = raw else {
        return Ok(Intents::new());
    };
    ciborium::from_reader(raw.as_slice()).map_err(|err| SpaceError::Serialization {
        reason: format!("open claims in the local store: {err}"),
    })
}

fn update(tx: &mut StoreTx<'_>, change: impl FnOnce(&mut Intents)) -> Result<()> {
    let mut intents = decode(tx.meta(META_CLAIM_INTENTS)?)?;
    change(&mut intents);
    tx.put_meta(META_CLAIM_INTENTS, &canonical_cbor(&intents)?)
}

/// Every open creation.
pub(super) fn all(local: &EncryptedLocalStore) -> Result<Intents> {
    decode(local.get_meta(META_CLAIM_INTENTS)?)
}

/// Note `intent` before its object is sent.
pub(super) fn note(local: &EncryptedLocalStore, name: &ClaimName, intent: &Intent) -> Result<()> {
    assert_ne!(intent.digests.len(), 0);
    let mut tx = local.begin(Room::Free)?;
    update(&mut tx, |intents| {
        intents.insert(name.clone(), intent.clone());
    })?;
    tx.commit()
}

/// Forget the creation of `name`, whose outcome is known.
pub(super) fn forget(local: &EncryptedLocalStore, name: &ClaimName) -> Result<()> {
    let mut tx = local.begin(Room::Reserve)?;
    update(&mut tx, |intents| {
        intents.remove(name);
    })?;
    tx.commit()
}

//! A machine with the root key, for tests that need access records.

#![allow(dead_code)] // Each test binary uses a part of it.

use space_core::{
    access::{AccessChange, AccessHeads, AccessReading, NextAccess, VerifiedAccess},
    crypto::{member_keys_digest, HybridSigningKeyPair, MlKem768KeyPair, SpaceDomainKeys},
    model::{AccessLease, AccessMember, GrantRole, IrohEndpointId, KeyId},
    Result,
};

pub const MASTER: [u8; 32] = [0x77; 32];

/// One daemon: its endpoint and the two keys that it made when it started.
pub struct Member {
    pub endpoint: IrohEndpointId,
    pub signer: HybridSigningKeyPair,
    pub kem: MlKem768KeyPair,
}

impl Member {
    pub fn new(endpoint: u8) -> Self {
        Self {
            endpoint: IrohEndpointId::from_bytes([endpoint; 32]),
            signer: HybridSigningKeyPair::generate().unwrap(),
            kem: MlKem768KeyPair::generate().unwrap(),
        }
    }

    pub fn listed(&self) -> AccessMember {
        let encaps_key = self.kem.encapsulation_key_b64();
        let digest = member_keys_digest(self.signer.public_key(), &encaps_key).unwrap();
        AccessMember {
            endpoint_id: self.endpoint,
            member_keys_digest: Some(digest),
            mlkem768_encaps_key_b64: Some(encaps_key),
            role: GrantRole::Writer,
            workspaces: vec![],
            expires_at: u64::MAX,
            key_id: KeyId::FIRST,
            revision: None,
            format: 1,
        }
    }
}

pub fn first_keys() -> SpaceDomainKeys {
    SpaceDomainKeys::derive_from_master(&MASTER, KeyId::FIRST)
}

/// Heads that consist of `records`, the first of which is in the store.
pub fn heads(records: &[VerifiedAccess]) -> AccessHeads {
    let held = records.get(1..).unwrap_or_default();
    AccessHeads::join(None, records.first(), held, &first_keys())
}

/// What `access-read` returns for `heads` at the store's time `at`.
pub fn reading(heads: &AccessHeads, at: u64, members: &[&Member]) -> AccessReading {
    let records = heads.records().iter();
    AccessReading {
        records: records.map(|r| r.record().clone()).collect(),
        etag: None,
        store_time: at,
        members: members.iter().map(|m| m.listed()).collect(),
        members_total: members.len(),
        undelivered: vec![],
        undelivered_total: 0,
        leases: Vec::<AccessLease>::new(),
    }
}

/// Sign the record that follows `heads`, and revokes `revoked` if it is given.
pub fn next(
    root: &HybridSigningKeyPair,
    heads: &AccessHeads,
    reading: &AccessReading,
    revoked: Option<&IrohEndpointId>,
) -> Result<VerifiedAccess> {
    let change = AccessChange {
        revoked,
        allow_undelivered: false,
    };
    NextAccess::prepare(root.space_id(), &MASTER, heads, reading, change)?.sign(root)
}

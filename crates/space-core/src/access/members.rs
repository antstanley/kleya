//! Which members are live and must therefore get the keys of the next generation.

use super::{AccessHeads, VerifiedAccess};
use crate::{
    authority::{open_record, Accepted, RecordAuthority, LEASE_AAD, PEER_PRESENCE_AAD},
    crypto::{access::member_keys_digest, records::verify_grant_identity, s3_keys},
    error::{Result, SpaceError},
    limits::{ACCESS_MEMBERS_MAX, SPACE_FORMAT_FIRST},
    model::{
        AccessMember, Blake3Digest, EndpointToken, IrohEndpointId, PeerPresence, SpaceGrant,
        UndeliveredMember, UndeliveredReason, WorkspaceLease,
    },
    ports::StoredRecord,
};

/// What one presence or lease says about a member. Expired and ended grants say nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberFinding {
    /// A live member that can receive keys.
    Presence {
        /// Object key of the presence.
        key: String,
        /// The member.
        member: AccessMember,
        /// Timestamp of the presence.
        updated_at: u64,
    },
    /// A live member that holds a lease.
    Lease {
        /// Object key of the lease.
        key: String,
        /// The member, without keys.
        member: AccessMember,
    },
    /// A record that may belong to a live member.
    Unusable(UndeliveredMember),
}

/// One lease as found in the store.
#[derive(Debug)]
pub struct FoundLease {
    /// Object key.
    pub key: String,
    /// The lease, if it could be opened, whether it is accepted or not.
    pub opened: Option<WorkspaceLease>,
    /// The accepted lease, before any mark is considered, or why it is refused.
    pub accepted: Result<Accepted<WorkspaceLease>>,
    /// What it says about a member.
    pub member: Option<MemberFinding>,
}

/// A live member without a delivery in a given record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingDelivery {
    /// The member and the reason.
    pub member: UndeliveredMember,
    /// Whether another record could carry keys for it.
    pub can_get_keys: bool,
}

fn unusable(
    key: &str,
    endpoint_id: Option<IrohEndpointId>,
    reason: UndeliveredReason,
) -> MemberFinding {
    MemberFinding::Unusable(UndeliveredMember {
        key: key.to_owned(),
        endpoint_id,
        reason,
    })
}

const fn reason_of(err: &SpaceError) -> UndeliveredReason {
    match err {
        SpaceError::UnknownKeyId { .. } => UndeliveredReason::UnknownKey,
        _ => UndeliveredReason::Unreadable,
    }
}

/// Everything about a member that its grant says.
fn granted(grant: &SpaceGrant) -> AccessMember {
    AccessMember {
        endpoint_id: grant.member,
        member_keys_digest: None,
        mlkem768_encaps_key_b64: None,
        role: grant.role,
        workspaces: grant.workspaces.clone(),
        expires_at: grant.expires_at,
        key_id: grant.key_id,
        revision: None,
        format: SPACE_FORMAT_FIRST,
    }
}

/// Whether a grant is signed by the root key, whatever its time.
fn is_genuine(authority: &RecordAuthority<'_>, grant: &SpaceGrant) -> bool {
    verify_grant_identity(grant, &authority.space_id, authority.root_public_key).is_ok()
}

/// Whether every access record that `grant` refers to is known.
fn names_known_records(heads: &AccessHeads, grant: &SpaceGrant) -> bool {
    heads.includes(&grant.key_id) && grant.revocations.iter().all(|id| heads.includes(id))
}

/// Read what a presence at `key` says about its member at the store's time `now`.
///
/// `authority` must judge by the revocations of `heads`.
#[must_use]
pub fn read_presence(
    authority: &RecordAuthority<'_>,
    heads: &AccessHeads,
    key: &str,
    stored: &StoredRecord,
    now: u64,
) -> Option<MemberFinding> {
    let opened = open_record::<PeerPresence>(authority.keys, key, PEER_PRESENCE_AAD, &stored.bytes);
    let presence = match opened {
        Ok(presence) => presence,
        Err(err) => return Some(unusable(key, None, reason_of(&err))),
    };
    let grant = presence.grant.as_ref().filter(|grant| {
        // A copy of another member's presence must not hide the one that belongs here.
        s3_keys::peer_presence(authority.keys, &grant.member) == key && is_genuine(authority, grant)
    });
    let Some(grant) = grant else {
        return Some(unusable(key, None, UndeliveredReason::Unreadable));
    };
    if !heads.is_live(grant, now) {
        return None;
    }
    let endpoint = Some(grant.member);
    if !names_known_records(heads, grant) || !heads.includes(&presence.key_id) {
        return Some(unusable(key, endpoint, UndeliveredReason::UnknownKey));
    }
    let digest = authority.peer_presence(key, stored).and_then(|accepted| {
        let encaps_key = &accepted.record().mlkem768_encaps_key_b64;
        member_keys_digest(&grant.member_public_key, encaps_key)
    });
    let Ok(digest) = digest else {
        return Some(unusable(key, endpoint, UndeliveredReason::Unreadable));
    };
    let mut member = granted(grant);
    member.member_keys_digest = Some(digest);
    member.key_id = presence.key_id;
    member.mlkem768_encaps_key_b64 = Some(presence.mlkem768_encaps_key_b64);
    member.revision = presence.revision;
    member.format = presence.format.unwrap_or(SPACE_FORMAT_FIRST);
    Some(MemberFinding::Presence {
        key: key.to_owned(),
        member,
        updated_at: presence.updated_at,
    })
}

/// Read the lease at `key`, and what it says about its holder at the store's time `now`.
///
/// `authority` must judge by the revocations of `heads`.
#[must_use]
pub fn read_lease(
    authority: &RecordAuthority<'_>,
    heads: &AccessHeads,
    key: &str,
    stored: &StoredRecord,
    now: u64,
) -> FoundLease {
    let accepted = authority.lease(key, stored);
    let opened = open_record::<WorkspaceLease>(authority.keys, key, LEASE_AAD, &stored.bytes);
    let member = match &opened {
        Ok(lease) => holder_of(authority, heads, key, lease, accepted.is_ok(), now),
        Err(err) => Some(unusable(key, None, reason_of(err))),
    };
    FoundLease {
        key: key.to_owned(),
        opened: opened.ok(),
        accepted,
        member,
    }
}

fn holder_of(
    authority: &RecordAuthority<'_>,
    heads: &AccessHeads,
    key: &str,
    lease: &WorkspaceLease,
    accepted: bool,
    now: u64,
) -> Option<MemberFinding> {
    let genuine = lease.grant.as_ref().filter(|g| is_genuine(authority, g));
    if let Some(grant) = genuine {
        if !heads.is_live(grant, now) {
            return None;
        }
        if !names_known_records(heads, grant) {
            return Some(unusable(
                key,
                Some(grant.member),
                UndeliveredReason::UnknownKey,
            ));
        }
    }
    if !accepted {
        let endpoint = genuine.map(|grant| grant.member);
        return Some(unusable(key, endpoint, UndeliveredReason::Unreadable));
    }
    let holder = lease.holder?;
    Some(genuine.map_or_else(
        // Signed by the root key itself: nothing says whether the holder is live.
        || unusable(key, Some(holder), UndeliveredReason::Unreadable),
        |grant| MemberFinding::Lease {
            key: key.to_owned(),
            member: granted(grant),
        },
    ))
}

struct Present {
    key: String,
    member: AccessMember,
    keys_digest: Blake3Digest,
    updated_at: u64,
}

/// The live members of a Space and those that cannot receive keys.
pub struct LiveMembers {
    /// Members with a presence, the most recently updated first.
    present: Vec<Present>,
    /// Members known only from a lease.
    absent: Vec<AccessMember>,
    /// Records of members that have no usable presence.
    unusable: Vec<UndeliveredMember>,
}

impl LiveMembers {
    /// Combine what the presences and leases say. `revoked` is the member about to lose access:
    /// its records, and whatever is stored under its presence key, do not count.
    #[must_use]
    pub fn collect(
        authority: &RecordAuthority<'_>,
        findings: Vec<MemberFinding>,
        revoked: Option<EndpointToken>,
    ) -> Self {
        let keys = authority.keys;
        let revoked_key = revoked.map(|token| format!("{}{token}.sealed", s3_keys::PEERS_PREFIX));
        let counts = |endpoint: Option<&IrohEndpointId>, key: &str| {
            revoked_key.as_deref() != Some(key)
                && (revoked.is_none() || endpoint.map(|e| keys.endpoint_token(e)) != revoked)
        };
        let mut live = Self {
            present: Vec::new(),
            absent: Vec::new(),
            unusable: Vec::new(),
        };
        let mut from_leases = Vec::new();
        for finding in findings {
            match finding {
                MemberFinding::Presence {
                    key,
                    member,
                    updated_at,
                } if counts(Some(&member.endpoint_id), &key) => {
                    let keys_digest = member.member_keys_digest;
                    let keys_digest = keys_digest.unwrap_or(Blake3Digest::from_bytes([0; 32]));
                    live.present.push(Present {
                        key,
                        member,
                        keys_digest,
                        updated_at,
                    });
                }
                MemberFinding::Lease { key, member } if counts(Some(&member.endpoint_id), &key) => {
                    from_leases.push((key, member));
                }
                MemberFinding::Unusable(found)
                    if counts(found.endpoint_id.as_ref(), &found.key) =>
                {
                    live.unusable.push(found);
                }
                _ => {}
            }
        }
        live.present.sort_by(|a, b| {
            let newest_first = b.updated_at.cmp(&a.updated_at);
            newest_first.then_with(|| a.key.cmp(&b.key))
        });
        for (key, member) in from_leases {
            let presence_key = s3_keys::peer_presence(keys, &member.endpoint_id);
            live.add_holder(key, member, &presence_key);
        }
        live
    }

    /// Add a live member that a lease names.
    fn add_holder(&mut self, key: String, member: AccessMember, presence_key: &str) {
        let endpoint_id = member.endpoint_id;
        let is_known = |known: &AccessMember| known.endpoint_id == endpoint_id;
        if self.present.iter().any(|p| is_known(&p.member)) || self.absent.iter().any(is_known) {
            return;
        }
        self.absent.push(member);
        // A presence that could not be read is reported once, now with its owner.
        let mut unread = self.unusable.iter_mut();
        if let Some(presence) = unread.find(|found| found.key == presence_key) {
            presence.endpoint_id = Some(endpoint_id);
            return;
        }
        self.unusable.push(UndeliveredMember {
            key,
            endpoint_id: Some(endpoint_id),
            reason: UndeliveredReason::NoPresence,
        });
    }

    /// Number of live members, whether they can receive keys or not.
    #[must_use]
    pub fn total(&self) -> usize {
        self.present.len() + self.absent.len()
    }

    /// The live members, those with a presence first.
    pub fn members(&self) -> impl Iterator<Item = &AccessMember> {
        self.present.iter().map(|p| &p.member).chain(&self.absent)
    }

    /// Members that cannot get keys from a record made now, with the reason.
    #[must_use]
    pub fn undelivered(&self) -> Vec<UndeliveredMember> {
        let beyond = self.present.iter().skip(ACCESS_MEMBERS_MAX);
        let over_limit = beyond.map(|p| p.missing(UndeliveredReason::OverLimit));
        self.unusable.iter().cloned().chain(over_limit).collect()
    }

    /// Members for whom `record` has no delivery under their current keys.
    #[must_use]
    pub fn without_delivery(&self, record: &VerifiedAccess) -> Vec<MissingDelivery> {
        let deliveries = &record.record().deliveries;
        let has_room = deliveries.len() < ACCESS_MEMBERS_MAX;
        let cannot = self.unusable.iter().map(|member| MissingDelivery {
            member: member.clone(),
            can_get_keys: false,
        });
        let not_served = self.present.iter().filter(|p| {
            let served =
                |digest: &Blake3Digest, key: &str| *digest == p.keys_digest && key == p.key;
            !deliveries.iter().any(|d| {
                let key = format!("{}{}.sealed", s3_keys::PEERS_PREFIX, d.member);
                served(&d.member_keys_digest, &key)
            })
        });
        let missing = not_served.map(|p| MissingDelivery {
            member: p.missing(if has_room {
                UndeliveredReason::NotInRecord
            } else {
                UndeliveredReason::OverLimit
            }),
            can_get_keys: has_room,
        });
        cannot.chain(missing).collect()
    }
}

impl Present {
    fn missing(&self, reason: UndeliveredReason) -> UndeliveredMember {
        UndeliveredMember {
            key: self.key.clone(),
            endpoint_id: Some(self.member.endpoint_id),
            reason,
        }
    }
}

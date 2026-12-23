use super::*;
use crate::{
    crypto::{sign_workspace_lease, HybridSigningKeyPair},
    model::{Blake3Digest, LeaseMode, VcsMode, WorkspaceName},
};

const EPOCH: u64 = 5;
const TREE: u8 = 1;

fn endpoint(byte: u8) -> IrohEndpointId {
    IrohEndpointId::from_bytes([byte; 32])
}

fn lease(
    key: &HybridSigningPublicKey,
    epoch: u64,
    holder: Option<IrohEndpointId>,
    tree: u8,
) -> WorkspaceLease {
    let pair = HybridSigningKeyPair::generate().unwrap();
    let mut lease = sign_workspace_lease(
        &pair,
        pair.space_id(),
        WorkspaceName::new("main").unwrap(),
        holder,
        holder.map(|_| pair.public_key().clone()),
        epoch,
        LeaseMode::Strict,
        VcsMode::Git,
        Blake3Digest::from_bytes([tree; 32]),
        1_760_000_000,
        None,
    )
    .unwrap();
    // Only what is compared matters here. The manager checks signatures.
    lease.signer_public_key = key.clone();
    lease
}

fn held(key: &HybridSigningPublicKey) -> HeldLease {
    let first = lease(key, EPOCH, Some(endpoint(1)), TREE);
    HeldLease::new(AcceptedLease::written(first, "etag".into()))
}

fn keys() -> [HybridSigningPublicKey; 3] {
    [(); 3].map(|()| {
        HybridSigningKeyPair::generate()
            .unwrap()
            .public_key()
            .clone()
    })
}

/// Every combination of key, epoch, holder and tree, for a host that has held epoch 5 under one
/// key and noted epoch 6 under another.
#[test]
fn only_what_this_host_has_noted_is_its_own() {
    let [before, now, foreign] = keys();
    let mut held = held(&before);
    held.note(EPOCH + 1, &now);
    let mut own = Vec::new();
    for (name, key) in [("before", &before), ("now", &now), ("foreign", &foreign)] {
        for epoch in EPOCH - 1..=EPOCH + 3 {
            for holder in [Some(1), Some(2), None] {
                for tree in [TREE, 9] {
                    let stored = lease(key, epoch, holder.map(endpoint), tree);
                    if let Some(found) = held.recognise(&stored) {
                        own.push((name, epoch - EPOCH, holder, tree, found));
                    }
                }
            }
        }
    }
    assert_eq!(
        own,
        [
            // A flush whose answer was lost may name another tree.
            ("before", 0, Some(1), TREE, OwnLease::Update),
            ("before", 0, Some(1), 9, OwnLease::Update),
            // The release that follows an epoch, under the key of that epoch.
            ("before", 1, None, TREE, OwnLease::Release),
            // The lease that took the same tree again after a restart, and its release.
            ("now", 1, Some(1), TREE, OwnLease::Update),
            ("now", 2, None, TREE, OwnLease::Release),
        ]
    );
}

#[test]
fn another_workspace_is_never_its_own() {
    let [key, ..] = keys();
    let mut stored = lease(&key, EPOCH, Some(endpoint(1)), TREE);
    assert!(held(&key).recognise(&stored).is_some());
    stored.workspace = WorkspaceName::new("other").unwrap();
    assert_eq!(held(&key).recognise(&stored), None);
}

#[test]
fn a_newer_lease_drops_the_notes_of_older_epochs_only() {
    let [before, now, _] = keys();
    let mut held = held(&before);
    held.note(EPOCH + 1, &now);
    held.note(EPOCH + 2, &now);
    let next = lease(&now, EPOCH + 1, Some(endpoint(1)), TREE);
    held.go_on_from(AcceptedLease::written(next, "next".into()));
    assert!(held.is_signed_by(&now));
    assert!(!held.has_signed(EPOCH, &before));
    assert!(held.has_signed(EPOCH + 1, &now));
    assert!(held.has_signed(EPOCH + 2, &now));
    assert_eq!(held.signed.len(), 2);
}

#[test]
fn the_notes_are_bounded_and_the_held_lease_keeps_its_own() {
    let [first, ..] = keys();
    let mut held = held(&first);
    for n in 1..SIGNED_EPOCHS_MAX as u64 {
        held.note(EPOCH + n, &first);
        held.note(EPOCH + n, &first);
    }
    assert_eq!(held.signed.len(), SIGNED_EPOCHS_MAX);
    assert!(held.has_signed(EPOCH + 1, &first));
    held.note(EPOCH + SIGNED_EPOCHS_MAX as u64, &first);
    assert_eq!(held.signed.len(), SIGNED_EPOCHS_MAX);
    assert!(held.has_signed(EPOCH, &first), "the held lease stays known");
    assert!(!held.has_signed(EPOCH + 1, &first), "the oldest note goes");
    assert!(held.has_signed(EPOCH + SIGNED_EPOCHS_MAX as u64, &first));
}

#[test]
fn it_is_read_back_as_it_was_stored() {
    let [before, now, _] = keys();
    let mut held = held(&before);
    held.note(EPOCH + 1, &now);
    let bytes = serde_json::to_vec(&held).unwrap();
    let read: HeldLease = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(read, held);
    assert_eq!(read.accepted().etag(), "etag");

    let mut other: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    other["more"] = 1.into();
    assert!(serde_json::from_value::<HeldLease>(other).is_err());
}

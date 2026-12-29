//! Claims in `shared/claims/`: who gets one, how long it counts, and what does not pass as one.

#![allow(clippy::unwrap_used, clippy::panic)]

mod access_support;

use access_support::{first_keys, heads, next, reading};
use space_core::{
    access::KnownAccess,
    authority::{seal_record, RecordAuthority, CLAIM_AAD, OP_HEAD_AAD},
    claims::{claimant, counts, may_change, ClaimDraft, ClaimManager, StoredClaim},
    crypto::{s3_keys, sign_claim_record, sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::{first_access, FakeClock, InMemoryObjectStore},
    limits::{
        CLAIM_BYTES_MAX, CLAIM_NAME_BYTES_MAX, CLAIM_RECORD_BYTES_MAX, CLAIM_REUSE_LOCK_SECONDS,
    },
    model::{
        ClaimName, ClaimRecord, ClaimState, GrantRole, IrohEndpointId, SpaceGrant, SpaceName,
        WorkspaceName,
    },
    ports::{Clock, ObjectStore, PutCondition},
    Result, SpaceError,
};
use std::sync::Arc;

const DAY: u64 = 86_400;
const ISSUED: u64 = 1_760_000_000;
const EXPIRES: u64 = ISSUED + DAY;

struct Host {
    signer: HybridSigningKeyPair,
    grant: SpaceGrant,
}

struct Space {
    root: HybridSigningKeyPair,
    keys: SpaceDomainKeys,
    name: SpaceName,
    known: KnownAccess,
    clock: Arc<FakeClock>,
    store: InMemoryObjectStore,
}

fn workspace(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn claim_name(name: &str) -> ClaimName {
    ClaimName::new(name).unwrap()
}

impl Space {
    fn new() -> Self {
        let keys = first_keys();
        let clock = Arc::new(FakeClock::new(ISSUED));
        Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            known: first_access(&keys).known(None),
            keys,
            name: SpaceName::new("team").unwrap(),
            store: InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>),
            clock,
        }
    }

    fn host(&self, endpoint: u8, workspaces: &[&str]) -> Host {
        self.host_until(endpoint, GrantRole::Writer, workspaces, EXPIRES)
    }

    fn host_until(&self, endpoint: u8, role: GrantRole, workspaces: &[&str], until: u64) -> Host {
        let signer = HybridSigningKeyPair::generate().unwrap();
        let grant = sign_space_grant(
            &self.root,
            &first_access(&self.keys),
            IrohEndpointId::from_bytes([endpoint; 32]),
            signer.public_key().clone(),
            role,
            workspaces.iter().map(|ws| workspace(ws)).collect(),
            ISSUED,
            until,
        );
        Host {
            signer,
            grant: grant.unwrap(),
        }
    }

    fn claims(&self) -> ClaimManager<'_> {
        let authority = RecordAuthority {
            space_id: self.root.space_id(),
            space_name: &self.name,
            root_public_key: self.root.public_key(),
            keys: &self.keys,
            store_copies: &[],
            access: &self.known,
        };
        ClaimManager::new(authority, &self.store)
    }

    async fn write(
        &self,
        host: &Host,
        name: &ClaimName,
        (state, content): (ClaimState, &[u8]),
        over: Option<&StoredClaim>,
    ) -> Result<StoredClaim> {
        let claims = self.claims();
        let workspace = over.and_then(|over| over.record.as_ref()).map_or_else(
            || claimant(&host.grant, []).cloned(),
            |record| record.workspace.clone(),
        );
        let draft = ClaimDraft {
            name,
            workspace: workspace.as_ref(),
            state,
            content,
        };
        let time = claims.time().await?;
        let signed = claims.sign(&host.signer, &host.grant, &draft, time, over)?;
        claims.put(signed, over).await
    }

    fn is_live(&self, claim: &StoredClaim) -> bool {
        let revocations = self.known.revocations();
        claim.live(revocations, self.clock.now_unix()).is_some()
    }

    /// Store `record` at the key of `name`, as a member that keeps to no rules can.
    async fn force(&self, name: &ClaimName, record: &ClaimRecord) -> StoredClaim {
        let body = seal_record(&self.keys, CLAIM_AAD, record).unwrap();
        self.force_bytes(name, body).await
    }

    async fn force_bytes(&self, name: &ClaimName, body: Vec<u8>) -> StoredClaim {
        let key = s3_keys::claim(&self.keys, name);
        let put = self.store.put(&key, body, PutCondition::Unconditional);
        put.await.unwrap();
        self.claims().read(name).await.unwrap().unwrap()
    }
}

#[test]
fn a_claim_name_is_a_plain_file_name() {
    for name in ["a", "_x", "9", "Task-1.json", "a..b", "issue_42"] {
        assert_eq!(claim_name(name).as_str(), name);
    }
    for name in [
        "", ".", "..", ".hidden", "-x", "a/b", "a b", "ä", "a\0", "a\n",
    ] {
        assert!(ClaimName::new(name).is_err(), "{name:?}");
    }
    for (length, valid) in [
        (CLAIM_NAME_BYTES_MAX - 1, true),
        (CLAIM_NAME_BYTES_MAX, true),
        (CLAIM_NAME_BYTES_MAX + 1, false),
    ] {
        let name = "n".repeat(length);
        assert_eq!(ClaimName::new(name.as_str()).is_ok(), valid, "{length}");
        let encoded = format!("\"{name}\"");
        assert_eq!(serde_json::from_str::<ClaimName>(&encoded).is_ok(), valid);
    }
}

#[test]
fn the_key_of_a_claim_hides_its_name_and_is_no_other_token() {
    let keys = first_keys();
    let key = s3_keys::claim(&keys, &claim_name("agent-1"));
    let mac = key.strip_prefix("refs/claims/").unwrap();
    let mac = mac.strip_suffix(".sealed").unwrap();
    assert_eq!(mac.len(), 64);
    assert!(!key.contains("agent-1"));
    let lease = s3_keys::workspace_lease(&keys, &workspace("agent-1"));
    assert!(!lease.contains(mac));
}

#[tokio::test]
async fn one_of_many_claimants_wins_and_the_name_can_be_claimed_again_once_released() {
    let space = Space::new();
    let hosts: Vec<Host> = (1..=10).map(|n| space.host(n, &[])).collect();
    let name = claim_name("task");
    let mut over: Option<StoredClaim> = None;
    for round in 0..5 {
        let wanted = hosts.iter().map(|host| {
            let content = host.grant.member.to_hex();
            let (space, name, over) = (&space, &name, over.as_ref());
            async move {
                let new = (ClaimState::Held, content.as_bytes());
                space.write(host, name, new, over).await
            }
        });
        // The store decides at each `PUT`, in whatever order they come.
        let mut outcomes = Vec::new();
        for attempt in wanted {
            outcomes.push(attempt.await);
        }
        let won: Vec<usize> = (0..hosts.len()).filter(|i| outcomes[*i].is_ok()).collect();
        assert_eq!(won.len(), 1, "round {round}");
        for refused in outcomes.iter().filter_map(|outcome| outcome.as_ref().err()) {
            let expected = matches!(
                refused,
                SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }
            );
            assert!(expected, "{refused}");
        }
        let stored = space.claims().read(&name).await.unwrap().unwrap();
        assert_eq!(Some(&stored), outcomes[won[0]].as_ref().ok());
        assert!(space.is_live(&stored));
        let content = stored.record.as_ref().unwrap().content().unwrap();
        assert_eq!(content, hosts[won[0]].grant.member.to_hex().as_bytes());

        let released = (ClaimState::Released, &content[..]);
        let released = space.write(&hosts[won[0]], &name, released, Some(&stored));
        let released = released.await.unwrap();
        assert!(released.record.is_some() && !space.is_live(&released));
        over = Some(released);
    }
}

#[tokio::test]
async fn a_claim_ends_with_its_grant_to_the_second() {
    let space = Space::new();
    let host = space.host(1, &["agent-1"]);
    let held = (ClaimState::Held, &b"mine"[..]);
    let name = claim_name("task");
    let claim = space.write(&host, &name, held, None);
    let claim = claim.await.unwrap();
    let record = claim.record.as_ref().unwrap();
    assert_eq!(record.workspace, Some(workspace("agent-1")));
    let none = space.known.revocations();
    for (at, live) in [(EXPIRES - 1, true), (EXPIRES, false), (EXPIRES + 1, false)] {
        assert_eq!(counts(record, none, at), live, "{at}");
    }
    // The next one replaces it, whoever that is.
    space.clock.set(EXPIRES);
    let next = space.host_until(2, GrantRole::Writer, &["agent-2"], EXPIRES + DAY);
    let taken = ClaimDraft {
        name: &record.name,
        workspace: claimant(&next.grant, []),
        state: ClaimState::Held,
        content: b"theirs",
    };
    let claims = space.claims();
    let time = claims.time().await.unwrap();
    let signed = claims.sign(&next.signer, &next.grant, &taken, time, Some(&claim));
    let taken = claims.put(signed.unwrap(), Some(&claim)).await.unwrap();
    assert!(space.is_live(&taken));
    // The first host has no grant to sign with any more.
    let late = space.write(&host, &claim_name("other"), held, None).await;
    assert!(matches!(late, Err(SpaceError::GrantExpired { .. })));
}

#[tokio::test]
async fn a_claim_ends_when_its_grant_is_revoked() {
    let mut space = Space::new();
    let (gone, stays) = (space.host(1, &["agent-1"]), space.host(2, &["agent-2"]));
    let held = (ClaimState::Held, &b""[..]);
    let gone_claim = space.write(&gone, &claim_name("a"), held, None).await;
    let stays_claim = space.write(&stays, &claim_name("b"), held, None).await;
    let (gone_claim, stays_claim) = (gone_claim.unwrap(), stays_claim.unwrap());
    assert!(space.is_live(&gone_claim) && space.is_live(&stays_claim));

    let found = reading(&heads(&[]), ISSUED + 50, &[]);
    let record = next(&space.root, &heads(&[]), &found, Some(&gone.grant.member)).unwrap();
    let state = heads(&[record]).single(&space.keys).unwrap();
    space.known = state.known(None);
    assert!(!space.is_live(&gone_claim), "it was stored before that");
    assert!(space.is_live(&stays_claim));
    // It still verifies, so `gc` and whoever replaces it know whose it was.
    let read = space.claims().read(&claim_name("a")).await.unwrap();
    assert!(read.unwrap().record.is_some());
}

#[test]
fn a_limited_grant_changes_only_claims_of_its_workspaces() {
    let space = Space::new();
    let (one, two) = (workspace("agent-1"), workspace("agent-2"));
    let limited = space.host(1, &["agent-1"]).grant;
    assert!(may_change(&limited, Some(&one)));
    assert!(!may_change(&limited, Some(&two)));
    assert!(!may_change(&limited, None));
    let unlimited = space.host(2, &[]).grant;
    assert!([Some(&one), Some(&two), None]
        .iter()
        .all(|ws| may_change(&unlimited, *ws)));
    let reader = space.host_until(3, GrantRole::Reader, &[], EXPIRES).grant;
    assert!([Some(&one), None]
        .iter()
        .all(|ws| !may_change(&reader, *ws)));
}

#[test]
fn a_host_claims_for_the_workspace_it_leases() {
    let space = Space::new();
    let (a, b, c) = (workspace("a"), workspace("b"), workspace("c"));
    let limited = space.host(1, &["c", "b"]).grant;
    assert_eq!(claimant(&limited, [&c, &b]), Some(&b), "the first by name");
    assert_eq!(claimant(&limited, []), Some(&c), "the first in the grant");
    assert_eq!(
        claimant(&limited, [&a]),
        Some(&c),
        "`a` is not in the grant"
    );
    let unlimited = space.host(2, &[]).grant;
    assert_eq!(claimant(&unlimited, [&b, &a]), Some(&a));
    assert_eq!(claimant(&unlimited, []), None);
}

#[tokio::test]
async fn nothing_but_a_record_of_its_own_key_and_author_passes_as_a_claim() {
    let space = Space::new();
    let name = claim_name("task");
    let (limited, other) = (space.host(1, &["agent-1"]), space.host(2, &["agent-2"]));
    let sign = |signer: &Host, grant: &Host, name: &ClaimName, ws: Option<&str>, at: u64| {
        let ws = ws.map(workspace);
        let id = space.root.space_id();
        let (held, grant) = (ClaimState::Held, grant.grant.clone());
        sign_claim_record(&signer.signer, id, name.clone(), ws, held, b"x", at, grant).unwrap()
    };
    let good = sign(&limited, &limited, &name, Some("agent-1"), ISSUED);
    assert!(space.is_live(&space.force(&name, &good).await));

    let mut edited = good.clone();
    edited.workspace = Some(workspace("agent-2"));
    let mut renamed = good.clone();
    renamed.author_endpoint = other.grant.member;
    let mut oversized = good.clone();
    oversized.content_b64 = "AAAA".repeat(CLAIM_BYTES_MAX / 3 + 1);
    for (why, record) in [
        ("changed after it was signed", edited),
        ("another author", renamed),
        ("too much content", oversized),
        (
            "the grant of another",
            sign(&other, &limited, &name, Some("agent-1"), ISSUED),
        ),
        (
            "a workspace outside the grant",
            sign(&limited, &limited, &name, Some("agent-2"), ISSUED),
        ),
        (
            "no workspace under a limited grant",
            sign(&limited, &limited, &name, None, ISSUED),
        ),
        (
            "the record of another name",
            sign(
                &limited,
                &limited,
                &claim_name("b"),
                Some("agent-1"),
                ISSUED,
            ),
        ),
        (
            "dated ahead of the store",
            sign(&limited, &limited, &name, Some("agent-1"), ISSUED + 301),
        ),
    ] {
        let found = space.force(&name, &record).await;
        assert_eq!(found.record, None, "{why}");
        // It does not stop anyone from claiming the name.
        let new = (ClaimState::Held, &b""[..]);
        let taken = space.write(&other, &name, new, Some(&found)).await.unwrap();
        assert!(space.is_live(&taken), "{why}");
    }
}

#[tokio::test]
async fn damaged_and_oversized_objects_are_replaced_like_a_released_claim() {
    let space = Space::new();
    let (host, name) = (space.host(1, &[]), claim_name("task"));
    let key = s3_keys::claim(&space.keys, &name);
    let good = space.write(&host, &name, (ClaimState::Held, b"x"), None);
    let record = good.await.unwrap().record.unwrap();
    let other_kind = seal_record(&space.keys, OP_HEAD_AAD, &record).unwrap();
    let sealed = seal_record(&space.keys, CLAIM_AAD, &record).unwrap();
    let max = usize::try_from(CLAIM_RECORD_BYTES_MAX).unwrap();
    // White space after the envelope is still the same envelope.
    let padded = |length: usize| [sealed.clone(), vec![b' '; length - sealed.len()]].concat();
    for (what, body, passes) in [
        ("empty", vec![], false),
        ("noise", b"noise".to_vec(), false),
        ("sealed as something else", other_kind, false),
        ("one byte below the limit", padded(max - 1), true),
        ("at the limit", padded(max), true),
        ("one byte above the limit", padded(max + 1), false),
    ] {
        let found = space.force_bytes(&name, body).await;
        assert_eq!(found.record.is_some(), passes, "{what}");
        let taken = space.write(&host, &name, (ClaimState::Held, b""), Some(&found));
        assert!(space.is_live(&taken.await.unwrap()), "{what}");
    }
    space.store.set_multipart(&key, true).unwrap();
    let found = space.claims().read(&name).await.unwrap().unwrap();
    assert_eq!((found.record.as_ref(), found.digest), (None, None));
    let taken = space.write(&host, &name, (ClaimState::Held, b""), Some(&found));
    taken.await.unwrap();
}

#[tokio::test]
async fn the_content_of_a_claim_has_a_limit() {
    let space = Space::new();
    let (host, name) = (space.host(1, &[]), claim_name("task"));
    let mut over = None;
    for (length, fits) in [
        (CLAIM_BYTES_MAX - 1, true),
        (CLAIM_BYTES_MAX, true),
        (CLAIM_BYTES_MAX + 1, false),
    ] {
        let content = vec![0xA5; length];
        let written = space.write(&host, &name, (ClaimState::Held, &content), over.as_ref());
        match written.await {
            Ok(claim) => {
                assert!(fits);
                let stored = space.claims().read(&name).await.unwrap().unwrap();
                assert_eq!(stored.record.unwrap().content().unwrap(), content);
                over = Some(claim);
            }
            Err(err) => assert!(!fits && matches!(err, SpaceError::PayloadTooLarge { .. })),
        }
    }
}

#[tokio::test]
async fn an_old_record_is_replaced_only_under_the_git_lock() {
    let space = Space::new();
    let host = space.host(1, &[]);
    let name = claim_name("task");
    let claim = space.write(&host, &name, (ClaimState::Held, b""), None);
    let claim = claim.await.unwrap();
    for (age, needs) in [
        (0, false),
        (CLAIM_REUSE_LOCK_SECONDS - 1, false),
        (CLAIM_REUSE_LOCK_SECONDS, true),
        (CLAIM_REUSE_LOCK_SECONDS + 1, true),
    ] {
        assert_eq!(claim.needs_git_lock(ISSUED + age), needs, "{age}");
    }
    assert!(
        !claim.needs_git_lock(0),
        "the clock of a store can step back"
    );
}

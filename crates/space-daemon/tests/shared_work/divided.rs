//! Packs that the shared data does not list as whole ones, or not at all.

use super::*;
use space_core::{
    authority::{open_record, SLICE_ROOT_AAD},
    crypto::{s3_keys, sign_slice_root, sign_snapshot_header, SnapshotContent},
    merkle::{decode_snapshot, encode_snapshot, SnapshotBundle},
    model::{Blake3Digest, SharedSlice, SliceRoot},
    ports::PutCondition,
    shared::{Listing, RootPosition},
};
use space_daemon::records::put_sealed;

const SLICE: SharedSlice = SharedSlice::UnionCas;
const PACKS: &str = ".git/objects/pack/";
const MAIN: &str = "git -C repo/.git rev-parse refs/heads/main";
const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)'";
/// Put every object of the repository into one pack.
const PACK: &str = "git -C repo/.git repack -adq";

impl Lab {
    async fn union_root(&self) -> SliceRoot {
        let key = SLICE.root_key();
        let stored = self.store.get(key).await.unwrap().unwrap();
        open_record(&self.auth.keys, key, SLICE_ROOT_AAD, &stored.bytes).unwrap()
    }

    /// What the snapshot of the root lists itself, and the number of its parts.
    async fn union_listing(&self) -> (Listing, usize) {
        let key = s3_keys::snapshot(&self.union_root().await.root_snapshot);
        let stored = self.store.get(&key).await.unwrap().unwrap();
        let bundle = decode_snapshot(&self.auth.keys, &stored.bytes).unwrap();
        let parts = bundle.header.parts.len();
        (Listing::read(SLICE, &bundle).unwrap(), parts)
    }

    /// Store a root that lists `own`, and `parts` in snapshots of their own.
    async fn replace_union(&self, own: Listing, parts: Vec<Listing>) {
        let before = self.union_root().await;
        let (ml_seed, ed_seed) = ([0x31; 32], [0x32; 32]);
        let signer = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let (by, now) = (
            IrohEndpointId::from_bytes([0x33; 32]),
            self.clock.now_unix(),
        );
        let (root, access) = (&self.auth.root, &self.auth.access);
        let (public, role) = (signer.public_key().clone(), GrantRole::Writer);
        let until = now + GC_GRANT_TTL_SECONDS;
        let grant = sign_space_grant(root, access, by, public, role, vec![], now, until).unwrap();
        let (keys, id, seq) = (&self.auth.keys, self.auth.config.space_id, before.seq + 1);
        let any = PutCondition::Unconditional;
        let mut names = Vec::new();
        let count = parts.len();
        for (at, listing) in parts.into_iter().chain([own]).enumerate() {
            let (is_part, tree) = (at < count, listing.tree(SLICE).unwrap());
            let content = SnapshotContent {
                parts: if is_part { vec![] } else { names.clone() },
                is_part,
                ..tree.root.into()
            };
            let parent = (!is_part).then_some(before.root_snapshot);
            let (kind, by_grant) = (SLICE.kind(), Some(grant.clone()));
            let header = sign_snapshot_header(
                &signer, id, kind, None, 0, seq, parent, content, now, by, by_grant,
            );
            let bundle = SnapshotBundle {
                header: header.unwrap(),
                directories: tree.directories,
                manifests: tree.manifests,
            };
            let bytes = encode_snapshot(keys, &bundle).unwrap();
            let digest = Blake3Digest::hash(&bytes);
            let key = s3_keys::snapshot(&digest);
            self.store.put(&key, bytes, any.clone()).await.unwrap();
            names.push(digest);
            names.sort();
            if !is_part {
                let mut place = RootPosition::new(seq, digest);
                place.previous = vec![before.root_snapshot];
                let kind = SLICE.kind();
                let grant = Some(grant.clone());
                let root = sign_slice_root(&signer, id, kind, place, now, by, grant).unwrap();
                let (store, key) = (self.store.as_ref(), SLICE.root_key());
                put_sealed(store, keys, key, SLICE_ROOT_AAD, &root, any.clone())
                    .await
                    .unwrap();
            }
        }
    }
}

/// Take the files whose path passes `is_taken` out of `listing`, with what they need.
fn take(listing: &mut Listing, is_taken: impl Fn(&str) -> bool) -> Listing {
    let (taken, rest) = std::mem::take(&mut listing.repo)
        .into_iter()
        .partition(|(path, _)| is_taken(path));
    listing.repo = rest;
    let mut taken = Listing {
        repo: taken,
        area: std::collections::BTreeMap::new(),
        manifests: listing.manifests.clone(),
    };
    taken.retain_needed_manifests();
    listing.retain_needed_manifests();
    taken
}

/// Paths of the index and of the pack among the files that `listing` has.
fn packs(listing: &Listing) -> Vec<&String> {
    let paths = listing.repo.keys();
    paths.filter(|path| path.starts_with(PACKS)).collect()
}

/// A Space whose only pack has all commits, with the host that has published it.
async fn packed(seed: u8) -> (Lab, Host, String) {
    let lab = Lab::new(seed);
    let host = lab.publisher().await;
    host.attach("agent-1", false).await;
    host.sh(GIT_REPOSITORY).await;
    host.sh(PACK).await;
    host.exchange().await;
    let main = host.sh(MAIN).await;
    (lab, host, main)
}

/// Up to v0.1.0-rc.9, a listing that became too large was cut without regard to packs. The host
/// that did it counted both files as shared, and nobody who came later found the pack.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pack_between_two_parts_is_found_and_listed_together_again() {
    if !can_mount() {
        return;
    }
    let (lab, a, main) = packed(0xF0).await;
    let (mut own, _) = lab.union_listing().await;
    assert_eq!(packs(&own).len(), 2);
    let is = |path: &str, end: &str| {
        path.strip_prefix(PACKS)
            .and_then(|name| name.split_once('.'))
            .is_some_and(|(_, found)| found == end)
    };
    let index = take(&mut own, |path| is(path, "idx"));
    let pack = take(&mut own, |path| is(path, "pack"));
    assert_eq!((index.repo.len(), pack.repo.len()), (1, 1));
    lab.replace_union(own, vec![index, pack]).await;

    // A host that publishes nothing finds it by itself.
    let b = lab.host().await;
    b.exchange_limited().await;
    b.prints(MAIN, &main).await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    let (own, parts) = lab.union_listing().await;
    assert_eq!((packs(&own).len(), parts), (0, 2));

    // One that publishes lists it so that hosts of earlier versions find it as well, once.
    a.exchange().await;
    let (own, parts) = lab.union_listing().await;
    assert_eq!((packs(&own).len(), parts), (2, 2));
    let seq = lab.union_root().await.seq;
    let c = lab.publisher().await;
    for host in [&a, &c, &a] {
        host.exchange().await;
        host.prints(MAIN, &main).await;
    }
    assert_eq!(lab.union_root().await.seq, seq);
    let checked = c.sh("git -C repo/.git fsck --strict --no-dangling").await;
    assert!(!checked.contains("missing"), "{checked}");
    for host in [a, b, c] {
        host.stop().await;
    }
}

/// A host counts files as shared that no root lists, for whatever reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_shared_data_lacks_is_published_again_if_a_ref_needs_it() {
    if !can_mount() {
        return;
    }
    let (lab, a, main) = packed(0xF1).await;
    let blob = "echo unneeded | git -C repo/.git hash-object -w --stdin";
    let unneeded = a.sh(blob).await;
    a.exchange().await;
    let unneeded = format!(".git/objects/{}/{}", &unneeded[..2], &unneeded[2..]);
    let (mut own, _) = lab.union_listing().await;
    assert!(own.repo.contains_key(&unneeded));
    take(&mut own, |path| path.starts_with(".git/objects/"));
    lab.replace_union(own, vec![]).await;

    // Until then, a new host says what is wrong and what to do.
    let b = lab.host().await;
    Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
    b.prints(REFS, "").await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Incomplete);
    assert!(!shared.is_pending());
    assert_eq!(shared.last_applied_at, None);
    let error = shared.last_error.unwrap();
    for part in [
        "commits of 'refs/heads/main' are missing",
        "mount the Space",
    ] {
        assert!(error.contains(part), "{error}");
    }

    a.exchange().await;
    let (own, _) = lab.union_listing().await;
    assert_eq!(packs(&own).len(), 2);
    assert!(!own.repo.contains_key(&unneeded));
    b.exchange_limited().await;
    b.prints(MAIN, &main).await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    a.stop().await;
    b.stop().await;
}

/// While a host cannot publish what the shared data lacks, it does not say that all is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_says_that_it_has_what_the_shared_data_lacks() {
    if !can_mount() {
        return;
    }
    let (lab, a, _) = packed(0xF2).await;
    let (mut own, _) = lab.union_listing().await;
    take(&mut own, |path| path.starts_with(".git/objects/"));
    lab.replace_union(own, vec![]).await;
    a.sh("cp repo/.git/config \"$HOME/config\"; echo '[broken' >> repo/.git/config")
        .await;
    let failed = Box::pin(a.daemon.daemon().publish_shared()).await;
    assert!(failed.is_err());
    let ipc_version = IPC_VERSION_V1;
    let status = a.ipc(SpaceIpcRequest::Status { ipc_version }).await;
    let SpaceIpcResponse::Status { durability, .. } = status else {
        panic!("expected a status, got {status:?}");
    };
    let durability = durability.unwrap();
    assert!(durability.shared.is_pending(), "{durability:?}");
    let repo = UnpublishedArea::Repo;
    assert!(durability.unpublished_areas.contains(&repo));

    a.sh("cp \"$HOME/config\" repo/.git/config").await;
    a.exchange().await;
    assert_eq!(packs(&lab.union_listing().await.0).len(), 2);
    a.stop().await;
}

/// A contribution whose commits are missing does not keep the others from being shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incomplete_contribution_holds_no_other_one_back() {
    if !can_mount() {
        return;
    }
    let (lab, a, _) = packed(0xF3).await;
    let x = lab.host().await;
    x.exchange_limited().await;
    // The first one is made of shared commits, which its snapshot does not have.
    x.attach("agent-2", false).await;
    x.sh(
        "git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main
          cd ws/agent-2; echo two > two.txt; git add .; git commit -qm two",
    )
    .await;
    x.publish("agent-2").await;
    let z = lab.host_for(&["agent-3"]).await;
    z.attach("agent-3", false).await;
    let own = GIT_REPOSITORY
        .replace("agent-1", "agent-3")
        .replace("one", "own");
    z.sh(&own.replace("-b main", "-b own")).await;
    z.publish("agent-3").await;

    let (mut own, _) = lab.union_listing().await;
    take(&mut own, |path| path.starts_with(".git/objects/"));
    lab.replace_union(own, vec![]).await;
    let b = lab.host_for(&["agent-4"]).await;
    Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    let shown = "refs/remotes/space/agent-3/head\nrefs/remotes/space/agent-3/own";
    b.prints(REFS, shown).await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Incomplete);
    for host in [a, x, z, b] {
        host.stop().await;
    }
}

/// Copies of diverged branches are made before anything else moves. One whose commit is missing
/// keeps no branch waiting that it has nothing to do with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incomplete_copy_holds_no_other_branch_back() {
    if !can_mount() {
        return;
    }
    let (lab, a, main) = packed(0xF4).await;
    let copy = "refs/heads/space-diverged/topic-0123abcd";
    let script = format!(
        "cd repo/.git; lost=$(git commit-tree -m lost 'main^{{tree}}')
         git update-ref {copy} $lost; git tag v1 main; echo $lost"
    );
    let lost = a.sh(&script).await;
    a.exchange().await;
    let lost = format!(".git/objects/{}/{}", &lost[..2], &lost[2..]);
    let (mut own, _) = lab.union_listing().await;
    assert_eq!(take(&mut own, |path| path == lost).repo.len(), 1);
    lab.replace_union(own, vec![]).await;

    let b = lab.host().await;
    Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
    b.prints(MAIN, &main).await;
    // The name of the tag comes after that of the copy.
    b.prints(REFS, "refs/heads/main\nrefs/tags/v1").await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Incomplete);
    assert!(shared.last_error.unwrap().contains(copy));
    a.exchange().await;
    b.exchange_limited().await;
    b.prints(REFS, &format!("refs/heads/main\n{copy}\nrefs/tags/v1"))
        .await;
    a.stop().await;
    b.stop().await;
}

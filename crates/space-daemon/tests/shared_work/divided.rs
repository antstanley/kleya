//! Packs that the shared data does not list as whole ones, or not at all.

use super::*;
use space_core::{
    authority::{open_record, SLICE_ROOT_AAD},
    crypto::{s3_keys, sign_slice_root, sign_snapshot_header, SnapshotContent},
    limits::{INLINE_FILE_BYTES_MAX, LISTING_PART_BYTES},
    merkle::{build_file_entry, decode_snapshot, encode_snapshot, hash_manifest, SnapshotBundle},
    model::{Blake3Digest, ChunkRef, InodePayload, SharedSlice, SliceRoot},
    ports::PutCondition,
    shared::{Listing, RootPosition, SharedEntry},
};
use space_daemon::records::put_sealed;

const SLICE: SharedSlice = SharedSlice::UnionCas;
const PACKS: &str = ".git/objects/pack/";
const MAIN: &str = "git -C repo/.git rev-parse refs/heads/main";
const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)'";
/// Put every object of the repository into one pack.
const PACK: &str = "git -C repo/.git repack -adq";
/// A commit on top of the shared ones.
const TOPIC: &str = "
    git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main
    cd ws/agent-2
    echo two > two.txt
    git add .
    git commit -qm two";

impl Lab {
    async fn union_root(&self) -> SliceRoot {
        let key = SLICE.root_key();
        let stored = self.store.get(key).await.unwrap().unwrap();
        open_record(&self.auth.keys, key, SLICE_ROOT_AAD, &stored.bytes).unwrap()
    }

    /// What each snapshot lists that the root names: the first one, and then its parts.
    async fn union_listings(&self) -> Vec<Listing> {
        let mut names = vec![self.union_root().await.root_snapshot];
        let mut listings = Vec::new();
        while let Some(name) = names.pop() {
            let stored = self.store.get(&s3_keys::snapshot(&name)).await;
            let stored = stored.unwrap().unwrap();
            let bundle = decode_snapshot(&self.auth.keys, &stored.bytes).unwrap();
            names.extend(&bundle.header.parts);
            listings.push(Listing::read(SLICE, &bundle).unwrap());
        }
        listings
    }

    /// What the snapshot of the root lists itself, and the number of its parts.
    async fn union_listing(&self) -> (Listing, usize) {
        let mut listings = self.union_listings().await;
        let own = listings.remove(0);
        (own, listings.len())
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
    let divided = (own.clone(), vec![index, pack]);
    lab.replace_union(own, divided.1.clone()).await;

    // The halves keep their content in the bucket. A host that publishes nothing finds the pack.
    lab.collect_garbage().await;
    let b = lab.host().await;
    b.exchange_limited().await;
    b.prints(MAIN, &main).await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    let (own, parts) = lab.union_listing().await;
    assert_eq!((packs(&own).len(), parts), (0, 2));
    // It can store its objects in another way, and the next root does not change that.
    let unpack = "cd repo/.git; mv objects/pack/*.pack \"$HOME/p\"; rm -f objects/pack/*
                  git unpack-objects -q < \"$HOME/p\"";
    b.sh(unpack).await;
    lab.replace_union(divided.0, divided.1).await;
    b.exchange_limited().await;
    b.prints("sleep 4; ls repo/.git/objects/pack", "").await;
    b.prints(MAIN, &main).await;

    // One that publishes lists it so that hosts of earlier versions find it as well, once.
    a.grant(&lab, &[]).await;
    a.exchange().await;
    let (own, parts) = lab.union_listing().await;
    assert_eq!((packs(&own).len(), parts), (2, 2));
    lab.collect_garbage().await;
    for (host, workspaces) in [(&a, &[][..]), (&b, &["agent-1", "agent-2"])] {
        host.grant(&lab, workspaces).await;
    }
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

/// A listing with two files that take `bytes` in it, but for four at most. Nobody reads them.
fn filler(bytes: usize) -> Listing {
    let file = |payload, size| SharedEntry::File {
        payload,
        mode: 0o444,
        size,
        mtime_ns: 1,
    };
    let listing = |chunks: u64, inline: usize| {
        let chunk = |at: u64| ChunkRef {
            blake3: Blake3Digest::hash(&at.to_be_bytes()),
            offset: at * 4_096,
            len: 4_096,
        };
        let refs: Vec<ChunkRef> = (0..chunks).map(chunk).collect();
        let manifest_blake3 = hash_manifest(&refs).unwrap();
        let data_b64 = B64.encode(vec![7; inline]);
        let files = [
            file(InodePayload::Chunked { manifest_blake3 }, chunks * 4_096),
            file(InodePayload::Inline { data_b64 }, inline as u64),
        ];
        let paths = ["1", "2"].map(|digit| format!(".git/objects/00/{}", digit.repeat(38)));
        Listing {
            repo: paths.into_iter().zip(files).collect(),
            manifests: [(manifest_blake3, refs)].into(),
            ..Listing::default()
        }
    };
    let size = |chunks, inline| listing(chunks, inline).repo_bytes().unwrap();
    let each = (size(2_000, 0) - size(1_000, 0)) / 1_000;
    let mut chunks = (bytes / each) as u64;
    while size(chunks, 300) > bytes {
        chunks -= 1;
    }
    let inline = (300..=INLINE_FILE_BYTES_MAX).rev().step_by(3);
    let mut inline = inline.filter(|inline| size(chunks, *inline) <= bytes);
    let filler = listing(chunks, inline.next().unwrap());
    assert!(bytes - filler.repo_bytes().unwrap() <= 4);
    filler
}

/// The fault from its beginning: a host adds a pack to a listing that has room for its index only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_that_becomes_too_large_keeps_the_new_pack_together() {
    if !can_mount() {
        return;
    }
    let (lab, a, _) = packed(0xF5).await;
    a.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two")
        .await;
    a.sh(PACK).await;
    let main = a.sh(MAIN).await;
    let mut sizes = Vec::new();
    for end in ["idx", "pack"] {
        let file = a.sh(&format!("ls repo/{PACKS}*.{end}")).await;
        let content = a.served(&file).await.unwrap();
        let built = build_file_entry("f", 0o444, T0 * 1_000_000_000, &content).unwrap();
        let path = file.strip_prefix("repo/").unwrap().to_owned();
        let listing = Listing {
            repo: [(path, (&built.entry).into())].into(),
            ..Listing::default()
        };
        sizes.push(listing.repo_bytes().unwrap());
    }
    let room = sizes[0] + sizes[1] / 2;
    lab.replace_union(filler(LISTING_PART_BYTES - room), vec![])
        .await;

    a.exchange().await;
    let listings = lab.union_listings().await;
    let found: Vec<usize> = listings.iter().map(|it| packs(it).len()).collect();
    assert!(matches!(found[..], [0, 0, 2] | [0, 2, 0]), "{found:?}");
    let b = lab.host().await;
    b.exchange_limited().await;
    b.prints(MAIN, &main).await;
    a.stop().await;
    b.stop().await;
}

/// Nobody can ask Git about commits then. A Node that only runs a program may never have a mount.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_without_a_mount_does_not_say_that_commits_are_missing() {
    if !can_mount() {
        return;
    }
    let (lab, a, _) = packed(0xF6).await;
    for workspaces in [&["agent-2"][..], &[]] {
        let node = Node::new().await;
        let daemon = lab.start_daemon(&node, false);
        let mut attach = lab.grant_for(&daemon, Path::new("/"), workspaces).await;
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut attach
        {
            (*mountpoint, *headless) = (None, true);
        }
        let attached = ipc_request(daemon.control_socket(), &attach).await;
        assert_eq!(attached.unwrap(), SpaceIpcResponse::Ok);
        Box::pin(daemon.daemon().publish_shared()).await.unwrap();
        let ipc_version = IPC_VERSION_V1;
        let status = SpaceIpcRequest::Status { ipc_version };
        let status = ipc_request(daemon.control_socket(), &status).await.unwrap();
        let SpaceIpcResponse::Status { durability, .. } = status else {
            panic!("expected a status, got {status:?}");
        };
        let shared = durability.unwrap().shared;
        assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
        assert_eq!(shared.last_applied_at, Some(T0), "{shared:?}");
        assert_eq!(shared.last_error, None);
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
    a.stop().await;
}

/// After a mount, contributions can be looked at before the shared commits that they are made of
/// are here. That is no fault, and lasts no longer than until these come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_contribution_that_comes_before_its_shared_commits_is_not_incomplete() {
    if !can_mount() {
        return;
    }
    let (lab, a, _) = packed(0xF7).await;
    let x = lab.host().await;
    x.exchange_limited().await;
    x.attach("agent-2", false).await;
    x.sh(TOPIC).await;
    x.publish("agent-2").await;

    let b = lab.host_for(&["agent-4"]).await;
    Box::pin(b.daemon.daemon().apply_contributions()).await;
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    Box::pin(b.daemon.daemon().publish_shared()).await.unwrap();
    let shared = b.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
    // It does not wait as after a failure.
    b.follow().await;
    let topic = "git -C repo/.git log -1 --format=%s space/agent-2/topic";
    b.prints(topic, "two").await;
    for host in [a, x, b] {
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
    x.sh(TOPIC).await;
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
    let shown = "refs/space/agent-3/head\nrefs/space/agent-3/own";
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

/// Until the commits of a shared ref are here, the operations of `jj` that name them are not
/// either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_wait_for_the_commits_of_a_shared_ref() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x74);
    let heads = "ls repo/.jj/repo/op_heads/heads | grep -v lock";
    let (owner, limited) = super::jj_files::owner_and_limited(&lab).await;
    let before = limited.sh(heads).await;
    owner
        .sh(
            "cd ws/agent-2; echo more > more.txt; jj commit --quiet -m more
             jj bookmark set --quiet main -r @-",
        )
        .await;
    owner.exchange().await;
    let (after, main) = (owner.sh(heads).await, owner.sh(MAIN).await);
    let object = format!(".git/objects/{}/{}", &main[..2], &main[2..]);
    let (whole, _) = lab.union_listing().await;
    let mut divided = whole.clone();
    assert_eq!(take(&mut divided, |path| path == object).repo.len(), 1);
    lab.replace_union(divided, vec![]).await;

    let daemon = limited.daemon.daemon();
    for _ in 0..2 {
        Box::pin(daemon.publish_shared()).await.unwrap();
        let problem = limited.shared().await.last_error.expect("a problem");
        assert!(problem.contains("are missing here"), "{problem}");
        limited.prints(heads, &before).await;
    }
    limited.in_workspace("jj status").await;
    lab.replace_union(whole, vec![]).await;
    limited.exchange_limited().await;
    limited.prints(MAIN, &main).await;
    limited.prints(heads, &after).await;
    owner.stop().await;
    limited.stop().await;
}

/// A cleanup has deleted a commit here before the operation came that names it, and the snapshot
/// that lists the commit was read before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_that_a_cleanup_has_deleted_comes_back_for_an_operation() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x76);
    let (a, b) = super::marks::two_publishers(&lab).await;
    b.sh("cd ws/agent-2; echo x > x.txt; jj describe --quiet -m work")
        .await;
    let current = "cd ws/agent-2; jj log --no-graph --ignore-working-copy -r @ -T commit_id";
    let work = b.sh(current).await;
    b.pass().await;
    let object = format!(".git/objects/{}/{}", &work[..2], &work[2..]);
    let (mut own, _) = lab.union_listing().await;
    let part = take(&mut own, |path| path == object);
    assert_eq!(part.repo.len(), 1);
    lab.replace_union(own, vec![part]).await;
    a.exchange().await;
    a.sh("cd ws/agent-1; jj util gc --expire=now 2>&1").await;
    let is_here = format!("git -C repo/.git cat-file -e {work}");
    assert!(!a.try_sh(&is_here).await.0, "jj has deleted the commit");

    // The next operation comes from the one that has made the commit.
    b.sh("cd ws/agent-2; jj describe --quiet -m next").await;
    b.exchange().await;
    a.flush("agent-1").await;
    let heads = "ls repo/.jj/repo/op_heads/heads | grep -v lock";
    // The trial finds that something is missing, so all shared files are looked for again.
    a.pass().await;
    a.prints(heads, &b.sh(heads).await).await;
    a.in_workspace("jj status").await;
    a.exchange().await;
    assert!(a.try_sh(&is_here).await.0 && a.keeps(&work).await);
    let log = "jj log --no-graph -r 'all()' -T 'description.first_line() ++ \"\n\"'";
    let log = a.in_workspace(log).await;
    assert!(log.lines().any(|line| line == "next"), "{log}");
    a.stop().await;
    b.stop().await;
}

/// Nobody can delete a mark of `jj` from the shared data. So one without its commit does not keep
/// operations waiting that do not need it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_do_not_wait_for_a_mark_that_they_do_not_need() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x77);
    let heads = "ls repo/.jj/repo/op_heads/heads | grep -v lock";
    let (owner, limited) = super::jj_files::owner_and_limited(&lab).await;
    let mark = "cd repo/.git; commit=$(git commit-tree -m lost 'main^{tree}')
                git update-ref refs/jj/keep/$commit $commit; echo $commit";
    let lost = owner.sh(mark).await;
    owner
        .sh(
            "cd ws/agent-2; echo more > more.txt; jj commit --quiet -m more
             jj bookmark set --quiet main -r @-",
        )
        .await;
    owner.exchange().await;
    let (after, main) = (owner.sh(heads).await, owner.sh(MAIN).await);
    let object = format!(".git/objects/{}/{}", &lost[..2], &lost[2..]);
    let (mut own, _) = lab.union_listing().await;
    assert_eq!(take(&mut own, |path| path == object).repo.len(), 1);
    lab.replace_union(own, vec![]).await;

    limited.pass().await;
    let problem = limited.shared().await.last_error.expect("a problem");
    assert!(problem.contains(&lost), "{problem}");
    limited.prints(MAIN, &main).await;
    limited.prints(heads, &after).await;
    limited.in_workspace("jj status").await;
    owner.stop().await;
    limited.stop().await;
}

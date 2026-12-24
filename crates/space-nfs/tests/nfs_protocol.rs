//! `MOUNTv3` + `NFSv3` protocol tests of `space-nfs`, over every kind of endpoint.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use space_core::{
    crypto::{random_bytes, sign_commit_signing_cert, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::first_access,
    merkle::build_file_entry,
    model::{
        AuthorIdentity, Blake3Digest, InodePayload, IrohEndpointId, KeyId, SpaceName, WorkspaceName,
    },
};
use space_nfs::{
    proto::{CreateHow3, NfsStat3, SAttr3},
    ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, NfsEndpoint, NfsServer,
    OfflineChunkHydrator, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::Arc,
    time::Duration,
};
use support::{endpoints, private_dir, MapHydrator, RpcClient};

fn scan_dir_contains(dir: &Path, needle: &[u8]) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if scan_dir_contains(&path, needle) {
                return true;
            }
        } else if let Ok(bytes) = fs::read(&path) {
            if bytes.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
    }
    false
}

#[tokio::test]
async fn nfsv3_create_exclusive_wcc_slices_allowed_signers_and_encryption_at_rest() {
    let dir = private_dir();
    for endpoint in endpoints(dir.path()) {
        nfsv3_create_exclusive_wcc_slices_allowed_signers_and_encryption_at_rest_over(endpoint)
            .await;
    }
}

#[allow(clippy::too_many_lines)]
async fn nfsv3_create_exclusive_wcc_slices_allowed_signers_and_encryption_at_rest_over(
    endpoint: NfsEndpoint,
) {
    let tmp = tempfile::tempdir().unwrap();
    let k_local: [u8; 32] = random_bytes().unwrap();
    let store = Arc::new(EncryptedLocalStore::open(tmp.path(), k_local, 1024 * 1024).unwrap());
    let vfs = Arc::new(
        SpaceVfs::new(
            SpaceName::new("demo-space").unwrap(),
            Arc::clone(&store),
            Arc::new(OfflineChunkHydrator),
            ColdReadPolicy::default(),
        )
        .unwrap(),
    );

    let ws_a = WorkspaceName::new("agent-a").unwrap();
    let ws_b = WorkspaceName::new("agent-b").unwrap();
    vfs.activate_workspace_lease(&ws_a).unwrap();
    // Create ws-b directory but do NOT hold its lease (must be read-only!).
    vfs.activate_workspace_lease(&ws_b).unwrap();
    vfs.release_workspace_lease(&ws_b);

    // Populate virtual `repo/.git/kleya-space/allowed_signers` from a signed cert.
    let root_kp = HybridSigningKeyPair::generate().unwrap();
    let commit_kp = HybridSigningKeyPair::generate().unwrap();
    let cert = sign_commit_signing_cert(
        &root_kp,
        root_kp.space_id(),
        ws_a.clone(),
        1,
        IrohEndpointId::from_bytes([0x55; 32]),
        AuthorIdentity::new("Kleya Agent", "agent-a@example.com").unwrap(),
        commit_kp.public_key().clone(),
        1_760_000_000,
        1_760_086_400,
        None,
    )
    .unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&[1; 32], KeyId::FIRST);
    let access = first_access(&keys);
    vfs.update_allowed_signers(std::slice::from_ref(&cert), access.revocations())
        .unwrap();

    let server = NfsServer::bind(endpoint.clone(), Arc::clone(&vfs))
        .await
        .unwrap();
    let mut cli = RpcClient::connect(server.address()).await;
    let root_fh = cli.mount("demo-space", &server).await;

    // 1. Direct file creation inside `repo/` outside `.git`/`.jj` returns NFS3ERR_ACCES (13).
    let (s, repo_fh) = cli.lookup(&root_fh, "repo").await;
    assert_eq!(s, 0);
    let repo_fh = repo_fh.unwrap();
    let (stat, _) = cli.create_unchecked(&repo_fh, "README.md").await;
    assert_eq!(stat, NfsStat3::Acces as u32);

    // 2. Virtual `repo/.git/kleya-space/allowed_signers`: readable, writes fail with NFS3ERR_ROFS (30).
    let (_, git_fh) = cli.lookup(&repo_fh, ".git").await;
    let (_, ks_fh) = cli.lookup(&git_fh.unwrap(), "kleya-space").await;
    let (s, as_fh) = cli.lookup(&ks_fh.unwrap(), "allowed_signers").await;
    assert_eq!(s, 0);
    let as_fh = as_fh.unwrap();
    let (s, as_bytes) = cli.read_file(&as_fh, 0, 4096).await;
    assert_eq!(s, 0);
    let as_text = String::from_utf8(as_bytes).unwrap();
    assert!(as_text.contains("agent-a@example.com namespaces=\"git\""));
    let (s, _) = cli.write_file(&as_fh, 0, b"tamper").await;
    assert_eq!(s, NfsStat3::RoFs as u32);

    // 3. Non-leased workspace returns NFS3ERR_ROFS (30).
    let (_, ws_fh) = cli.lookup(&root_fh, "ws").await;
    let ws_fh = ws_fh.unwrap();
    let (_, readonly_ws_fh) = cli.lookup(&ws_fh, "agent-b").await;
    let (stat, _) = cli
        .create_unchecked(&readonly_ws_fh.unwrap(), "nope.txt")
        .await;
    assert_eq!(stat, NfsStat3::RoFs as u32);

    // 4. Leased workspace: idempotent CREATE3 EXCLUSIVE + monotonic wcc_data.
    let (_, ws_a_fh) = cli.lookup(&ws_fh, "agent-a").await;
    let ws_a_fh = ws_a_fh.unwrap();
    let verf1 = *b"verf0001";
    let verf2 = *b"verf0002";
    let (s1, fh1, wcc1) = cli.create_exclusive(&ws_a_fh, "index.lock", verf1).await;
    assert_eq!(s1, 0);
    let fh1 = fh1.unwrap();
    let wcc1 = wcc1.unwrap();
    assert!(
        wcc1.post_ctime > wcc1.pre_ctime,
        "wcc_data ctime must advance"
    );

    // Retrying with same createverf3 succeeds idempotently returning the same filehandle!
    let (s_retry, fh_retry, _) = cli.create_exclusive(&ws_a_fh, "index.lock", verf1).await;
    assert_eq!(s_retry, 0);
    assert_eq!(fh_retry.unwrap(), fh1);

    // Competing caller with different verifier gets NFS3ERR_EXIST (17)!
    let (s_compete, _, _) = cli.create_exclusive(&ws_a_fh, "index.lock", verf2).await;
    assert_eq!(s_compete, NfsStat3::Exist as u32);

    // 5. Multi-extent (> 64 KiB) write + read + exact wcc_data + disk encryption audit.
    let secret_marker = b"TOP_SECRET_WORKSPACE_PAYLOAD_999";
    let mut big_payload = vec![b'X'; 90_000];
    big_payload[100..100 + secret_marker.len()].copy_from_slice(secret_marker);
    big_payload[70_000..70_000 + secret_marker.len()].copy_from_slice(secret_marker);

    let (s, secret_fh) = cli.create_unchecked(&ws_a_fh, "secret_file_name.txt").await;
    assert_eq!(s, 0);
    let secret_fh = secret_fh.unwrap();
    let (s, wcc_w) = cli.write_file(&secret_fh, 0, &big_payload).await;
    assert_eq!(s, 0);
    let wcc_w = wcc_w.unwrap();
    assert!(wcc_w.post_ctime > wcc_w.pre_ctime);

    let (s, read_back) = cli.read_file(&secret_fh, 0, 100_000).await;
    assert_eq!(s, 0);
    assert_eq!(read_back, big_payload);

    // Audit host disk: NEITHER plaintext payload NOR filename may appear in meta.redb or upper/!
    assert!(
        !scan_dir_contains(tmp.path(), secret_marker),
        "plaintext secret leaked on disk!"
    );
    assert!(
        !scan_dir_contains(tmp.path(), b"secret_file_name.txt"),
        "plaintext filename leaked in redb!"
    );

    // 6. Atomic RENAME3 into `artifacts/` publishes immutable artifact -> in-place write = ROFS.
    let (_, art_fh) = cli.lookup(&root_fh, "artifacts").await;
    let art_fh = art_fh.unwrap();
    let (s, tmp_fh) = cli.create_unchecked(&art_fh, ".staging.bin").await;
    assert_eq!(s, 0);
    let tmp_fh = tmp_fh.unwrap();
    let (s, _) = cli.write_file(&tmp_fh, 0, b"release-binary-v1").await;
    assert_eq!(s, 0);
    let (s, from_wcc, to_wcc) = cli
        .rename(&art_fh, ".staging.bin", &art_fh, "release.bin")
        .await;
    assert_eq!(s, 0);
    assert!(from_wcc.unwrap().post_ctime > from_wcc.unwrap().pre_ctime);
    assert!(to_wcc.unwrap().post_ctime > to_wcc.unwrap().pre_ctime);
    let (_, pub_fh) = cli.lookup(&art_fh, "release.bin").await;
    let (s, _) = cli.write_file(&pub_fh.unwrap(), 0, b"overwrite").await;
    assert_eq!(s, NfsStat3::RoFs as u32);

    // 7. Offline `/shared/` exclusive claim fails closed with NFS3ERR_IO (5).
    vfs.set_online(false);
    let (_, shared_fh) = cli.lookup(&root_fh, "shared").await;
    let (s, _, _) = cli
        .create_exclusive(&shared_fh.unwrap(), "claim-1", *b"claim001")
        .await;
    assert_eq!(s, NfsStat3::Io as u32);

    // 8. Fencing active workspace immediately turns writes into NFS3ERR_ROFS (30).
    vfs.fence_workspace(&ws_a);
    let (s, _) = cli.write_file(&secret_fh, 0, b"after-fence").await;
    assert_eq!(s, NfsStat3::RoFs as u32);

    server.shutdown().await;
}

#[tokio::test]
async fn nfsv3_cold_read_jukebox_timeout_and_sparse_lru_hydration() {
    let dir = private_dir();
    for endpoint in endpoints(dir.path()) {
        nfsv3_cold_read_jukebox_timeout_and_sparse_lru_hydration_over(endpoint).await;
    }
}

async fn nfsv3_cold_read_jukebox_timeout_and_sparse_lru_hydration_over(endpoint: NfsEndpoint) {
    let tmp = tempfile::tempdir().unwrap();
    let k_local: [u8; 32] = random_bytes().unwrap();
    // Small cache budget (150 KiB) so LRU eviction is exercised on chunked reads.
    let store = Arc::new(EncryptedLocalStore::open(tmp.path(), k_local, 150 * 1024).unwrap());

    // Part A: Offline cold read returns NFS3ERR_JUKEBOX then NFS3ERR_IO after timeout.
    let vfs_offline = Arc::new(
        SpaceVfs::new(
            SpaceName::new("cold-space").unwrap(),
            Arc::clone(&store),
            Arc::new(OfflineChunkHydrator),
            ColdReadPolicy {
                jukebox_window: Duration::from_millis(40),
                timeout_window: Duration::from_millis(120),
            },
        )
        .unwrap(),
    );
    let missing_digest = Blake3Digest::hash(b"missing-remote-chunk");
    vfs_offline
        .seed_remote_file(
            "artifacts/cold.bin",
            0o444,
            10_000,
            InodePayload::SingleChunk {
                blake3: missing_digest,
            },
            None,
            true,
        )
        .unwrap();

    let server_off = NfsServer::bind(endpoint.clone(), vfs_offline)
        .await
        .unwrap();
    let mut cli_off = RpcClient::connect(server_off.address()).await;
    let root_fh = cli_off.mount("cold-space", &server_off).await;
    let (_, art_fh) = cli_off.lookup(&root_fh, "artifacts").await;
    let (_, cold_fh) = cli_off.lookup(&art_fh.unwrap(), "cold.bin").await;
    let cold_fh = cold_fh.unwrap();

    let (stat_jukebox, _) = cli_off.read_file(&cold_fh, 0, 4096).await;
    assert_eq!(stat_jukebox, NfsStat3::Jukebox as u32);
    tokio::time::sleep(Duration::from_millis(140)).await;
    let (stat_io, _) = cli_off.read_file(&cold_fh, 0, 4096).await;
    assert_eq!(stat_io, NfsStat3::Io as u32);
    server_off.shutdown().await;

    // Part B: Sparse chunked hydration fetches ONLY touched chunks and caches encrypted on disk.
    let mut big_bytes = vec![0u8; 300_000];
    blake3::Hasher::new_derive_key("sparse-lru-test")
        .finalize_xof()
        .fill(&mut big_bytes);
    let indexed = build_file_entry("dataset.bin", 0o444, 1, &big_bytes).unwrap();
    let chunk_map: BTreeMap<Blake3Digest, Vec<u8>> = indexed.chunks.into_iter().collect();
    let total_chunks = chunk_map.len();
    assert!(total_chunks >= 3);
    let hydrator = Arc::new(MapHydrator::new(chunk_map));
    let tmp2 = tempfile::tempdir().unwrap();
    let store2 = Arc::new(EncryptedLocalStore::open(tmp2.path(), k_local, 1024 * 1024).unwrap());
    let vfs_online = Arc::new(
        SpaceVfs::new(
            SpaceName::new("warm-space").unwrap(),
            store2,
            Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>,
            ColdReadPolicy::default(),
        )
        .unwrap(),
    );
    vfs_online
        .seed_remote_file(
            "artifacts/dataset.bin",
            0o444,
            big_bytes.len() as u64,
            indexed.entry.payload,
            indexed.manifest.map(|(_, refs)| refs),
            true,
        )
        .unwrap();

    let server_on = NfsServer::bind(endpoint.clone(), vfs_online).await.unwrap();
    let mut cli_on = RpcClient::connect(server_on.address()).await;
    let root_fh = cli_on.mount("warm-space", &server_on).await;
    let (_, art_fh) = cli_on.lookup(&root_fh, "artifacts").await;
    let (_, ds_fh) = cli_on.lookup(&art_fh.unwrap(), "dataset.bin").await;
    let ds_fh = ds_fh.unwrap();

    // Read only first 1024 bytes -> hydrates only 1 chunk (not all chunks!).
    let (s, first_kb) = cli_on.read_file(&ds_fh, 0, 1024).await;
    assert_eq!(s, 0);
    assert_eq!(first_kb, big_bytes[..1024]);
    assert_eq!(hydrator.fetched.read().unwrap().len(), 1);

    // Second read hits encrypted local NVMe LRU cache -> zero additional hydrator fetches!
    let (s, second_kb) = cli_on.read_file(&ds_fh, 0, 1024).await;
    assert_eq!(s, 0);
    assert_eq!(second_kb, big_bytes[..1024]);
    assert_eq!(hydrator.fetched.read().unwrap().len(), 1);

    server_on.shutdown().await;
}

#[tokio::test]
async fn nfsv3_adversarial_hardlinks_cycles_stale_handles_and_prefetch() {
    let dir = private_dir();
    for endpoint in endpoints(dir.path()) {
        nfsv3_adversarial_hardlinks_cycles_stale_handles_and_prefetch_over(endpoint).await;
    }
}

#[allow(clippy::too_many_lines)]
async fn nfsv3_adversarial_hardlinks_cycles_stale_handles_and_prefetch_over(endpoint: NfsEndpoint) {
    let tmp = tempfile::tempdir().unwrap();
    let k_local: [u8; 32] = random_bytes().unwrap();
    let store = Arc::new(EncryptedLocalStore::open(tmp.path(), k_local, 8 * 1024 * 1024).unwrap());

    let sib_a = vec![b'A'; 8_000];
    let sib_b = vec![b'B'; 8_000];
    let da = Blake3Digest::hash(&sib_a);
    let db = Blake3Digest::hash(&sib_b);
    let mut chunks = BTreeMap::new();
    chunks.insert(da, sib_a.clone());
    chunks.insert(db, sib_b.clone());
    let hydrator = Arc::new(MapHydrator::new(chunks));

    let vfs = Arc::new(
        SpaceVfs::new(
            SpaceName::new("adv-space").unwrap(),
            Arc::clone(&store),
            Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>,
            ColdReadPolicy::default(),
        )
        .unwrap(),
    );
    let ws_a = WorkspaceName::new("ws-a").unwrap();
    let ws_b = WorkspaceName::new("ws-b").unwrap();
    vfs.activate_workspace_lease(&ws_a).unwrap();
    vfs.activate_workspace_lease(&ws_b).unwrap();

    vfs.seed_remote_file(
        "artifacts/dir/file_a.bin",
        0o444,
        sib_a.len() as u64,
        InodePayload::SingleChunk { blake3: da },
        None,
        true,
    )
    .unwrap();
    vfs.seed_remote_file(
        "artifacts/dir/file_b.bin",
        0o444,
        sib_b.len() as u64,
        InodePayload::SingleChunk { blake3: db },
        None,
        true,
    )
    .unwrap();

    let server = NfsServer::bind(endpoint.clone(), Arc::clone(&vfs))
        .await
        .unwrap();
    let mut cli = RpcClient::connect(server.address()).await;
    let root_fh = cli.mount("adv-space", &server).await;

    // 1. FSSTAT3 on stale/wrong-mount filehandle returns NFS3ERR_STALE (70).
    let stale_fh = [0xFFu8; 32];
    assert_eq!(cli.fsstat(&stale_fh).await, NfsStat3::Stale as u32);

    // 2. Virtual `repo/.git/kleya-space` directory cannot be removed or modified (`ROFS`).
    let (_, repo_fh) = cli.lookup(&root_fh, "repo").await;
    let (_, git_fh) = cli.lookup(&repo_fh.unwrap(), ".git").await;
    let git_fh = git_fh.unwrap();
    assert_eq!(
        cli.rmdir(&git_fh, "kleya-space").await,
        NfsStat3::RoFs as u32
    );

    // 3. Directory RENAME3 into own descendant fails with NFS3ERR_INVAL (22).
    let (_, ws_fh) = cli.lookup(&root_fh, "ws").await;
    let ws_fh = ws_fh.unwrap();
    let (_, alpha_ws_fh) = cli.lookup(&ws_fh, "ws-a").await;
    let alpha_ws_fh = alpha_ws_fh.unwrap();
    let (_, beta_ws_fh) = cli.lookup(&ws_fh, "ws-b").await;
    let beta_ws_fh = beta_ws_fh.unwrap();

    let (s, dir_p) = cli.mkdir(&alpha_ws_fh, "parent").await;
    assert_eq!(s, 0);
    let dir_p = dir_p.unwrap();
    let (s, dir_c) = cli.mkdir(&dir_p, "child").await;
    assert_eq!(s, 0);
    let dir_c = dir_c.unwrap();
    let (s_cycle, _, _) = cli.rename(&alpha_ws_fh, "parent", &dir_c, "sub").await;
    assert_eq!(s_cycle, NfsStat3::Inval as u32);

    // 4. Cross-workspace hard link fails with NFS3ERR_XDEV (18); same-workspace hard link
    // survives unlinking + rmdir of its original directory and remains writable!
    let (s, tmp_dir) = cli.mkdir(&alpha_ws_fh, "staging").await;
    assert_eq!(s, 0);
    let tmp_dir = tmp_dir.unwrap();
    let (s, orig_fh) = cli.create_unchecked(&tmp_dir, "obj.tmp").await;
    assert_eq!(s, 0);
    let orig_fh = orig_fh.unwrap();
    assert_eq!(
        cli.link(&orig_fh, &beta_ws_fh, "cross_ws_link").await,
        NfsStat3::XDev as u32
    );
    assert_eq!(cli.link(&orig_fh, &alpha_ws_fh, "kept.dat").await, 0);
    assert_eq!(cli.remove(&tmp_dir, "obj.tmp").await, 0);
    assert_eq!(cli.rmdir(&alpha_ws_fh, "staging").await, 0);
    let (s_write_after, _) = cli.write_file(&orig_fh, 0, b"still-writable").await;
    assert_eq!(s_write_after, 0);

    // 5. Published artifact cannot be unlinked (`REMOVE3 -> ROFS`), AND concurrent cold reads
    // hydrate cleanly while prefetching sibling SingleChunk files in the background!
    let (_, art_fh) = cli.lookup(&root_fh, "artifacts").await;
    let (_, art_dir_fh) = cli.lookup(&art_fh.unwrap(), "dir").await;
    let art_dir_fh = art_dir_fh.unwrap();
    assert_eq!(
        cli.remove(&art_dir_fh, "file_a.bin").await,
        NfsStat3::RoFs as u32
    );
    let (_, fa_fh) = cli.lookup(&art_dir_fh, "file_a.bin").await;
    let fa_fh = fa_fh.unwrap();

    // Fire 6 concurrent cold READ3 requests on `file_a.bin` to verify race-free atomic cache writes.
    let addr = server.address().clone();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let fh_clone = fa_fh.clone();
        let addr = addr.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = RpcClient::connect(&addr).await;
            c.read_file(&fh_clone, 0, 16_384).await
        }));
    }
    for t in tasks {
        let (st, bytes) = t.await.unwrap();
        assert_eq!(st, 0);
        assert_eq!(bytes, sib_a);
    }

    // Allow background directory prefetch task to warm `file_b.bin` into local cache.
    for _ in 0..20 {
        if store.get_cached_chunk(&db).unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        store.get_cached_chunk(&db).unwrap().as_deref(),
        Some(sib_b.as_slice()),
        "expected first cold read in directory to prefetch sibling SingleChunk file"
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_misses_nothing_when_entries_go_while_it_is_read() {
    const FILES: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let vfs = support::space(dir.path(), "alpha", Arc::new(OfflineChunkHydrator));
    let dev = WorkspaceName::new("dev").unwrap();
    vfs.activate_workspace_lease(&dev).unwrap();
    let ws = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    let how = || CreateHow3::Unchecked(SAttr3::default());
    for index in 0..FILES {
        vfs.create(ws, &format!("file-{index}"), how())
            .await
            .unwrap();
    }
    let (mut seen, mut cookie) = (BTreeSet::new(), 0);
    loop {
        let listed = vfs.readdir(ws, cookie).unwrap().entries;
        let page: Vec<_> = listed.into_iter().take(7).collect();
        let Some(last) = page.last() else {
            break;
        };
        assert!(last.cookie > cookie && last.cookie < 1 << 63);
        cookie = last.cookie;
        for entry in page {
            assert!(seen.insert(entry.name.clone()), "{} came twice", entry.name);
            if !entry.name.starts_with('.') {
                vfs.remove(ws, &entry.name).await.unwrap();
            }
        }
    }
    assert_eq!(seen.len(), FILES + 2);
    let left: Vec<_> = vfs.readdir(ws, 0).unwrap().entries;
    assert_eq!(left.len(), 2);
}

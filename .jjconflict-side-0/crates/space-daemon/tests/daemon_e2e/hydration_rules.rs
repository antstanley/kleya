//! Rules that say which sources a host may read chunks from, and what `status` reports about them.

use super::{
    connections::{Host, PATIENCE},
    *,
};
use space_core::model::{
    ChunkSourceId, HydrationPolicy, HydrationRule, HydrationSourceStatus, HydrationStatus,
    HydrationStrategy,
};
use space_nfs::proto::NfsStat3;

async fn attach_at(host: &Host, auth: &SpaceAuthority, site: &str) {
    let enroll = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let enroll = ipc_request(host.daemon.control_socket(), &enroll).await;
    let site = Some(site.parse().unwrap());
    let request = auth.build_attach_request_at(site, &enroll.unwrap(), None);
    let attached = ipc_request(host.daemon.control_socket(), &request).await;
    assert_eq!(attached.unwrap(), SpaceIpcResponse::Ok);
    let mesh = host.daemon.daemon().mesh();
    wait_until(PATIENCE, || async { mesh.is_registered() }).await;
}

/// The part of `status` that is about sources and the cache.
pub(super) async fn hydration_status(daemon: &RunningDaemon) -> HydrationStatus {
    let status = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ipc_request(daemon.control_socket(), &status).await;
    let SpaceIpcResponse::Status { hydration, .. } = answer.unwrap() else {
        panic!("no status");
    };
    *hydration.unwrap()
}

async fn status(host: &Host) -> HydrationStatus {
    hydration_status(&host.daemon).await
}

/// What `host` reports about `peer`.
async fn source(host: &Host, peer: &Host) -> HydrationSourceStatus {
    let id = ChunkSourceId::Peer(peer.kleyad.endpoint_id);
    let sources = status(host).await.sources;
    sources.into_iter().find(|at| at.source == id).unwrap()
}

/// Read a file whose only chunk is `content`.
async fn read(host: &Host, content: &[u8]) -> Result<Vec<u8>, NfsStat3> {
    let vfs = host.daemon.daemon().vfs().await.unwrap();
    let blake3 = Blake3Digest::hash(content);
    let payload = InodePayload::SingleChunk { blake3 };
    let size = content.len() as u64;
    let path = "artifacts/data.bin";
    let ino = vfs.seed_remote_file(path, 0o444, size, payload, None, true);
    let ino = ino.unwrap();
    let count = u32::try_from(content.len()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match vfs.read(ino, 0, count).await {
            Ok(read) => return Ok(read.data),
            // The client asks again.
            Err((NfsStat3::Jukebox, _)) => assert!(tokio::time::Instant::now() < deadline),
            Err((stat, _)) => return Err(stat),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_that_a_rule_excludes_by_its_site_is_not_asked_and_the_read_is_counted() {
    let mut auth = SpaceAuthority::new("alpha", 0x35);
    auth.config.hydration = Some(HydrationPolicy {
        local_site: None,
        rules: vec![HydrationRule {
            reader: "office".parse().unwrap(),
            source: "home".parse().unwrap(),
            strategy: HydrationStrategy::Never,
            max_concurrency: None,
        }],
    });
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let (home, office) = (Host::start(&store).await, Host::start(&store).await);
    attach_at(&home, &auth, "home").await;
    attach_at(&office, &auth, "office").await;
    office.dials(&[&home]).await;
    let content = b"only at home ".repeat(2_000);
    home.daemon.daemon().publish_chunk(&content).unwrap();

    let reported = status(&office).await;
    assert_eq!(reported.site, Some("office".parse().unwrap()));
    assert_eq!(reported.sources.len(), 2);
    assert_eq!(reported.policy_blocked_reads, 0);
    // The label comes from the grant that the peer has shown in the handshake.
    let excluded = source(&office, &home).await;
    assert_eq!(excluded.site, Some("home".parse().unwrap()));
    assert_eq!(excluded.strategy, HydrationStrategy::Never);

    assert_eq!(read(&office, &content).await, Err(NfsStat3::Io));
    let refused = source(&office, &home).await;
    assert_eq!((refused.hits, refused.misses, refused.failures), (0, 0, 0));
    assert_eq!(status(&office).await.policy_blocked_reads, 1);

    // Other rules, and other labels, hold from the next attach.
    attach_at(&office, &auth, "train").await;
    office.dials(&[&home]).await;
    assert_eq!(read(&office, &content).await.unwrap(), content);
    let asked = source(&office, &home).await;
    assert_eq!(
        (asked.strategy, asked.hits),
        (HydrationStrategy::Adaptive, 1)
    );
    let reported = status(&office).await;
    assert_eq!(reported.site, Some("train".parse().unwrap()));
    assert!(reported.cache.used_bytes > 0);
    office.stop().await;
    home.stop().await;
}

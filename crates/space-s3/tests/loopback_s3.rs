//! Loopback HTTP/1.1 mock S3 integration tests for `space-s3`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use space_core::{
    crypto::{
        open_envelope, s3_keys, sign_space_grant, verify_quarantine_record, HybridSigningKeyPair,
        SpaceDomainKeys,
    },
    leases::{FlushOutcome, GitRefLockManager, WorkspaceLeaseManager},
    limits::GIT_LOCK_TTL_SECONDS,
    model::{
        Blake3Digest, GrantRole, IrohEndpointId, LeaseMode, SealedEnvelope, VcsMode, WorkspaceName,
    },
    packlet::{decode_chunk_frame, decode_header, parse_prefix, PackletBuilder},
    ports::{ObjectStore, PutCondition},
    SpaceError,
};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

#[derive(Debug, Clone)]
struct RequestLog {
    method: String,
    target: String,
    range: Option<String>,
}

#[derive(Debug, Clone)]
struct MockObj {
    bytes: Vec<u8>,
    etag: String,
}

#[derive(Default)]
struct MockS3State {
    objects: RwLock<BTreeMap<String, MockObj>>,
    etag_seq: AtomicU64,
    requests: RwLock<Vec<RequestLog>>,
}

impl MockS3State {
    fn next_etag(&self) -> String {
        let n = self.etag_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("\"s3etag-{n:016x}\"")
    }
}

struct MockS3Server {
    endpoint_url: String,
    state: Arc<MockS3State>,
    handle: JoinHandle<()>,
}

impl MockS3Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(MockS3State::default());
        let state_bg = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&state_bg);
                tokio::spawn(async move {
                    let _ = handle_conn(stream, st).await;
                });
            }
        });
        Self {
            endpoint_url: format!("http://{addr}"),
            state,
            handle,
        }
    }

    async fn store(&self, bucket: &str, prefix: &str) -> S3ObjectStore {
        S3ObjectStore::from_config(&S3StoreConfig {
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
            endpoint_url: Some(self.endpoint_url.clone()),
            region: Some("eu-west-1".to_owned()),
            force_path_style: Some(true),
            static_credentials: Some(StaticS3Credentials {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
                session_token: None,
            }),
        })
        .await
        .unwrap()
    }

    fn logged_requests(&self) -> Vec<RequestLog> {
        self.state.requests.read().unwrap().clone()
    }
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked_body(raw: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let rem = raw.get(pos..)?;
        let line_end = rem.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&rem[..line_end]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        pos += line_end + 2;
        if chunk_len == 0 {
            // Consume trailers ending in \r\n (or empty \r\n).
            let after = raw.get(pos..)?;
            if after.starts_with(b"\r\n") {
                return Some((out, pos + 2));
            }
            let end_trailers = after.windows(4).position(|w| w == b"\r\n\r\n")?;
            return Some((out, pos + end_trailers + 4));
        }
        if raw.len() < pos + chunk_len + 2 {
            return None;
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len + 2;
    }
}

async fn handle_conn(mut stream: TcpStream, state: Arc<MockS3State>) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(8192);
    loop {
        let header_end = loop {
            if let Some(idx) = find_header_end(&buf) {
                break idx;
            }
            let mut tmp = [0u8; 4096];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_str.split("\r\n");
        let Some(req_line) = lines.next() else {
            return Ok(());
        };
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();

        let mut headers = BTreeMap::<String, String>::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }

        let body_start = header_end + 4;
        let is_chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
            || headers
                .get("content-encoding")
                .is_some_and(|v| v.to_ascii_lowercase().contains("aws-chunked"));

        let (body, consumed) = if is_chunked {
            loop {
                if let Some((decoded, used)) = decode_chunked_body(&buf[body_start..]) {
                    break (decoded, body_start + used);
                }
                let mut tmp = [0u8; 4096];
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
        } else {
            let content_len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while buf.len() < body_start + content_len {
                let mut tmp = [0u8; 4096];
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            (
                buf[body_start..body_start + content_len].to_vec(),
                body_start + content_len,
            )
        };
        buf.drain(..consumed);

        state.requests.write().unwrap().push(RequestLog {
            method: method.clone(),
            target: target.clone(),
            range: headers.get("range").cloned(),
        });

        let resp = dispatch_s3(&state, &method, &target, &headers, body);
        stream.write_all(&resp).await?;
        stream.flush().await?;
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn http_response(status: &str, extra_headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("\r\n");
    let mut bytes = resp.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn xml_error(status: &str, code: &str, msg: &str) -> Vec<u8> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{msg}</Message></Error>"
    );
    http_response(
        status,
        &[("Content-Type", "application/xml".to_owned())],
        body.as_bytes(),
    )
}

#[allow(clippy::too_many_lines)]
fn dispatch_s3(
    state: &MockS3State,
    method: &str,
    target: &str,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) -> Vec<u8> {
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let path = percent_decode(raw_path.trim_start_matches('/'));

    // ListObjectsV2: GET /<bucket>?list-type=2...
    if method == "GET" && raw_query.contains("list-type=2") {
        let bucket = path.trim_end_matches('/');
        let mut prefix = String::new();
        for pair in raw_query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "prefix" {
                    prefix = percent_decode(v);
                }
            }
        }
        let guard = state.objects.read().unwrap();
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{bucket}</Name><Prefix>{prefix}</Prefix><IsTruncated>false</IsTruncated>"
        );
        let full_bucket_prefix = format!("{bucket}/");
        for (full_key, obj) in guard.iter() {
            if let Some(key_in_bucket) = full_key.strip_prefix(&full_bucket_prefix) {
                if key_in_bucket.starts_with(&prefix) {
                    let _ = write!(
                        xml,
                        "<Contents><Key>{key_in_bucket}</Key><ETag>{}</ETag><Size>{}</Size></Contents>",
                        obj.etag,
                        obj.bytes.len()
                    );
                }
            }
        }
        xml.push_str("</ListBucketResult>");
        return http_response(
            "200 OK",
            &[("Content-Type", "application/xml".to_owned())],
            xml.as_bytes(),
        );
    }

    match method {
        "PUT" => {
            let mut guard = state.objects.write().unwrap();
            if headers.get("if-none-match").is_some_and(|v| v == "*") && guard.contains_key(&path) {
                return xml_error(
                    "412 Precondition Failed",
                    "PreconditionFailed",
                    "At least one of the pre-conditions you specified did not hold",
                );
            }
            if let Some(expected) = headers.get("if-match") {
                match guard.get(&path) {
                    Some(existing) if &existing.etag == expected => {}
                    _ => {
                        return xml_error(
                            "412 Precondition Failed",
                            "PreconditionFailed",
                            "ETag mismatch",
                        );
                    }
                }
            }
            let etag = state.next_etag();
            guard.insert(
                path,
                MockObj {
                    bytes: body,
                    etag: etag.clone(),
                },
            );
            http_response("200 OK", &[("ETag", etag)], b"")
        }
        "GET" => {
            let guard = state.objects.read().unwrap();
            let Some(obj) = guard.get(&path) else {
                return xml_error(
                    "404 Not Found",
                    "NoSuchKey",
                    "The specified key does not exist",
                );
            };
            if let Some(range) = headers.get("range") {
                if let Some(spec) = range.strip_prefix("bytes=") {
                    if let Some((s_str, e_str)) = spec.split_once('-') {
                        let start: usize = s_str.parse().unwrap_or(0);
                        let end: usize = e_str
                            .parse::<usize>()
                            .unwrap_or(obj.bytes.len().saturating_sub(1))
                            .min(obj.bytes.len().saturating_sub(1));
                        if start < obj.bytes.len() && end >= start {
                            let slice = &obj.bytes[start..=end];
                            return http_response(
                                "206 Partial Content",
                                &[
                                    ("ETag", obj.etag.clone()),
                                    (
                                        "Content-Range",
                                        format!("bytes {start}-{end}/{}", obj.bytes.len()),
                                    ),
                                ],
                                slice,
                            );
                        }
                    }
                }
            }
            http_response("200 OK", &[("ETag", obj.etag.clone())], &obj.bytes)
        }
        "DELETE" => {
            state.objects.write().unwrap().remove(&path);
            http_response("204 No Content", &[], b"")
        }
        _ => xml_error("405 Method Not Allowed", "MethodNotAllowed", "unsupported"),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn s3_conditional_writes_lease_fencing_and_anonymized_paths() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "spaces/alpha").await;

    let root = HybridSigningKeyPair::generate().unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&[0x77; 32]);
    let kp_a = HybridSigningKeyPair::generate().unwrap();
    let kp_b = HybridSigningKeyPair::generate().unwrap();
    let ep_a = IrohEndpointId::from_bytes([0x1A; 32]);
    let ep_b = IrohEndpointId::from_bytes([0x2B; 32]);
    let ws = WorkspaceName::new("secret-ws").unwrap();
    let now = 1_760_000_000u64;

    let grant_a = sign_space_grant(
        &root,
        ep_a,
        kp_a.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        now,
        now + 3600,
    )
    .unwrap();
    let grant_b = sign_space_grant(
        &root,
        ep_b,
        kp_b.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        now,
        now + 3600,
    )
    .unwrap();

    let mgr = WorkspaceLeaseManager::new(root.space_id(), root.public_key(), &keys, &store);
    let initial_snap = Blake3Digest::hash(b"snap-0");
    let (l1, _) = mgr
        .create_initial(
            &root,
            None,
            ws.clone(),
            None,
            LeaseMode::Optimistic,
            VcsMode::Both,
            initial_snap,
            now,
        )
        .await
        .unwrap();
    assert_eq!(l1.epoch, 1);

    // Duplicate create rejected by S3 If-None-Match: "*" -> AlreadyExists.
    assert!(matches!(
        mgr.create_initial(
            &root,
            None,
            ws.clone(),
            None,
            LeaseMode::Optimistic,
            VcsMode::Both,
            initial_snap,
            now,
        )
        .await,
        Err(SpaceError::AlreadyExists { .. })
    ));

    // A attaches -> epoch 2; B takes over -> epoch 3; A flushes with stale ETag -> 412 -> Quarantine!
    let (_, etag_a) = mgr
        .attach(
            &kp_a,
            Some(grant_a.clone()),
            &ws,
            ep_a,
            LeaseMode::Optimistic,
            false,
            now,
        )
        .await
        .unwrap();
    let (l3, _) = mgr
        .attach(
            &kp_b,
            Some(grant_b),
            &ws,
            ep_b,
            LeaseMode::Optimistic,
            true,
            now,
        )
        .await
        .unwrap();
    assert_eq!(l3.epoch, 3);

    let outcome = mgr
        .flush_or_fence(
            &kp_a,
            Some(grant_a),
            &ws,
            ep_a,
            2,
            etag_a,
            LeaseMode::Optimistic,
            VcsMode::Both,
            Blake3Digest::hash(b"orphan"),
            now,
        )
        .await
        .unwrap();
    match outcome {
        FlushOutcome::Fenced {
            quarantine,
            quarantine_key,
            winning_lease,
        } => {
            assert_eq!(quarantine.fenced_epoch, 2);
            assert_eq!(winning_lease.epoch, 3);
            let stored = store.get(&quarantine_key).await.unwrap().unwrap();
            let env: SealedEnvelope = serde_json::from_slice(&stored.bytes).unwrap();
            let rec = open_envelope(&keys, b"kleya-space-quarantine-v1", &env).unwrap();
            verify_quarantine_record(&rec, &root.space_id(), root.public_key(), now).unwrap();
        }
        FlushOutcome::Flushed { .. } => panic!("expected 412 fencing"),
    }

    // Verify NO HTTP path leaked plaintext workspace name ("secret-ws").
    for req in srv.logged_requests() {
        assert!(
            !req.target.contains("secret-ws"),
            "plaintext workspace leaked in S3 URI: {}",
            req.target
        );
    }
}

#[tokio::test]
async fn s3_git_lock_contention_and_stale_ttl_recovery() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "p1").await;
    let root = HybridSigningKeyPair::generate().unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&[0x44; 32]);
    let ep_a = IrohEndpointId::from_bytes([0x01; 32]);
    let ep_b = IrohEndpointId::from_bytes([0x02; 32]);
    let ws = WorkspaceName::new("git-ws").unwrap();
    let now = 1_760_000_000u64;

    let locks = GitRefLockManager::new(root.space_id(), root.public_key(), &keys, &store);
    locks
        .acquire(&root, None, ep_a, ws.clone(), now)
        .await
        .unwrap();

    // Contending acquire before TTL fails with Conflict.
    assert!(matches!(
        locks
            .acquire(
                &root,
                None,
                ep_b,
                ws.clone(),
                now + GIT_LOCK_TTL_SECONDS - 1
            )
            .await,
        Err(SpaceError::Conflict { .. })
    ));

    // After GIT_LOCK_TTL_SECONDS, stale lock is atomically replaced via If-Match.
    let (new_lock, _) = locks
        .acquire(&root, None, ep_b, ws, now + GIT_LOCK_TTL_SECONDS)
        .await
        .unwrap();
    assert_eq!(new_lock.holder, ep_b);
    locks.release().await.unwrap();
    assert!(store.get(s3_keys::git_lock()).await.unwrap().is_none());
}

#[tokio::test]
async fn s3_single_chunk_spack_range_hydration() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "pack-prefix").await;
    let keys = SpaceDomainKeys::derive_from_master(&[0x99; 32]);

    let c0 = b"chunk-zero-payload-".repeat(1_000);
    let c1 = b"chunk-one-target-payload-".repeat(1_200);
    let c2 = b"chunk-two-payload-".repeat(900);
    let d0 = Blake3Digest::hash(&c0);
    let d1 = Blake3Digest::hash(&c1);
    let d2 = Blake3Digest::hash(&c2);

    let mut builder = PackletBuilder::new();
    builder.push_chunk(d0, c0).unwrap();
    builder.push_chunk(d1, c1.clone()).unwrap();
    builder.push_chunk(d2, c2).unwrap();
    let packlet = builder.finish(&keys).unwrap();
    let key = s3_keys::packlet(&packlet.packlet_blake3);

    store
        .put(&key, packlet.bytes.clone(), PutCondition::IfNoneMatchStar)
        .await
        .unwrap();

    // Hydrate ONLY `d1` using HTTP Range requests.
    let prefix = store.get_range(&key, 0, 39).await.unwrap().unwrap();
    let (hdr_len, salt) = parse_prefix(&prefix).unwrap();
    let hdr_raw = store
        .get_range(&key, 40, 40 + u64::from(hdr_len) - 1)
        .await
        .unwrap()
        .unwrap();
    let hdr = decode_header(&keys, &salt, &hdr_raw).unwrap();
    let (idx, entry) = hdr
        .entries
        .iter()
        .enumerate()
        .find(|(_, e)| e.chunk == d1)
        .expect("d1 in header");
    let frame = store
        .get_range(
            &key,
            entry.frame_offset,
            entry.frame_offset + u64::from(entry.frame_len) - 1,
        )
        .await
        .unwrap()
        .unwrap();
    let plain = decode_chunk_frame(&keys, &salt, idx, entry, &frame).unwrap();
    assert_eq!(plain, c1);

    // Confirm EVERY GET against the packlet carried a Range header (zero full-packlet GETs!).
    let packlet_gets: Vec<RequestLog> = srv
        .logged_requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.target.contains(".spack"))
        .collect();
    assert_eq!(packlet_gets.len(), 3);
    assert!(packlet_gets.iter().all(|r| r.range.is_some()));
}

#[tokio::test]
async fn s3_prefix_scoping_list_delete_and_not_found() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "/scoped/space/").await;

    assert!(store.get("missing.sealed").await.unwrap().is_none());
    assert!(store
        .get_range("missing.sealed", 0, 10)
        .await
        .unwrap()
        .is_none());

    let e1 = store
        .put(
            "peers/bbb.sealed",
            b"p2".to_vec(),
            PutCondition::Unconditional,
        )
        .await
        .unwrap();
    let _ = store
        .put(
            "peers/aaa.sealed",
            b"p1".to_vec(),
            PutCondition::Unconditional,
        )
        .await
        .unwrap();
    let _ = store
        .put(
            "other/ccc.sealed",
            b"o1".to_vec(),
            PutCondition::Unconditional,
        )
        .await
        .unwrap();

    let peers = store.list("peers/").await.unwrap();
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].key, "peers/aaa.sealed");
    assert_eq!(peers[1].key, "peers/bbb.sealed");
    assert_eq!(peers[1].etag, e1);

    store.delete("peers/aaa.sealed").await.unwrap();
    store.delete("peers/aaa.sealed").await.unwrap(); // idempotent
    assert_eq!(store.list("peers/").await.unwrap().len(), 1);
}

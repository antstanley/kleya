//! Loopback HTTP/1.1 mock S3 integration tests for `space-s3`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use aws_smithy_types::{date_time::Format, DateTime};
use space_core::{
    authority::RecordAuthority,
    crypto::{s3_keys, sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::{first_access, InMemoryLeaseMarks},
    leases::{FlushOutcome, FlushStart, GitRefLockManager, HeldLease, WorkspaceLeaseManager},
    limits::{ACCESS_RECORD_BYTES_MAX, GIT_LOCK_TTL_SECONDS, PACKLET_PREFIX_BYTES},
    model::{
        Blake3Digest, GrantRole, IrohEndpointId, KeyId, LeaseMode, SpaceName, VcsMode,
        WorkspaceName,
    },
    packlet::{decode_chunk_frame, decode_header, parse_prefix, PackletBuilder},
    ports::{ConditionalObject, ObjectData, ObjectStore, PutCondition},
    RecordTimeReason, SpaceError,
};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};

#[derive(Debug, Clone)]
struct RequestLog {
    method: String,
    target: String,
    range: Option<String>,
    if_match: Option<String>,
}

#[derive(Debug, Clone)]
struct MockObj {
    bytes: Vec<u8>,
    etag: String,
    stored_at: u64,
    /// Number of parts of a multipart upload, reported only when a part is requested.
    parts: Option<usize>,
}

/// What the server sends in place of a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Times {
    #[default]
    Correct,
    Missing,
    Malformed,
}

impl Times {
    /// Render `unix` for a header or a listing, or `None` to leave the time out.
    fn render(self, unix: u64, format: Format) -> Option<String> {
        match self {
            Self::Correct => {
                let time = DateTime::from_secs(i64::try_from(unix).unwrap());
                Some(time.fmt(format).unwrap())
            }
            Self::Missing => None,
            Self::Malformed => Some("yesterday".to_owned()),
        }
    }
}

/// How the server answers a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Listings {
    #[default]
    OnePage,
    /// One object per page.
    Paged,
    /// The first page says that there are more, but not how to ask for them.
    CutOff,
    /// Objects have no size.
    NoSize,
    /// This many pages without an object come first, as after many deletions in a bucket with
    /// versions.
    EmptyFirst(usize),
    /// The first object of the bucket is sent, whatever was asked for.
    Stray,
    /// Every listing has this status and this code.
    Refused(&'static str, &'static str),
    /// Every listing is answered with `200 OK` and this body.
    Body(&'static str),
}

/// How the server treats `If-None-Match` in a `GET`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReadConditions {
    #[default]
    Honored,
    /// The object is always sent.
    Ignored,
    /// The object is never sent, whether the request has a condition or not.
    AlwaysUnmodified,
}

const START: u64 = 1_760_000_000;

#[derive(Default)]
struct MockS3State {
    /// The server's clock in seconds after `START`; it has nothing to do with this host's.
    elapsed: AtomicU64,
    times: RwLock<Times>,
    listings: RwLock<Listings>,
    conditions: RwLock<ReadConditions>,
    /// Whether every request for one object is refused.
    refuses_objects: AtomicBool,
    objects: RwLock<BTreeMap<String, MockObj>>,
    etag_seq: AtomicU64,
    requests: RwLock<Vec<RequestLog>>,
    /// If set, each `PIECE_BYTES` of a reply wait for one notification.
    pieces: RwLock<Option<Arc<Notify>>>,
}

const PIECE_BYTES: usize = 4_096;

impl MockS3State {
    fn next_etag(&self) -> String {
        let n = self.etag_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("\"{n:032x}\"")
    }

    fn now(&self) -> u64 {
        START + self.elapsed.load(Ordering::SeqCst)
    }

    fn time_header(&self, name: &'static str, unix: u64) -> Option<(&'static str, String)> {
        let times = *self.times.read().unwrap();
        Some((name, times.render(unix, Format::HttpDate)?))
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

    fn advance(&self, seconds: u64) {
        self.state.elapsed.fetch_add(seconds, Ordering::SeqCst);
    }

    fn set_times(&self, times: Times) {
        *self.state.times.write().unwrap() = times;
    }

    fn update(&self, path: &str, change: impl FnOnce(&mut MockObj)) {
        change(self.state.objects.write().unwrap().get_mut(path).unwrap());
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
            if_match: headers.get("if-match").cloned(),
        });

        let resp = dispatch_s3(&state, &method, &target, &headers, body);
        let resp = with_date(&state, resp);
        let pieces = state.pieces.read().unwrap().clone();
        for piece in resp.chunks(PIECE_BYTES) {
            if let Some(next) = &pieces {
                next.notified().await;
            }
            stream.write_all(piece).await?;
            stream.flush().await?;
        }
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

/// Add the server's time, which S3 sends with every response including errors.
fn with_date(state: &MockS3State, resp: Vec<u8>) -> Vec<u8> {
    let Some((name, value)) = state.time_header("Date", state.now()) else {
        return resp;
    };
    let line_end = resp.windows(2).position(|w| w == b"\r\n").unwrap() + 2;
    let mut out = resp[..line_end].to_vec();
    out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    out.extend_from_slice(&resp[line_end..]);
    out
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
        let query = |name: &str| {
            let mut pairs = raw_query.split('&').filter_map(|pair| pair.split_once('='));
            pairs
                .find(|(k, _)| *k == name)
                .map(|(_, v)| percent_decode(v))
        };
        let prefix = query("prefix").unwrap_or_default();
        let after = query("continuation-token").unwrap_or_default();
        let listings = *state.listings.read().unwrap();
        if let Listings::Refused(status, code) = listings {
            return xml_error(status, code, "words of the store");
        }
        if let Listings::Body(body) = listings {
            return http_response("200 OK", &[], body.as_bytes());
        }
        let skipped: usize = after
            .strip_prefix("skip-")
            .map_or(0, |n| n.parse().unwrap());
        if matches!(listings, Listings::EmptyFirst(pages) if skipped < pages) {
            let next = skipped + 1;
            let xml = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>skip-{next}</NextContinuationToken></ListBucketResult>"
            );
            return http_response("200 OK", &[], xml.as_bytes());
        }
        let after = if skipped > 0 { String::new() } else { after };
        let prefix = match listings {
            Listings::Stray => String::new(),
            _ => prefix,
        };
        let max_keys = query("max-keys").map_or(usize::MAX, |max| max.parse().unwrap());
        let guard = state.objects.read().unwrap();
        let full_bucket_prefix = format!("{bucket}/");
        let matching = guard.iter().filter_map(|(full_key, obj)| {
            let key = full_key.strip_prefix(&full_bucket_prefix)?;
            (key.starts_with(&prefix) && *key > *after).then_some((key, obj))
        });
        let matching: Vec<_> = matching.collect();
        let paged = matches!(listings, Listings::Paged | Listings::CutOff);
        let page = &matching[..matching.len().min(if paged { 1 } else { max_keys })];
        let truncated = page.len() < matching.len();
        let escaped = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;");
        let prefix = escaped(&prefix);
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{bucket}</Name><Prefix>{prefix}</Prefix><IsTruncated>{truncated}</IsTruncated>"
        );
        if let (true, Listings::Paged, Some((last, _))) = (truncated, listings, page.last()) {
            let _ = write!(xml, "<NextContinuationToken>{last}</NextContinuationToken>");
        }
        for (key_in_bucket, obj) in page {
            let times = *state.times.read().unwrap();
            let modified = times
                .render(obj.stored_at, Format::DateTime)
                .map_or_else(String::new, |t| format!("<LastModified>{t}</LastModified>"));
            let size = match listings {
                Listings::NoSize => String::new(),
                _ => format!("<Size>{}</Size>", obj.bytes.len()),
            };
            let key_in_bucket = escaped(key_in_bucket);
            let _ = write!(
                xml,
                "<Contents><Key>{key_in_bucket}</Key>{modified}<ETag>{}</ETag>{size}</Contents>",
                obj.etag,
            );
        }
        xml.push_str("</ListBucketResult>");
        return http_response(
            "200 OK",
            &[("Content-Type", "application/xml".to_owned())],
            xml.as_bytes(),
        );
    }

    if state.refuses_objects.load(Ordering::SeqCst) {
        return xml_error("403 Forbidden", "AccessDenied", "words of the store");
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
                    stored_at: state.now(),
                    parts: None,
                },
            );
            http_response("200 OK", &[("ETag", etag)], b"")
        }
        "HEAD" => {
            // A HEAD response never has a body, so an error carries no code either.
            let found = state.objects.read().unwrap().contains_key(&path);
            let status = if found { "200 OK" } else { "404 Not Found" };
            http_response(status, &[], b"")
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
            let conditions = *state.conditions.read().unwrap();
            let known = headers.get("if-none-match") == Some(&obj.etag);
            if conditions == ReadConditions::AlwaysUnmodified
                || (known && conditions == ReadConditions::Honored)
            {
                return http_response("304 Not Modified", &[("ETag", obj.etag.clone())], b"");
            }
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
            let mut resp_headers = vec![("ETag", obj.etag.clone())];
            resp_headers.extend(state.time_header("Last-Modified", obj.stored_at));
            let part_requested = raw_query.split('&').any(|pair| pair == "partNumber=1");
            if let Some(parts) = obj.parts.filter(|_| part_requested) {
                resp_headers.push(("x-amz-mp-parts-count", parts.to_string()));
                let first_part = &obj.bytes[..obj.bytes.len().div_ceil(parts)];
                return http_response("206 Partial Content", &resp_headers, first_part);
            }
            http_response("200 OK", &resp_headers, &obj.bytes)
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
    let keys = SpaceDomainKeys::derive_from_master(&[0x77; 32], KeyId::FIRST);
    let access = first_access(&keys);
    let known = access.known(None);
    let kp_a = HybridSigningKeyPair::generate().unwrap();
    let kp_b = HybridSigningKeyPair::generate().unwrap();
    let ep_a = IrohEndpointId::from_bytes([0x1A; 32]);
    let ep_b = IrohEndpointId::from_bytes([0x2B; 32]);
    let ws = WorkspaceName::new("secret-ws").unwrap();
    let now = START;

    let grant_a = sign_space_grant(
        &root,
        &access,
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
        &access,
        ep_b,
        kp_b.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        now,
        now + 3600,
    )
    .unwrap();

    let name = SpaceName::new("alpha").unwrap();
    let authority = RecordAuthority {
        space_id: root.space_id(),
        space_name: &name,
        root_public_key: root.public_key(),
        keys: &keys,
        store_copies: &[],
        access: &known,
    };
    let marks = InMemoryLeaseMarks::new();
    let mgr = WorkspaceLeaseManager::new(authority, &store, &marks);
    let initial_snap = Blake3Digest::hash(b"snap-0");
    let l1 = mgr
        .create_initial(
            &root,
            None,
            &ws,
            None,
            LeaseMode::Optimistic,
            VcsMode::Both,
            initial_snap,
        )
        .await
        .unwrap();
    assert_eq!(l1.lease().epoch, 1);

    // Duplicate create rejected by S3 If-None-Match: "*" -> AlreadyExists.
    assert!(matches!(
        mgr.create_initial(
            &root,
            None,
            &ws,
            None,
            LeaseMode::Optimistic,
            VcsMode::Both,
            initial_snap,
        )
        .await,
        Err(SpaceError::AlreadyExists { .. })
    ));

    // A attaches -> epoch 2; B takes over -> epoch 3; A flushes with stale ETag -> 412 -> Quarantine!
    let held_by_a = mgr
        .attach(
            &kp_a,
            Some(grant_a.clone()),
            &ws,
            ep_a,
            LeaseMode::Optimistic,
            false,
        )
        .await
        .unwrap();
    let l3 = mgr
        .attach(&kp_b, Some(grant_b), &ws, ep_b, LeaseMode::Optimistic, true)
        .await
        .unwrap();
    assert_eq!(l3.lease().epoch, 3);

    let start = FlushStart::sample(&store, &known, &ws).await.unwrap();
    let orphan = Blake3Digest::hash(b"orphan");
    let held = HeldLease::new(held_by_a);
    let outcome = mgr
        .flush(&kp_a, Some(grant_a.clone()), &held, orphan, &start)
        .await
        .unwrap();
    let FlushOutcome::Taken { winning_lease } = outcome else {
        panic!("expected 412 fencing, got {outcome:?}");
    };
    assert_eq!(winning_lease.lease().epoch, 3);
    let (fenced, some) = (held.lease(), Some(grant_a));
    let quarantine = mgr
        .publish_quarantine(&kp_a, some, fenced, &winning_lease, orphan, &start)
        .await
        .unwrap();
    assert_eq!(quarantine.fenced_epoch, 2);
    let key = s3_keys::quarantine(&keys, &ws, 2, &ep_a);
    let stored = store.get_record(&key).await.unwrap().unwrap();
    assert_eq!(stored.stored_at_unix, START);
    let accepted = authority.quarantine(&key, &stored).unwrap();
    assert_eq!(*accepted.record(), quarantine);

    // An hour later the grants have expired; the lease is still accepted by its storage time.
    srv.advance(7_200);
    let read = mgr.fetch(&ws).await.unwrap().unwrap();
    assert_eq!(read, l3);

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
    let keys = SpaceDomainKeys::derive_from_master(&[0x44; 32], KeyId::FIRST);
    let access = first_access(&keys);
    let known = access.known(None);
    let ep_a = IrohEndpointId::from_bytes([0x01; 32]);
    let ep_b = IrohEndpointId::from_bytes([0x02; 32]);
    let ws = WorkspaceName::new("git-ws").unwrap();

    let name = SpaceName::new("alpha").unwrap();
    let authority = RecordAuthority {
        space_id: root.space_id(),
        space_name: &name,
        root_public_key: root.public_key(),
        keys: &keys,
        store_copies: &[],
        access: &known,
    };
    let locks = GitRefLockManager::new(authority, &store);
    locks.acquire(&root, None, ep_a, &ws).await.unwrap();

    // Contending acquire before TTL fails with Conflict.
    srv.advance(GIT_LOCK_TTL_SECONDS - 1);
    assert!(matches!(
        locks.acquire(&root, None, ep_b, &ws).await,
        Err(SpaceError::Conflict { .. })
    ));

    // After GIT_LOCK_TTL_SECONDS, stale lock is atomically replaced via If-Match.
    srv.advance(1);
    let held = locks.acquire(&root, None, ep_b, &ws).await.unwrap();
    assert_eq!(held.lock().acquired_at, START + GIT_LOCK_TTL_SECONDS);
    assert_eq!(held.lock().holder, ep_b);

    // Renewal and release replace the object they know, and delete nothing.
    let before = srv.logged_requests().len();
    let renewed = locks.renew(&root, None, &held).await.unwrap();
    locks.release(&root, None, &renewed).await.unwrap();
    let requests = srv.logged_requests().split_off(before);
    let puts: Vec<_> = requests.iter().filter(|r| r.method == "PUT").collect();
    let conditions: Vec<_> = puts.iter().map(|r| r.if_match.as_deref()).collect();
    assert_eq!(conditions, [Some(held.etag()), Some(renewed.etag())]);
    assert!(requests.iter().all(|r| r.method != "DELETE"));
    let stored = store.get_record(s3_keys::git_lock()).await.unwrap();
    let ended = authority.git_lock(&stored.unwrap()).unwrap().into_record();
    assert_eq!(ended.expires_at, ended.acquired_at + 1);
}

#[tokio::test]
async fn s3_single_chunk_spack_range_hydration() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "pack-prefix").await;
    let keys = SpaceDomainKeys::derive_from_master(&[0x99; 32], KeyId::FIRST);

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
    let header_at = PACKLET_PREFIX_BYTES as u64;
    let prefix = store.get_range(&key, 0, header_at - 1).await;
    let prefix = prefix.unwrap().unwrap();
    let (hdr_len, salt) = parse_prefix(&prefix).unwrap();
    let hdr_raw = store
        .get_range(&key, header_at, header_at + u64::from(hdr_len) - 1)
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
async fn s3_hands_out_every_part_of_a_range_when_it_arrives() {
    let srv = MockS3Server::start().await;
    let store = srv.store("bucket", "").await;
    let body = vec![7_u8; 10 * PIECE_BYTES];
    let any = PutCondition::Unconditional;
    store.put("packlets/a", body.clone(), any).await.unwrap();
    let next = Arc::new(Notify::new());
    *srv.state.pieces.write().unwrap() = Some(Arc::clone(&next));
    let last = body.len() as u64 - 1;
    // The server sends nothing more until the last part has been handed out.
    next.notify_one();
    let parts = store.get_range_parts("packlets/a", 0, last).await;
    let mut parts = parts.unwrap().unwrap();
    let mut read = Vec::new();
    loop {
        next.notify_one();
        let Some(part) = parts.next().await.unwrap() else {
            break;
        };
        assert!((1..body.len()).contains(&part.len()), "{}", part.len());
        read.extend(part);
    }
    assert_eq!(read, body);
    *srv.state.pieces.write().unwrap() = None;
    let absent = store.get_range_parts("packlets/b", 0, last).await;
    assert!(absent.unwrap().is_none());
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

/// Whoever deletes what a listing does not name must never see a part of it as the whole.
#[tokio::test]
async fn s3_listings_are_complete_or_fail() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "space").await;
    let keys = ["leases/a.sealed", "leases/b.sealed", "leases/c.sealed"];
    for key in keys {
        let any = PutCondition::Unconditional;
        store.put(key, b"lease".to_vec(), any).await.unwrap();
    }
    for (listings, complete) in [
        (Listings::OnePage, true),
        (Listings::Paged, true),
        (Listings::CutOff, false),
        (Listings::NoSize, false),
    ] {
        *srv.state.listings.write().unwrap() = listings;
        let listed = store.list("leases/").await;
        if complete {
            let listed: Vec<String> = listed.unwrap().into_iter().map(|m| m.key).collect();
            assert_eq!(listed, keys, "{listings:?}");
        } else {
            let err = listed.unwrap_err();
            assert!(matches!(err, SpaceError::Storage { .. }), "{err}");
        }
    }
}

#[tokio::test]
async fn s3_records_carry_the_stores_time_and_never_this_hosts() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "timed").await;
    let any = PutCondition::Unconditional;

    // `404` for a missing access record has a time as well, and so have `200` and `304`.
    let access = s3_keys::access();
    let absent = store.get_if_changed(access, None).await.unwrap();
    assert_eq!(absent.store_time_unix, START);
    assert_eq!(absent.object, ConditionalObject::Absent);
    let etag = store.put(access, b"m".to_vec(), any.clone()).await.unwrap();
    srv.advance(40);
    let found = ConditionalObject::Found(ObjectData {
        bytes: b"m".to_vec(),
        etag: etag.clone(),
    });
    for (known, object) in [
        (None, &found),
        (Some("\"other\""), &found),
        (Some(etag.as_str()), &ConditionalObject::Unchanged),
    ] {
        let reply = store.get_if_changed(access, known).await.unwrap();
        assert_eq!(reply.store_time_unix, START + 40);
        assert_eq!(reply.object, *object, "{known:?}");
    }

    let peer_etag = store
        .put("peers/a.sealed", b"a".to_vec(), any)
        .await
        .unwrap();
    srv.advance(5);
    let record = store.get_record("peers/a.sealed").await.unwrap().unwrap();
    assert_eq!(record.bytes, b"a");
    assert_eq!(record.etag, peer_etag);
    assert_eq!(record.stored_at_unix, START + 40);
    let listed = store.list("peers/").await.unwrap();
    assert_eq!(listed[0].stored_at_unix, START + 40);
    assert!(store.get_record("peers/b.sealed").await.unwrap().is_none());

    for times in [Times::Missing, Times::Malformed] {
        srv.set_times(times);
        for err in [
            store.get_if_changed(access, None).await.unwrap_err(),
            store.get_if_changed(access, Some(&etag)).await.unwrap_err(),
            store.get_if_changed("none", None).await.unwrap_err(),
            store.get_record("peers/a.sealed").await.unwrap_err(),
            store.list("peers/").await.unwrap_err(),
        ] {
            assert!(
                matches!(err, SpaceError::Storage { .. }),
                "{times:?}: {err}"
            );
        }
    }
    // Objects that are checked by their digest do not need a time.
    srv.set_times(Times::Missing);
    assert!(store.get("peers/a.sealed").await.unwrap().is_some());
}

#[tokio::test]
async fn s3_conditional_reads_are_bounded_and_distrust_the_store() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "access").await;
    let key = s3_keys::access();
    let any = PutCondition::Unconditional;
    for (size, read) in [
        (ACCESS_RECORD_BYTES_MAX, ACCESS_RECORD_BYTES_MAX),
        (ACCESS_RECORD_BYTES_MAX + 1, ACCESS_RECORD_BYTES_MAX + 1),
        (2 * ACCESS_RECORD_BYTES_MAX, ACCESS_RECORD_BYTES_MAX + 1),
    ] {
        store.put(key, vec![7; size], any.clone()).await.unwrap();
        let reply = store.get_if_changed(key, None).await.unwrap();
        let ConditionalObject::Found(found) = reply.object else {
            panic!("{size}: {:?}", reply.object);
        };
        assert_eq!(found.bytes.len(), read, "{size}");
    }

    let etag = store.put(key, b"new".to_vec(), any).await.unwrap();
    *srv.state.conditions.write().unwrap() = ReadConditions::Ignored;
    let reply = store.get_if_changed(key, Some(&etag)).await.unwrap();
    assert_eq!(reply.object, ConditionalObject::Unchanged);
    *srv.state.conditions.write().unwrap() = ReadConditions::AlwaysUnmodified;
    let err = store.get_if_changed(key, None).await.unwrap_err();
    assert!(matches!(err, SpaceError::Storage { .. }), "{err}");
}

#[tokio::test]
async fn s3_multipart_objects_are_not_records() {
    let srv = MockS3Server::start().await;
    let store = srv.store("test-bucket", "mp").await;
    let key = "peers/a.sealed";
    let path = "test-bucket/mp/peers/a.sealed";
    let body = b"first half|second half".to_vec();
    let refuse = |result: space_core::Result<_>| {
        matches!(
            result,
            Err(SpaceError::RecordTimeRejected {
                reason: RecordTimeReason::Multipart,
                ..
            })
        )
    };
    for (parts, etag) in [
        (Some(2), "\"0123\""),
        (Some(1), "\"0123\""),
        (None, "\"0123-1\""),
        (None, "\"0123-2\""),
    ] {
        store
            .put(key, body.clone(), PutCondition::Unconditional)
            .await
            .unwrap();
        assert!(store.get_record(key).await.unwrap().is_some());
        srv.update(path, |obj| {
            obj.parts = parts;
            obj.etag = etag.to_owned();
        });
        assert!(refuse(store.get_record(key).await), "{parts:?} {etag}");
        assert_eq!(store.get(key).await.unwrap().unwrap().bytes, body);
    }
}

#[tokio::test]
async fn s3_directory_buckets_are_refused() {
    for bucket in ["team--usw2-az1--x-s3", "team--usw2-az1--xa-s3"] {
        let config = S3StoreConfig {
            bucket: bucket.to_owned(),
            prefix: String::new(),
            endpoint_url: None,
            region: None,
            force_path_style: None,
            static_credentials: None,
        };
        let refused = S3ObjectStore::from_config(&config).await;
        assert!(matches!(refused, Err(SpaceError::Validation { .. })));
    }
}

/// The keys of the first `max` objects whose keys begin with `prefix`.
async fn first_keys(
    store: &S3ObjectStore,
    prefix: &str,
    max: usize,
) -> Result<Vec<String>, String> {
    let listed = store.list_first(prefix, max).await;
    let listed = listed.map_err(|err| err.to_string())?;
    Ok(listed.into_iter().map(|meta| meta.key).collect())
}

#[tokio::test]
async fn the_first_objects_are_listed_with_one_small_request() {
    let server = MockS3Server::start().await;
    let store = server.store("b", "team/work/").await;
    for key in ["leases/a", "leases/b", "leases/c", "manifest.sealed.bak"] {
        let any = PutCondition::Unconditional;
        store.put(key, b"x".to_vec(), any).await.unwrap();
    }
    for (max, found) in [(1, 1), (2, 2), (3, 3), (4, 3)] {
        let keys = first_keys(&store, "leases/", max).await.unwrap();
        assert_eq!(keys, ["leases/a", "leases/b", "leases/c"][..found]);
        let asked = server.logged_requests().pop().unwrap().target;
        assert!(asked.contains(&format!("max-keys={max}")), "{asked}");
        assert!(asked.contains("prefix=team%2Fwork%2Fleases%2F"), "{asked}");
    }
    let keys = first_keys(&store, "manifest.sealed", 1).await.unwrap();
    assert_eq!(keys, ["manifest.sealed.bak"]);
    let keys = first_keys(&store, "roots/", 1).await.unwrap();
    assert_eq!(keys, Vec::<String>::new());
    assert_eq!(server.logged_requests().len(), 4 + 4 + 2);
}

/// S3 may send fewer objects than `max-keys` on a page and say that there are more.
#[tokio::test]
async fn a_short_page_does_not_end_the_list_of_the_first_objects() {
    let server = MockS3Server::start().await;
    let store = server.store("b", "work").await;
    let all = ["leases/a", "leases/b", "leases/c"];
    for key in all {
        let any = PutCondition::Unconditional;
        store.put(key, b"x".to_vec(), any).await.unwrap();
    }
    *server.state.listings.write().unwrap() = Listings::Paged;
    for (max, found, requests) in [(1, 1, 1), (2, 2, 2), (3, 3, 3), (4, 3, 3)] {
        let before = server.logged_requests().len();
        let keys = first_keys(&store, "leases/", max).await.unwrap();
        assert_eq!(keys, all[..found], "{max}");
        assert_eq!(server.logged_requests().len() - before, requests, "{max}");
    }
    // The rest is known to exist, but cannot be asked for.
    *server.state.listings.write().unwrap() = Listings::CutOff;
    assert_eq!(first_keys(&store, "leases/", 1).await.unwrap(), all[..1]);
    let said = first_keys(&store, "leases/", 2).await.unwrap_err();
    assert!(said.contains("stops before its end"), "{said}");
}

#[tokio::test]
async fn a_prefix_with_odd_characters_is_listed_where_its_objects_are() {
    let server = MockS3Server::start().await;
    let odd = "te am/a+b&c=<d>%2F'\u{e9}?#";
    let store = server.store("b", odd).await;
    let beside = server.store("b", &format!("{odd}-2")).await;
    let above = server.store("b", "te am").await;
    let key = "manifest.sealed";
    for other in [&beside, &above] {
        let any = PutCondition::Unconditional;
        other.put(key, b"x".to_vec(), any).await.unwrap();
    }
    let nothing = first_keys(&store, key, 1).await.unwrap();
    assert_eq!(nothing, Vec::<String>::new());
    let any = PutCondition::Unconditional;
    store.put(key, b"x".to_vec(), any).await.unwrap();
    assert_eq!(first_keys(&store, key, 1).await.unwrap(), [key]);
}

#[tokio::test]
async fn pages_without_an_object_do_not_hide_the_first_one() {
    let server = MockS3Server::start().await;
    let store = server.store("b", "work").await;
    let any = PutCondition::Unconditional;
    store.put("leases/a", b"x".to_vec(), any).await.unwrap();
    for (pages, is_known) in [(98, true), (99, true), (100, false)] {
        *server.state.listings.write().unwrap() = Listings::EmptyFirst(pages);
        let found = first_keys(&store, "leases/", 1).await;
        let nothing = first_keys(&store, "roots/", 1).await;
        if is_known {
            assert_eq!((found.unwrap().len(), nothing.unwrap().len()), (1, 0));
        } else {
            assert!(found.is_err() && nothing.unwrap_err().contains("goes on"));
        }
    }
}

#[tokio::test]
async fn a_refused_request_for_an_object_says_the_reason_of_the_store() {
    let server = MockS3Server::start().await;
    let store = server.store("b", "work").await;
    server.state.refuses_objects.store(true, Ordering::SeqCst);
    let put = store.put("a", b"x".to_vec(), PutCondition::IfNoneMatchStar);
    let refusals = [
        put.await.unwrap_err(),
        store.get("a").await.unwrap_err(),
        store.delete("a").await.unwrap_err(),
    ];
    *server.state.listings.write().unwrap() = Listings::Refused("403 Forbidden", "AccessDenied");
    let listing = store.list("").await.unwrap_err();
    for refusal in refusals.into_iter().chain([listing]) {
        assert!(matches!(refusal, SpaceError::Storage { .. }), "{refusal}");
        assert_eq!(
            refusal.to_string(),
            "storage adapter s3: the store refuses access: AccessDenied (HTTP status 403)"
        );
    }
}

#[tokio::test]
async fn a_listing_that_tells_nothing_is_an_error_with_its_reason() {
    let server = MockS3Server::start().await;
    let other = server.store("b", "").await;
    let any = PutCondition::Unconditional;
    other.put("README", b"x".to_vec(), any).await.unwrap();
    let store = server.store("b", "work").await;
    for (listings, reason) in [
        (
            Listings::Refused("403 Forbidden", "AccessDenied"),
            "AccessDenied (HTTP status 403)",
        ),
        (
            Listings::Refused("404 Not Found", "NoSuchBucket"),
            "NoSuchBucket (HTTP status 404)",
        ),
        (Listings::Stray, "not asked for"),
        // Something else than an object store answers at the endpoint.
        (Listings::Body(""), "not one of an S3-compatible store"),
        (
            Listings::Body("<html>words of the store</html>"),
            "not one of an S3-compatible store",
        ),
        (Listings::Body("{}"), "not one of an S3-compatible store"),
    ] {
        *server.state.listings.write().unwrap() = listings;
        let said = first_keys(&store, "leases/", 1).await.unwrap_err();
        assert!(said.contains(reason), "{said}");
        // The message of the store is not repeated.
        assert!(!said.contains("words of the store"), "{said}");
    }
    let url = server.endpoint_url.clone();
    server.handle.abort();
    drop(server);
    let said = first_keys(&store, "leases/", 1).await.unwrap_err();
    assert!(
        said.len() > "storage adapter s3: dispatch failure".len(),
        "{url}: {said}"
    );
}

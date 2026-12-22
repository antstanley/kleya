//! Contract tests for a real S3-compatible store, ignored by default.
//!
//! They check what "Authority of stored records" relies on. Run them against every store that
//! is documented as supported, with a bucket that holds nothing else:
//!
//! ```text
//! KLEYA_S3_CONTRACT_BUCKET=<bucket> KLEYA_S3_CONTRACT_REGION=<region> \
//! KLEYA_S3_CONTRACT_ENDPOINT=<https://...> \
//!   cargo test -p space-s3 --test store_contract -- --ignored
//! ```
//!
//! Leave the endpoint out for AWS. Credentials come from the usual AWS environment variables or
//! profile. For a store that renames through a header on `CopyObject`, name the header in
//! `KLEYA_S3_CONTRACT_RENAME_HEADER` as `<name>=<value>`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use aws_config::BehaviorVersion;
use aws_sdk_s3::{
    config::Region,
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart},
    Client,
};
use space_core::{
    limits::RECORD_TIME_SKEW_SECONDS,
    ports::{ConditionalObject, ObjectStore, PutCondition},
    RecordTimeReason, SpaceError,
};
use space_s3::S3ObjectStore;
use std::time::Duration;

/// Smallest part S3 accepts anywhere but at the end of a multipart upload (5 MiB).
const PART_BYTES: usize = 5 * 1024 * 1024;
/// Long enough for a storage time in whole seconds to change.
const TICK: Duration = Duration::from_millis(2_500);

struct Contract {
    client: Client,
    store: S3ObjectStore,
    bucket: String,
    prefix: String,
}

impl Contract {
    async fn connect(test: &str) -> Self {
        let bucket = std::env::var("KLEYA_S3_CONTRACT_BUCKET").expect("bucket to test with");
        let region = std::env::var("KLEYA_S3_CONTRACT_REGION").unwrap_or("us-east-1".into());
        let shared = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region))
            .load()
            .await;
        let mut config = aws_sdk_s3::config::Builder::from(&shared);
        if let Ok(endpoint) = std::env::var("KLEYA_S3_CONTRACT_ENDPOINT") {
            config = config.endpoint_url(endpoint).force_path_style(true);
        }
        let client = Client::from_conf(config.build());
        let prefix = format!("kleya-contract/{test}-{}", std::process::id());
        let store = S3ObjectStore::from_client(client.clone(), bucket.clone(), &prefix);
        Self {
            client,
            store,
            bucket,
            prefix,
        }
    }

    fn path(&self, key: &str) -> String {
        format!("{}/{key}", self.prefix)
    }

    async fn stored_at(&self, key: &str) -> u64 {
        let record = self.store.get_record(key).await.unwrap().unwrap();
        record.stored_at_unix
    }

    async fn put(&self, key: &str, body: &[u8]) -> String {
        let any = PutCondition::Unconditional;
        self.store.put(key, body.to_vec(), any).await.unwrap()
    }

    async fn put_multipart(&self, key: &str, parts: &[Vec<u8>]) {
        let (bucket, path) = (&self.bucket, self.path(key));
        let create = self.client.create_multipart_upload();
        let upload = create.bucket(bucket).key(&path).send().await.unwrap();
        let id = upload.upload_id().unwrap();
        let mut done = CompletedMultipartUpload::builder();
        for (number, body) in (1..).zip(parts) {
            let part = self.client.upload_part().bucket(bucket).key(&path);
            let part = part.upload_id(id).part_number(number);
            let body = ByteStream::from(body.clone());
            let sent = part.body(body).send().await.unwrap();
            let part = CompletedPart::builder().part_number(number);
            done = done.parts(part.e_tag(sent.e_tag().unwrap()).build());
        }
        let complete = self.client.complete_multipart_upload();
        let complete = complete.bucket(bucket).key(&path).upload_id(id);
        complete
            .multipart_upload(done.build())
            .send()
            .await
            .unwrap();
    }

    /// The store's time, as every write asks for it.
    async fn now(&self) -> u64 {
        let reply = self.store.get_if_changed("access.signed", None).await;
        reply.unwrap().store_time_unix
    }

    async fn clean_up(&self) {
        for meta in self.store.list("").await.unwrap() {
            self.store.delete(&meta.key).await.unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "needs an S3-compatible store; set KLEYA_S3_CONTRACT_BUCKET"]
async fn a_single_put_is_timed_by_the_store_in_every_response() {
    let t = Contract::connect("times").await;
    let before = t.now().await;
    let etag = t.put("a.sealed", b"one").await;
    let after = t.now().await;
    let record = t.store.get_record("a.sealed").await.unwrap().unwrap();
    assert_eq!(
        (record.bytes.as_slice(), &record.etag),
        (&b"one"[..], &etag)
    );
    assert!(
        record.stored_at_unix + 5 >= before,
        "stored before it was sent"
    );
    assert!(
        record.stored_at_unix <= after + 5,
        "stored after it was read"
    );
    assert!(after - before < RECORD_TIME_SKEW_SECONDS);
    let listed = t.store.list("").await.unwrap();
    assert_eq!(listed[0].stored_at_unix, record.stored_at_unix);

    // A stored access record is answered with `200` or `304` instead of `404`.
    let access = t.put("access.signed", b"m").await;
    assert!(t.now().await >= after);
    for (known, unchanged) in [(access.as_str(), true), (etag.as_str(), false)] {
        let reply = t.store.get_if_changed("access.signed", Some(known)).await;
        let reply = reply.unwrap();
        assert!(reply.store_time_unix >= after);
        assert_eq!(reply.object == ConditionalObject::Unchanged, unchanged);
    }

    // Replacing the object renews its time, and conditions are enforced.
    tokio::time::sleep(TICK).await;
    let next = PutCondition::IfMatch(etag.clone());
    t.store
        .put("a.sealed", b"two".to_vec(), next)
        .await
        .unwrap();
    assert!(t.stored_at("a.sealed").await > record.stored_at_unix);
    let stale = PutCondition::IfMatch(etag);
    let refused = t.store.put("a.sealed", b"three".to_vec(), stale).await;
    assert!(matches!(
        refused,
        Err(SpaceError::PreconditionFailed { .. })
    ));
    let create = PutCondition::IfNoneMatchStar;
    let refused = t.store.put("a.sealed", b"three".to_vec(), create).await;
    assert!(matches!(refused, Err(SpaceError::AlreadyExists { .. })));
    t.clean_up().await;
}

#[tokio::test]
#[ignore = "needs an S3-compatible store; set KLEYA_S3_CONTRACT_BUCKET"]
async fn multipart_objects_are_recognised() {
    let t = Contract::connect("multipart").await;
    let one = vec![b"small".to_vec()];
    let two = vec![vec![7u8; PART_BYTES], b"tail".to_vec()];
    for (key, parts) in [("one.sealed", one), ("two.sealed", two)] {
        t.put_multipart(key, &parts).await;
        let refused = t.store.get_record(key).await;
        assert!(
            matches!(
                refused,
                Err(SpaceError::RecordTimeRejected {
                    reason: RecordTimeReason::Multipart,
                    ..
                })
            ),
            "{key}: {refused:?}"
        );
        let whole = t.store.get(key).await.unwrap().unwrap();
        assert_eq!(whole.bytes, parts.concat());
    }
    t.clean_up().await;
}

/// Fails on a store where write access is enough to choose a modification time. On such a store,
/// a former member's bucket access must be removed as soon as they leave.
#[tokio::test]
#[ignore = "needs an S3-compatible store; set KLEYA_S3_CONTRACT_BUCKET"]
async fn a_client_cannot_choose_the_modification_time() {
    let t = Contract::connect("mtime").await;
    let now = t.now().await;
    let request = t.client.put_object().bucket(&t.bucket);
    let request = request.key(t.path("a.sealed"));
    let request = request.body(ByteStream::from_static(b"old"));
    let sent = request
        .customize()
        .mutate_request(|req| {
            let headers = req.headers_mut();
            headers.insert("x-minio-source-mtime", "2020-01-01T00:00:00Z");
            headers.insert("last-modified", "Wed, 01 Jan 2020 00:00:00 GMT");
        })
        .send()
        .await;
    if sent.is_ok() {
        assert!(t.stored_at("a.sealed").await + RECORD_TIME_SKEW_SECONDS > now);
    }
    t.clean_up().await;
}

#[tokio::test]
#[ignore = "needs an S3-compatible store; set KLEYA_S3_CONTRACT_BUCKET"]
async fn a_copied_or_renamed_object_gets_a_new_time() {
    let t = Contract::connect("rename").await;
    t.put("a.sealed", b"a").await;
    let original = t.stored_at("a.sealed").await;
    tokio::time::sleep(TICK).await;
    let source = format!("{}/{}", t.bucket, t.path("a.sealed"));

    let copy = t
        .client
        .copy_object()
        .bucket(&t.bucket)
        .copy_source(&source);
    copy.key(t.path("copied.sealed")).send().await.unwrap();
    assert!(t.stored_at("copied.sealed").await > original);

    // A store may refuse to rename; if it renames, the time must change.
    let rename = t
        .client
        .rename_object()
        .bucket(&t.bucket)
        .rename_source(&source);
    let renamed = rename.key(t.path("renamed.sealed")).send().await;
    if renamed.is_ok() {
        assert!(t.stored_at("renamed.sealed").await > original);
    }

    if let Ok(header) = std::env::var("KLEYA_S3_CONTRACT_RENAME_HEADER") {
        let (name, value) = header.split_once('=').expect("<name>=<value>");
        let (name, value) = (name.to_owned(), value.to_owned());
        t.put("b.sealed", b"b").await;
        let original = t.stored_at("b.sealed").await;
        tokio::time::sleep(TICK).await;
        let source = format!("{}/{}", t.bucket, t.path("b.sealed"));
        let copy = t.client.copy_object().bucket(&t.bucket).copy_source(source);
        copy.key(t.path("moved.sealed"))
            .customize()
            .mutate_request(move |req| {
                req.headers_mut().insert(name.clone(), value.clone());
            })
            .send()
            .await
            .unwrap();
        assert!(t.store.get("b.sealed").await.unwrap().is_none());
        assert!(t.stored_at("moved.sealed").await > original);
    }
    t.clean_up().await;
}

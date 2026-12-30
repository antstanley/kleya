//! `aws-sdk-s3` implementation of [`space_core::ports::ObjectStore`].

use crate::{
    config::S3StoreConfig,
    login::{Guarded, Login},
    server_time::DateCapture,
};
use async_trait::async_trait;
use aws_config::{identity::IdentityCache, SdkConfig};
use aws_credential_types::{provider::SharedCredentialsProvider, Credentials};
use aws_sdk_s3::{
    config::{BehaviorVersion, Region},
    error::SdkError,
    operation::{
        get_object::{GetObjectError, GetObjectOutput},
        list_objects_v2::ListObjectsV2Output,
    },
    primitives::{ByteStream, DateTime},
    types::Object,
    Client,
};
use kleya_core::limits::AWS_CREDENTIALS_SECONDS;
use space_core::{
    limits::ACCESS_RECORD_BYTES_MAX,
    ports::{
        Conditional, ConditionalObject, ObjectData, ObjectMeta, ObjectStore, PutCondition,
        RangeParts, StoredRecord,
    },
    store_access::StoreBarrier,
    RecordTimeReason, Result, SpaceError,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, PoisonError, RwLock,
    },
    time::Duration,
};

const S3_PROVIDER: &str = "s3";

/// Pages without an object after which a listing of the first ones is given up. A bucket with
/// versions can have such pages where many objects were deleted.
const EMPTY_PAGES_MAX: usize = 100;

/// A client, and the login that its credentials come from.
#[derive(Debug, Clone)]
struct Session {
    client: Client,
    login: Login,
}

impl Session {
    async fn open(cfg: &S3StoreConfig) -> Self {
        let login = Login::find(cfg).await;
        let region = Region::new(cfg.region.clone().unwrap_or_else(|| "us-east-1".to_owned()));
        let force_path_style = cfg.force_path_style.unwrap_or(cfg.endpoint_url.is_some());
        let mut builder = if let Some(creds) = &cfg.static_credentials {
            let static_creds = Credentials::new(
                creds.access_key_id.clone(),
                creds.secret_access_key.clone(),
                creds.session_token.clone(),
                None,
                "space-s3-static",
            );
            aws_sdk_s3::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(region)
                .credentials_provider(static_creds)
        } else {
            let sdk_cfg = aws_config::defaults(BehaviorVersion::latest())
                .region(region)
                .load()
                .await;
            aws_sdk_s3::config::Builder::from(&guarded(sdk_cfg, &login))
        };
        builder = builder.force_path_style(force_path_style);
        if let Some(url) = &cfg.endpoint_url {
            builder = builder.endpoint_url(url.clone());
        }
        Self {
            client: Client::from_conf(builder.build()),
            login,
        }
    }
}

/// `sdk` with care for the file of a `login` that the SDK renews.
fn guarded(sdk: SdkConfig, login: &Login) -> SdkConfig {
    let (Some(file), Some(inner)) = (login.file(), sdk.credentials_provider()) else {
        return sdk;
    };
    let provider = SharedCredentialsProvider::new(Guarded { file, inner });
    // The SDK would not count the wait for other programs.
    let limit = Duration::from_secs(AWS_CREDENTIALS_SECONDS);
    let cache = IdentityCache::lazy().load_timeout(limit).build();
    let builder = sdk.into_builder().credentials_provider(provider);
    builder.identity_cache(cache).build()
}

/// The session of a store, which all copies of the store share.
#[derive(Debug)]
struct SharedSession {
    now: RwLock<Session>,
    /// How to open another one, unless it would have the same credentials.
    config: Option<S3StoreConfig>,
    /// Whether the last request has found that somebody has to log in.
    needs_login: AtomicBool,
}

/// S3-compatible object store adapter implementing [`ObjectStore`].
#[derive(Debug, Clone)]
pub struct S3ObjectStore {
    session: Arc<SharedSession>,
    bucket: String,
    prefix: String,
}

impl S3ObjectStore {
    /// Construct an [`S3ObjectStore`] from [`S3StoreConfig`].
    pub async fn from_config(cfg: &S3StoreConfig) -> Result<Self> {
        cfg.validate()?;
        // The SDK reads its configuration in one large future.
        let session = Box::pin(Session::open(cfg)).await;
        let config = cfg.static_credentials.is_none().then(|| cfg.clone());
        let prefix = cfg.normalized_prefix();
        Ok(Self::new(session, config, cfg.bucket.clone(), &prefix))
    }

    /// Construct directly from a pre-configured `aws_sdk_s3::Client`.
    #[must_use]
    pub fn from_client(client: Client, bucket: String, prefix: &str) -> Self {
        let login = Login::Machine;
        Self::new(Session { client, login }, None, bucket, prefix)
    }

    fn new(now: Session, config: Option<S3StoreConfig>, bucket: String, prefix: &str) -> Self {
        assert_ne!(bucket, "");
        Self {
            session: Arc::new(SharedSession {
                now: RwLock::new(now),
                config,
                needs_login: AtomicBool::new(false),
            }),
            bucket,
            prefix: prefix.trim_matches('/').to_owned(),
        }
    }

    /// The client for the next request.
    ///
    /// The SDK keeps the token of a login for as long as it was given for. If the login ended
    /// before that, only a new client sees that somebody has logged in again.
    async fn client(&self) -> Client {
        let shared = &self.session;
        if let Some(config) = &shared.config {
            if shared.needs_login.swap(false, Ordering::Relaxed) {
                let session = Box::pin(Session::open(config)).await;
                *shared.now.write().unwrap_or_else(PoisonError::into_inner) = session;
            }
        }
        let now = shared.now.read().unwrap_or_else(PoisonError::into_inner);
        now.client.clone()
    }

    /// Return the configured bucket name.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Return the normalized key prefix.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Resolve a Space-relative object key against the configured S3 prefix.
    pub fn full_key(&self, rel_key: &str) -> Result<String> {
        let trimmed = rel_key.trim_start_matches('/');
        if trimmed.is_empty()
            || trimmed.split('/').any(|seg| seg == "..")
            || trimmed.chars().any(char::is_control)
        {
            return Err(SpaceError::Validation {
                reason: format!("invalid S3 object key '{}'", rel_key.escape_debug()),
            });
        }
        if self.prefix.is_empty() {
            Ok(trimmed.to_owned())
        } else {
            Ok(format!("{}/{trimmed}", self.prefix))
        }
    }

    fn full_list_prefix(&self, rel_prefix: &str) -> Result<String> {
        let trimmed = rel_prefix.trim_start_matches('/');
        if trimmed.split('/').any(|seg| seg == "..") || trimmed.chars().any(char::is_control) {
            return Err(SpaceError::Validation {
                reason: format!("invalid S3 list prefix '{rel_prefix}'"),
            });
        }
        if self.prefix.is_empty() {
            Ok(trimmed.to_owned())
        } else if trimmed.is_empty() {
            Ok(format!("{}/", self.prefix))
        } else {
            Ok(format!("{}/{trimmed}", self.prefix))
        }
    }

    async fn first_page(
        &self,
        full_prefix: &str,
        max: usize,
        continuation: Option<String>,
    ) -> Result<ListObjectsV2Output> {
        let max_keys = i32::try_from(max).unwrap_or(i32::MAX);
        let request = self.client().await.list_objects_v2().bucket(&self.bucket);
        let request = request.prefix(full_prefix).max_keys(max_keys);
        let sent = request.set_continuation_token(continuation).send().await;
        sent.map_err(|err| self.failed(&err))
    }

    /// The entries of a page. One that was not asked for makes the page unusable.
    fn asked_for(&self, contents: &[Object], full_prefix: &str) -> Result<Vec<ObjectMeta>> {
        let mut out = Vec::with_capacity(contents.len());
        for object in contents {
            let is_wanted = object.key().is_some_and(|key| key.starts_with(full_prefix));
            let listed = self.listed(object)?.filter(|_| is_wanted);
            out.push(listed.ok_or_else(|| {
                bad_response("S3 listing has an object that was not asked for".into())
            })?);
        }
        assert_eq!(out.len(), contents.len());
        Ok(out)
    }

    /// Convert one entry of a listing. An entry that lacks a field makes the listing unusable.
    fn listed(&self, object: &Object) -> Result<Option<ObjectMeta>> {
        let raw_key = object
            .key()
            .ok_or_else(|| bad_response("S3 listing has an object without a key".into()))?;
        let Some(key) = self.strip_prefix(raw_key) else {
            return Ok(None);
        };
        let size = object.size().and_then(|size| u64::try_from(size).ok());
        let size =
            size.ok_or_else(|| bad_response(format!("S3 listing has no size for '{key}'")))?;
        let stored_at_unix = store_time_unix(object.last_modified(), "LastModified", &key)?;
        Ok(Some(ObjectMeta {
            etag: object.e_tag().unwrap_or_default().to_owned(),
            size,
            stored_at_unix,
            key,
        }))
    }

    /// Map a failed `GetObject` onto `Ok(None)` for a missing object, or a storage error. A bucket
    /// that is not there says nothing about the object.
    fn found(
        &self,
        sent: std::result::Result<GetObjectOutput, GetFailure>,
    ) -> Result<Option<GetObjectOutput>> {
        match sent {
            Ok(resp) => Ok(Some(resp)),
            Err(err)
                if service_error_code(&err) != Some("NoSuchBucket")
                    && (http_status(&err) == Some(404)
                        || matches!(service_error_code(&err), Some("NoSuchKey" | "NotFound"))) =>
            {
                Ok(None)
            }
            Err(err) => Err(self.failed(&err)),
        }
    }

    /// What a failed request says to the operator: what to do, the code of the store, or each
    /// cause in turn. An answer names nothing that only its sender can use, such as a request ID.
    fn failed<E>(&self, err: &SdkError<E, aws_smithy_runtime_api::http::Response>) -> SpaceError
    where
        E: aws_smithy_types::error::metadata::ProvideErrorMetadata + std::error::Error + 'static,
    {
        let shared = &self.session;
        let now = shared.now.read().unwrap_or_else(PoisonError::into_inner);
        let said = match http_status(err) {
            Some(status) if (200..300).contains(&status) => format!(
                "the answer of the endpoint is not one of an S3-compatible store (HTTP status \
                 {status})"
            ),
            Some(status) => now.login.explain_answer(status, service_error_code(err)),
            None => now.login.explain_failure(err),
        };
        if StoreBarrier::named_in(&said).is_some_and(StoreBarrier::needs_login) {
            shared.needs_login.store(true, Ordering::Relaxed);
        }
        bad_response(said)
    }

    fn strip_prefix(&self, full_key: &str) -> Option<String> {
        if self.prefix.is_empty() {
            Some(full_key.to_owned())
        } else {
            let expected = format!("{}/", self.prefix);
            full_key.strip_prefix(&expected).map(ToOwned::to_owned)
        }
    }
}

/// Storage error for a response that lacks something every S3 response must have.
fn bad_response(message: String) -> SpaceError {
    SpaceError::storage(S3_PROVIDER, std::io::Error::other(message))
}

/// Convert a time reported by the store, which is never replaced by the host's own.
fn store_time_unix(time: Option<&DateTime>, what: &str, key: &str) -> Result<u64> {
    time.and_then(|t| u64::try_from(t.secs()).ok())
        .ok_or_else(|| bad_response(format!("S3 response for '{key}' has no usable {what}")))
}

/// Whether `etag` has the `-<number>` suffix of an object written by a multipart upload.
fn is_multipart_etag(etag: &str) -> bool {
    let bare = etag.trim_matches('"');
    bare.rsplit_once('-')
        .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

type GetFailure = SdkError<GetObjectError, aws_smithy_runtime_api::http::Response>;

async fn read_body(body: ByteStream) -> Result<Vec<u8>> {
    let collected = body
        .collect()
        .await
        .map_err(|e| SpaceError::storage(S3_PROVIDER, e))?;
    Ok(collected.into_bytes().to_vec())
}

/// Read a body up to the first byte beyond `ACCESS_RECORD_BYTES_MAX`.
async fn read_bounded_body(mut body: ByteStream) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.map_err(|e| SpaceError::storage(S3_PROVIDER, e))?);
        if bytes.len() > ACCESS_RECORD_BYTES_MAX {
            bytes.truncate(ACCESS_RECORD_BYTES_MAX + 1);
            break;
        }
    }
    assert!(bytes.len() <= ACCESS_RECORD_BYTES_MAX + 1);
    Ok(bytes)
}

fn http_status<E>(err: &SdkError<E, aws_smithy_runtime_api::http::Response>) -> Option<u16> {
    match err {
        SdkError::ServiceError(se) => Some(se.raw().status().as_u16()),
        _ => None,
    }
}

fn service_error_code<E: aws_smithy_types::error::metadata::ProvideErrorMetadata, R>(
    err: &SdkError<E, R>,
) -> Option<&str> {
    match err {
        SdkError::ServiceError(se) => se.err().code(),
        _ => None,
    }
}

/// The reply to a range request while it arrives.
struct BodyParts {
    body: ByteStream,
    /// Bytes of the range that have not arrived.
    left: u64,
    key: String,
}

#[async_trait]
impl RangeParts for BodyParts {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        while let Some(part) = self.body.next().await {
            let part = part.map_err(|e| SpaceError::storage(S3_PROVIDER, e))?;
            let Some(left) = self.left.checked_sub(part.len() as u64) else {
                let key = &self.key;
                let reason = format!("S3 Range GET '{key}' returned more than was asked for");
                return Err(bad_response(reason));
            };
            self.left = left;
            if !part.is_empty() {
                return Ok(Some(part.to_vec()));
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        let full_key = self.full_key(key)?;
        let request = self
            .client()
            .await
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key);
        let Some(resp) = self.found(request.send().await)? else {
            return Ok(None);
        };
        let etag = resp
            .e_tag()
            .ok_or_else(|| bad_response(format!("S3 GET '{key}' response missing ETag")))?
            .to_owned();
        let bytes = read_body(resp.body).await?;
        Ok(Some(ObjectData { bytes, etag }))
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        let full_key = self.full_key(key)?;
        // Asking for part 1 makes the store say how many parts the object was uploaded in.
        let request = self
            .client()
            .await
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .part_number(1);
        let sent = request.send().await;
        if sent.as_ref().err().and_then(http_status) == Some(416) {
            return Err(SpaceError::Serialization {
                reason: format!("record '{key}' is empty"),
            });
        }
        let Some(resp) = self.found(sent)? else {
            return Ok(None);
        };
        let etag = resp
            .e_tag()
            .ok_or_else(|| bad_response(format!("S3 GET '{key}' response missing ETag")))?
            .to_owned();
        if resp.parts_count().is_some() || is_multipart_etag(&etag) {
            return Err(SpaceError::RecordTimeRejected {
                key: key.to_owned(),
                reason: RecordTimeReason::Multipart,
            });
        }
        let stored_at_unix = store_time_unix(resp.last_modified(), "Last-Modified", key)?;
        let bytes = read_body(resp.body).await?;
        Ok(Some(StoredRecord {
            bytes,
            etag,
            stored_at_unix,
        }))
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        let full_key = self.full_key(key)?;
        let date = DateCapture::default();
        let request = self
            .client()
            .await
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key);
        let request = request.set_if_none_match(etag.map(str::to_owned));
        let sent = request.customize().interceptor(date.clone()).send().await;
        // "Not modified" and a missing object are answered with a time as well.
        let unchanged = sent.as_ref().err().and_then(http_status) == Some(304);
        if unchanged && etag.is_none() {
            return Err(bad_response(format!(
                "S3 answered '{key}' with 304 unasked"
            )));
        }
        let found = if unchanged { None } else { self.found(sent)? };
        let store_time_unix = store_time_unix(date.last().as_ref(), "Date", key)?;
        let object = match found {
            _ if unchanged => ConditionalObject::Unchanged,
            None => ConditionalObject::Absent,
            Some(resp) => {
                let missing = || bad_response(format!("S3 GET '{key}' response missing ETag"));
                let found_etag = resp.e_tag().ok_or_else(missing)?.to_owned();
                let bytes = read_bounded_body(resp.body).await?;
                // A store that ignores the condition sends the same object again.
                if etag == Some(found_etag.as_str()) {
                    ConditionalObject::Unchanged
                } else {
                    ConditionalObject::Found(ObjectData {
                        bytes,
                        etag: found_etag,
                    })
                }
            }
        };
        Ok(Conditional {
            store_time_unix,
            object,
        })
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        let parts = self.get_range_parts(key, start, end_inclusive).await?;
        let Some(mut parts) = parts else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        while let Some(part) = parts.next().await? {
            bytes.extend_from_slice(&part);
        }
        Ok(Some(bytes))
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        if end_inclusive < start {
            return Err(SpaceError::Validation {
                reason: "Range end_inclusive must be >= start".into(),
            });
        }
        let full_key = self.full_key(key)?;
        let range_hdr = format!("bytes={start}-{end_inclusive}");
        let request = self
            .client()
            .await
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key);
        let found = self.found(request.range(range_hdr).send().await)?;
        let parts = found.map(|resp| BodyParts {
            body: resp.body,
            left: (end_inclusive - start).saturating_add(1),
            key: key.to_owned(),
        });
        Ok(parts.map(|parts| Box::new(parts) as Box<dyn RangeParts>))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let full_key = self.full_key(key)?;
        let mut req = self
            .client()
            .await
            .put_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .body(ByteStream::from(body));

        let is_if_none_match = matches!(condition, PutCondition::IfNoneMatchStar);
        let is_if_match = matches!(condition, PutCondition::IfMatch(_));
        match condition {
            PutCondition::Unconditional => {}
            PutCondition::IfNoneMatchStar => {
                req = req.if_none_match("*");
            }
            PutCondition::IfMatch(etag) => {
                req = req.if_match(etag);
            }
        }

        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                let status = http_status(&err);
                let code = service_error_code(&err);
                if is_if_none_match
                    && (matches!(status, Some(409 | 412))
                        || matches!(
                            code,
                            Some("PreconditionFailed" | "ConditionalRequestConflict")
                        ))
                {
                    return Err(SpaceError::AlreadyExists {
                        key: key.to_owned(),
                    });
                }
                if is_if_match
                    && (matches!(status, Some(404 | 409 | 412))
                        || matches!(
                            code,
                            Some("PreconditionFailed" | "NoSuchKey" | "ConditionalRequestConflict")
                        ))
                {
                    return Err(SpaceError::PreconditionFailed {
                        key: key.to_owned(),
                    });
                }
                return Err(self.failed(&err));
            }
        };

        let etag = resp.e_tag().ok_or_else(|| {
            SpaceError::storage(
                S3_PROVIDER,
                std::io::Error::other(format!("S3 PUT '{key}' response missing ETag")),
            )
        })?;
        Ok(etag.to_owned())
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let full_key = self.full_key(key)?;
        match self
            .client()
            .await
            .delete_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(err) => {
                if http_status(&err) == Some(404)
                    || matches!(service_error_code(&err), Some("NoSuchKey" | "NotFound"))
                {
                    return Ok(());
                }
                Err(self.failed(&err))
            }
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let full_prefix = self.full_list_prefix(prefix)?;
        let mut out = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let mut req = self
                .client()
                .await
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&full_prefix);
            if let Some(token) = continuation.take() {
                req = req.continuation_token(token);
            }
            let resp = req.send().await.map_err(|e| self.failed(&e))?;
            for obj in resp.contents() {
                out.extend(self.listed(obj)?);
            }
            if resp.is_truncated() != Some(true) {
                break;
            }
            // Without the rest, a caller would take every object on it for missing.
            let next = resp.next_continuation_token().map(ToOwned::to_owned);
            continuation = Some(next.ok_or_else(|| {
                bad_response(format!("S3 listing of '{prefix}' stops before its end"))
            })?);
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        let full_prefix = self.full_list_prefix(prefix)?;
        let (mut out, mut empty_pages) = (Vec::new(), 0);
        let mut continuation = None;
        while empty_pages < EMPTY_PAGES_MAX {
            let page = self.first_page(&full_prefix, max, continuation.take());
            let page = page.await?;
            out.extend(self.asked_for(page.contents(), &full_prefix)?);
            if out.len() >= max || page.is_truncated() != Some(true) {
                out.sort_by(|a, b| a.key.cmp(&b.key));
                out.truncate(max);
                assert!(out.len() <= max);
                return Ok(out);
            }
            empty_pages += usize::from(page.contents().is_empty());
            let next = page.next_continuation_token().map(ToOwned::to_owned);
            continuation = Some(next.ok_or_else(|| {
                bad_response(format!("S3 listing of '{prefix}' stops before its end"))
            })?);
        }
        Err(bad_response(format!(
            "S3 listing of '{prefix}' has {EMPTY_PAGES_MAX} pages without an object and goes on"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_etags_are_recognised_by_their_part_count() {
        for multipart in ["\"0123456789abcdef-1\"", "\"0123-10000\"", "abc-2"] {
            assert!(is_multipart_etag(multipart), "{multipart}");
        }
        for single in ["\"0123456789abcdef\"", "\"abc-\"", "\"abc-1f\"", "", "\"\""] {
            assert!(!is_multipart_etag(single), "{single}");
        }
    }
}

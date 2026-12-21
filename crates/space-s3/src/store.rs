//! `aws-sdk-s3` implementation of [`space_core::ports::ObjectStore`].

use crate::config::S3StoreConfig;
use async_trait::async_trait;
use aws_credential_types::Credentials;
use aws_sdk_s3::{
    config::{BehaviorVersion, Region},
    error::SdkError,
    primitives::ByteStream,
    Client,
};
use space_core::{
    ports::{ObjectData, ObjectMeta, ObjectStore, PutCondition},
    Result, SpaceError,
};

const S3_PROVIDER: &str = "s3";

/// S3-compatible object store adapter implementing [`ObjectStore`].
#[derive(Debug, Clone)]
pub struct S3ObjectStore {
    client: Client,
    bucket: String,
    prefix: String,
}

impl S3ObjectStore {
    /// Construct an [`S3ObjectStore`] from [`S3StoreConfig`].
    pub async fn from_config(cfg: &S3StoreConfig) -> Result<Self> {
        cfg.validate()?;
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
            aws_sdk_s3::config::Builder::from(&sdk_cfg)
        };

        builder = builder.force_path_style(force_path_style);
        if let Some(url) = &cfg.endpoint_url {
            builder = builder.endpoint_url(url.clone());
        }
        let client = Client::from_conf(builder.build());
        Ok(Self::from_client(
            client,
            cfg.bucket.clone(),
            &cfg.normalized_prefix(),
        ))
    }

    /// Construct directly from a pre-configured `aws_sdk_s3::Client`.
    #[must_use]
    pub fn from_client(client: Client, bucket: String, prefix: &str) -> Self {
        assert_ne!(bucket, "");
        Self {
            client,
            bucket,
            prefix: prefix.trim_matches('/').to_owned(),
        }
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
                reason: format!("invalid S3 object key '{rel_key}'"),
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

    fn strip_prefix(&self, full_key: &str) -> Option<String> {
        if self.prefix.is_empty() {
            Some(full_key.to_owned())
        } else {
            let expected = format!("{}/", self.prefix);
            full_key.strip_prefix(&expected).map(ToOwned::to_owned)
        }
    }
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

#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        let full_key = self.full_key(key)?;
        let resp = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if http_status(&err) == Some(404)
                    || matches!(service_error_code(&err), Some("NoSuchKey" | "NotFound"))
                {
                    return Ok(None);
                }
                return Err(SpaceError::storage(S3_PROVIDER, err));
            }
        };
        let etag = resp.e_tag().ok_or_else(|| {
            SpaceError::storage(
                S3_PROVIDER,
                std::io::Error::other(format!("S3 GET '{key}' response missing ETag")),
            )
        })?;
        let etag = etag.to_owned();
        let collected = resp
            .body
            .collect()
            .await
            .map_err(|e| SpaceError::storage(S3_PROVIDER, e))?;
        Ok(Some(ObjectData {
            bytes: collected.into_bytes().to_vec(),
            etag,
        }))
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        if end_inclusive < start {
            return Err(SpaceError::Validation {
                reason: "Range end_inclusive must be >= start".into(),
            });
        }
        let full_key = self.full_key(key)?;
        let range_hdr = format!("bytes={start}-{end_inclusive}");
        let resp = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&full_key)
            .range(range_hdr)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if http_status(&err) == Some(404)
                    || matches!(service_error_code(&err), Some("NoSuchKey" | "NotFound"))
                {
                    return Ok(None);
                }
                return Err(SpaceError::storage(S3_PROVIDER, err));
            }
        };
        let collected = resp
            .body
            .collect()
            .await
            .map_err(|e| SpaceError::storage(S3_PROVIDER, e))?;
        let bytes = collected.into_bytes().to_vec();
        let max_expected = (end_inclusive - start).saturating_add(1);
        if (bytes.len() as u64) > max_expected {
            return Err(SpaceError::storage(
                S3_PROVIDER,
                std::io::Error::other(format!(
                    "S3 Range GET '{key}' returned {} bytes, expected <= {max_expected}",
                    bytes.len()
                )),
            ));
        }
        Ok(Some(bytes))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let full_key = self.full_key(key)?;
        let mut req = self
            .client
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
                return Err(SpaceError::storage(S3_PROVIDER, err));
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
            .client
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
                Err(SpaceError::storage(S3_PROVIDER, err))
            }
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let full_prefix = self.full_list_prefix(prefix)?;
        let mut out = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&full_prefix);
            if let Some(token) = continuation.take() {
                req = req.continuation_token(token);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| SpaceError::storage(S3_PROVIDER, e))?;
            for obj in resp.contents() {
                let Some(raw_key) = obj.key() else {
                    continue;
                };
                let Some(rel_key) = self.strip_prefix(raw_key) else {
                    continue;
                };
                let etag = obj.e_tag().unwrap_or_default().to_owned();
                let size = u64::try_from(obj.size().unwrap_or(0)).unwrap_or(0);
                out.push(ObjectMeta {
                    key: rel_key,
                    etag,
                    size,
                });
            }
            if resp.is_truncated() == Some(true) {
                continuation = resp.next_continuation_token().map(ToOwned::to_owned);
                if continuation.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

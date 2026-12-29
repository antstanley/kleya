//! Configuration and scoped credentials for [`crate::S3ObjectStore`].

use space_core::{model::records::validate_bucket_name, Result, SpaceError};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Scoped temporary or static S3 credentials (e.g. STS/R2 token delivered via `AttachGrant`).
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct StaticS3Credentials {
    /// AWS/S3 access key ID.
    pub access_key_id: String,
    /// AWS/S3 secret access key.
    pub secret_access_key: String,
    /// Optional temporary session token.
    pub session_token: Option<String>,
}

impl std::fmt::Debug for StaticS3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticS3Credentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Configuration for building an [`crate::S3ObjectStore`].
#[derive(Debug, Clone)]
pub struct S3StoreConfig {
    /// Target S3 bucket name.
    pub bucket: String,
    /// Optional key prefix inside the bucket (empty string when unset).
    pub prefix: String,
    /// Optional custom S3-compatible endpoint URI (e.g. R2, Tigris, `MinIO`, loopback test).
    pub endpoint_url: Option<String>,
    /// Optional region name (defaults to `"us-east-1"` when using custom endpoints without region).
    pub region: Option<String>,
    /// Force path-style addressing (`http://host/bucket/key`); defaults to `true` when
    /// `endpoint_url` is set.
    pub force_path_style: Option<bool>,
    /// Optional explicit credentials overriding ambient environment/IMDS lookup.
    pub static_credentials: Option<StaticS3Credentials>,
}

impl S3StoreConfig {
    /// Validate required bucket and prefix invariants. S3 directory buckets are refused.
    pub fn validate(&self) -> Result<()> {
        validate_bucket_name(&self.bucket)?;
        if self.bucket.contains('/') {
            return Err(SpaceError::Validation {
                reason: "S3 bucket name must contain no '/'".into(),
            });
        }
        if self.prefix.split('/').any(|seg| seg == "..")
            || self.prefix.chars().any(char::is_control)
        {
            return Err(SpaceError::Validation {
                reason: "S3 prefix must not contain '..' segments or control characters".into(),
            });
        }
        if let Some(url) = &self.endpoint_url {
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(SpaceError::Validation {
                    reason: "S3 endpoint_url must start with http:// or https://".into(),
                });
            }
        }
        Ok(())
    }

    /// Return normalized prefix without leading or trailing slashes.
    #[must_use]
    pub fn normalized_prefix(&self) -> String {
        self.prefix.trim_matches('/').to_owned()
    }
}

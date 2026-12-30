//! Typed error model for `kleya-node-aws` mapped onto `node-provider/v1` error codes.

use kleya_core::{error::BoxError, util::abridged};
use node_core::ProviderErrorCode;

/// Characters of a message to the operator.
const MESSAGE_CHARS_MAX: usize = 512;

/// Result alias for `kleya-node-aws`.
pub type Result<T, E = AwsPluginError> = std::result::Result<T, E>;

/// Typed failure modes inside `kleya-node-aws`.
#[derive(Debug, thiserror::Error)]
pub enum AwsPluginError {
    /// Invalid configuration, launch spec, or JSON-RPC input.
    #[error("{0}")]
    ConfigInvalid(String),
    /// Requested AWS resource was not found.
    #[error("{0}")]
    NotFound(String),
    /// AWS says that no instance has the ID.
    #[error("instance {instance} not found in {region}")]
    NoInstance {
        /// The ID that was asked for.
        instance: String,
        /// The region that was asked, and whether that was not at AWS itself.
        region: String,
        /// The account and region that were asked, if AWS itself has named the account.
        scope: Option<String>,
    },
    /// Wait deadline elapsed before target state was reached.
    #[error("{0}")]
    Timeout(String),
    /// Resource exists but is not managed by Kleya.
    #[error("{0}")]
    Unmanaged(String),
    /// Operation was cancelled via RPC `cancel` or SIGINT.
    #[error("{0}")]
    Cancelled(String),
    /// A resource is no longer as it was when a plan was shown.
    #[error("{0}")]
    Conflict(String),
    /// Expected field missing on an otherwise successful AWS SDK response.
    #[error("missing field in AWS response: {0}")]
    MissingField(&'static str),
    /// Required SSM parameter was not found or had no value.
    #[error("ssm parameter not found: {0}")]
    SsmMissing(String),
    /// AWS has no room for the instance now. Nothing was started.
    #[error("{0}")]
    Capacity(String),
    /// A quota of the account is reached. Nothing was started.
    #[error("{0}")]
    Quota(String),
    /// A step failed after or before another one, so the operator has to know what is left.
    #[error("{state}: {source}")]
    Unfinished {
        /// What exists now, and what to do about it.
        state: String,
        /// Why the step failed.
        source: Box<AwsPluginError>,
    },
    /// The Node is terminated, but its spot request had started another instance before.
    #[error(
        "{ended} is terminated and its spot request has ended, but the request had already \
         started {other} in its place, which still costs money. If you do not need it, run: \
         {way_on}"
    )]
    Replaced {
        /// The instance that is terminated.
        ended: String,
        /// The instance that is still there.
        other: String,
        /// The command that terminates it.
        way_on: String,
    },
    /// Upstream AWS SDK failure with flattened cause chain.
    #[error("aws sdk: {}", causes(.0))]
    Sdk(#[source] BoxError),
}

impl AwsPluginError {
    /// Wrap any AWS SDK error preserving its full source chain.
    pub fn sdk<E: std::error::Error + Send + Sync + 'static>(err: E) -> Self {
        Self::Sdk(Box::new(err))
    }

    /// Say what this failure leaves behind.
    #[must_use]
    pub fn leaving(self, state: String) -> Self {
        Self::Unfinished {
            state,
            source: Box::new(self),
        }
    }

    /// Map this error to a stable `node-provider/v1` [`ProviderErrorCode`].
    #[must_use]
    pub fn code(&self) -> ProviderErrorCode {
        match self {
            Self::ConfigInvalid(_) => ProviderErrorCode::ConfigInvalid,
            Self::NotFound(_) | Self::NoInstance { .. } | Self::SsmMissing(_) => {
                ProviderErrorCode::NotFound
            }
            Self::Timeout(_) => ProviderErrorCode::Timeout,
            Self::Unmanaged(_) => ProviderErrorCode::Unmanaged,
            Self::Cancelled(_) => ProviderErrorCode::Cancelled,
            Self::Conflict(_) => ProviderErrorCode::Conflict,
            Self::Capacity(_) => ProviderErrorCode::Capacity,
            Self::Quota(_) => ProviderErrorCode::Quota,
            Self::Unfinished { source, .. } => source.code(),
            Self::Replaced { .. } | Self::MissingField(_) | Self::Sdk(_) => {
                ProviderErrorCode::Provider
            }
        }
    }

    /// The verified account and region in which no instance has the ID that was asked for.
    #[must_use]
    pub fn verified_absence(&self) -> Option<&str> {
        match self {
            Self::NoInstance { scope, .. } => scope.as_deref(),
            _ => None,
        }
    }

    /// Sanitized operator-facing error message without control characters.
    #[must_use]
    pub fn sanitized_message(&self) -> String {
        let raw = self.to_string();
        let cleaned: String = raw
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if cleaned.trim().is_empty() {
            "aws provider error".into()
        } else {
            abridged(&cleaned, MESSAGE_CHARS_MAX)
        }
    }
}

impl From<kleya_core::Error> for AwsPluginError {
    fn from(err: kleya_core::Error) -> Self {
        match err {
            kleya_core::Error::ConfigInvalid { reason }
            | kleya_core::Error::BootstrapRender { reason }
            | kleya_core::Error::UserDataNotUtf8 { reason } => Self::ConfigInvalid(reason),
            kleya_core::Error::UserDataTooLarge { bytes, max } => {
                Self::ConfigInvalid(format!("user-data exceeds limit: {bytes} > {max}"))
            }
            kleya_core::Error::InstanceNotFound { name, region } => {
                Self::NotFound(format!("instance {name} not found in {region}"))
            }
            kleya_core::Error::LaunchWaitTimeout {
                instance,
                elapsed_seconds,
            } => Self::Timeout(format!(
                "instance {instance} did not reach running within {elapsed_seconds}s"
            )),
            kleya_core::Error::Cancelled { instance } => {
                Self::Cancelled(format!("cancelled wait for {instance}"))
            }
            kleya_core::Error::UnmanagedInstance { instance } => {
                Self::Unmanaged(format!("instance {instance} is not managed by kleya"))
            }
            other => Self::Sdk(Box::new(other)),
        }
    }
}

fn causes(error: &BoxError) -> String {
    let mut text = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        let part = cause.to_string();
        if !part.is_empty() && !text.ends_with(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        next = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_error_variant_to_expected_provider_code() {
        assert_eq!(
            AwsPluginError::ConfigInvalid("bad".into()).code(),
            ProviderErrorCode::ConfigInvalid
        );
        assert_eq!(
            AwsPluginError::NotFound("gone".into()).code(),
            ProviderErrorCode::NotFound
        );
        assert_eq!(
            AwsPluginError::Timeout("late".into()).code(),
            ProviderErrorCode::Timeout
        );
        assert_eq!(
            AwsPluginError::Unmanaged("foreign".into()).code(),
            ProviderErrorCode::Unmanaged
        );
        assert_eq!(
            AwsPluginError::Cancelled("ctrl-c".into()).code(),
            ProviderErrorCode::Cancelled
        );
        assert_eq!(
            AwsPluginError::Conflict("changed".into()).code(),
            ProviderErrorCode::Conflict
        );
        assert_eq!(
            AwsPluginError::MissingField("id").code(),
            ProviderErrorCode::Provider
        );
        assert_eq!(
            AwsPluginError::Capacity("full".into()).code(),
            ProviderErrorCode::Capacity
        );
        assert_eq!(
            AwsPluginError::Quota("reached".into()).code(),
            ProviderErrorCode::Quota
        );
    }

    #[test]
    fn a_failure_that_leaves_something_keeps_its_code_and_cause() {
        let err = AwsPluginError::Timeout("late".into()).leaving("the Node still runs".into());
        assert_eq!(err.code(), ProviderErrorCode::Timeout);
        assert_eq!(err.sanitized_message(), "the Node still runs: late");
    }

    #[test]
    fn sanitizes_control_characters_in_messages() {
        let err = AwsPluginError::ConfigInvalid("line1\nline2\x1b[31m".into());
        let msg = err.sanitized_message();
        assert!(!msg.chars().any(char::is_control));
        assert!(msg.contains("line1"));
    }
}

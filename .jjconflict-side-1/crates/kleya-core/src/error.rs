//! One Error enum per crate, via `thiserror`. Adapter errors wrap in here.

#![allow(missing_docs)]

use crate::model::instance::InstanceId;

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid value caught by `Config::validate`, CLI validation, or domain-type construction.
    #[error("config invalid: {reason}")]
    ConfigInvalid { reason: String },

    #[error("user-data is too large: {bytes} > {max}")]
    UserDataTooLarge { bytes: usize, max: usize },

    #[error("user-data file is not valid utf-8: {reason}")]
    UserDataNotUtf8 { reason: String },

    #[error("instance not found: name={name} region={region}")]
    InstanceNotFound { name: String, region: String },

    #[error("ambiguous handle: {name} matches {} instances", .candidates.len())]
    AmbiguousHandle {
        name: String,
        candidates: Vec<InstanceId>,
    },

    #[error("ambiguous handle: {name} matches {} nodes", .candidates.len())]
    AmbiguousNodeHandle {
        name: String,
        candidates: Vec<String>,
    },

    #[error("launch timed out after {elapsed_seconds}s for {instance}")]
    LaunchWaitTimeout {
        instance: InstanceId,
        elapsed_seconds: u32,
    },

    #[error("timed out after {elapsed_seconds}s waiting for {node}")]
    NodeWaitTimeout { node: String, elapsed_seconds: u32 },

    #[error("cancelled: {instance}")]
    Cancelled { instance: InstanceId },

    #[error("cancelled: {node}")]
    NodeWaitCancelled { node: String },

    /// Instance was found but lacks Kleya management ownership.
    #[error("instance {instance} is not managed by kleya")]
    UnmanagedInstance { instance: InstanceId },

    /// Node was found but lacks Kleya management ownership.
    #[error("node {node} is not managed by kleya")]
    UnmanagedNode { node: String },

    /// Bootstrap user-data template rendering failed.
    #[error("bootstrap template render failed: {reason}")]
    BootstrapRender { reason: String },

    /// The Node is not ready, or did not become so in time. The status says why.
    #[error("{status}")]
    CloudInitFailed { status: String },

    /// User declined a confirmation or consent prompt, or interrupted the command. `kleya` adds
    /// `--yes` to the message if the command has it.
    #[error("aborted by user")]
    UserAborted,

    /// No default VPC exists in the region.
    #[error("no default VPC in region {region}")]
    NoDefaultVpc { region: String },

    /// Default VPC exists but contains no subnets.
    #[error("no subnet in default VPC of region {region}")]
    NoSubnetInDefaultVpc { region: String },

    /// Another host has taken the Space workspace, or its `strict` lease could not be checked in
    /// time.
    #[error("workspace lease fenced ({space}/{workspace}): {reason}")]
    LeaseFenced {
        space: String,
        workspace: String,
        reason: String,
    },

    /// The Node is revoked on this host, but nothing shows that it knows.
    #[error(
        "node {node} is revoked: this host no longer trusts it, but it did not acknowledge \
         ({reason}); to tell it again, run: kleya node revoke {node}"
    )]
    RevokeNotAcknowledged { node: String, reason: String },

    /// A daemon on a Node has another build revision than this host. The reason names both and the
    /// command that helps.
    #[error("{reason}")]
    RevisionMismatch { reason: String },

    /// Out-of-process provider or capability plugin returned a structured failure.
    #[error("plugin {plugin} failed ({code}): {message}")]
    PluginFailed {
        plugin: String,
        code: String,
        message: String,
    },

    /// The provider has no room for the requested Node now. Nothing was started.
    #[error("provider {provider} has no capacity: {message}")]
    CapacityUnavailable { provider: String, message: String },

    /// A limit of the provider account is reached. Nothing was started.
    #[error("quota of provider {provider} reached: {message}")]
    QuotaExceeded { provider: String, message: String },

    /// The kernel of a Node ended processes of a session, and its program then failed.
    #[error("memory ran out: {reason}")]
    MemoryExhausted { reason: String },

    #[error("adapter {provider}: {source}")]
    Adapter {
        provider: &'static str,
        #[source]
        source: BoxError,
    },

    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    #[must_use]
    pub fn adapter<E>(provider: &'static str, source: E) -> Self
    where
        E: Into<BoxError>,
    {
        Self::Adapter {
            provider,
            source: source.into(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_handle_renders_count() {
        let e = Error::AmbiguousHandle {
            name: "devbox".into(),
            candidates: vec![
                InstanceId::new("i-deadbeef").unwrap(),
                InstanceId::new("i-cafef00d").unwrap(),
            ],
        };
        let s = format!("{e}");
        assert!(s.contains("devbox"));
        assert!(s.contains('2'));
    }

    #[test]
    fn user_data_too_large_renders_bytes_and_max() {
        let e = Error::UserDataTooLarge {
            bytes: 17_000,
            max: 16_384,
        };
        let s = format!("{e}");
        assert!(s.contains("17000"));
        assert!(s.contains("16384"));
    }

    #[test]
    fn cancelled_display_contains_instance() {
        let e = Error::Cancelled {
            instance: InstanceId::new("i-cafef00d").unwrap(),
        };
        let s = format!("{e}");
        assert!(s.contains("cancelled"), "got: {s}");
        assert!(s.contains("i-cafef00d"), "got: {s}");
    }

    #[test]
    fn user_aborted_renders() {
        let e = Error::UserAborted;
        assert_eq!(format!("{e}"), "aborted by user");
    }

    #[test]
    fn capacity_and_quota_name_the_provider_and_the_reason() {
        let capacity = Error::CapacityUnavailable {
            provider: "aws".into(),
            message: "no m8g.xlarge in eu-west-1a".into(),
        };
        let quota = Error::QuotaExceeded {
            provider: "aws".into(),
            message: "L-34B43A08".into(),
        };
        let shown = format!("{capacity}");
        assert!(shown.contains("aws") && shown.contains("eu-west-1a"));
        assert!(shown.contains("no capacity"));
        let shown = format!("{quota}");
        assert!(shown.contains("aws") && shown.contains("L-34B43A08"));
        assert!(shown.contains("quota"));
    }

    #[test]
    fn lease_fenced_and_plugin_failed_render() {
        let fenced = Error::LeaseFenced {
            space: "demo".into(),
            workspace: "main".into(),
            reason: "superseded by epoch 4".into(),
        };
        let s = format!("{fenced}");
        assert!(s.contains("demo") && s.contains("main") && s.contains("epoch 4"));

        let silent = Error::RevokeNotAcknowledged {
            node: "box-1".into(),
            reason: "timed out".into(),
        };
        let s = format!("{silent}");
        for part in ["no longer trusts", "timed out", "kleya node revoke box-1"] {
            assert!(s.contains(part), "{s}");
        }

        let plugin = Error::PluginFailed {
            plugin: "aws".into(),
            code: "unauthorized".into(),
            message: "access denied".into(),
        };
        let p = format!("{plugin}");
        assert!(p.contains("aws") && p.contains("unauthorized") && p.contains("access denied"));
    }
}

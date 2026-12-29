//! Provider configuration parsed from `[providers.aws]` (`provider_config`).

use crate::{
    backend::Backend,
    client::load_sdk_config,
    identity::check_account,
    limits::{DISK_GIB_DEFAULT, EC2_DISK_GIB_MAX, EC2_DISK_GIB_MIN},
    AwsPluginError, Result,
};
use aws_config::SdkConfig;
use kleya_core::model::{
    market::{MarketKind, SpotType},
    region::{AmiId, Region, SubnetId},
};
use node_core::ARTIFACT_URL_BYTES_MAX;
use serde::{Deserialize, Serialize};

/// Default AWS region when omitted from `[providers.aws]`.
pub const DEFAULT_REGION: &str = "eu-west-1";
/// Default EC2 instance type when omitted from `[providers.aws]`.
pub const DEFAULT_INSTANCE_TYPE: &str = "m8g.xlarge";
/// Default Amazon Linux 2023 AMI alias.
pub const DEFAULT_AMI_ALIAS: &str = "amazon-linux-2023-arm64";
/// Default Node.js major version installed in bootstrap.
pub const DEFAULT_NODE_MAJOR: u8 = 24;
/// Default Python minor version installed in bootstrap.
pub const DEFAULT_PYTHON_VERSION: &str = "3.12";

/// Pinned release binary URL (`https://` or `s3://`) and 64-hex SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPin {
    /// Pinned download URL (`https://...` or `s3://...`).
    pub url: String,
    /// Lowercase or uppercase 64-character hexadecimal SHA-256 digest.
    pub sha256: String,
}

impl ArtifactPin {
    /// Validate URL scheme, shell-safety, length, and SHA-256 digest syntax.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if URL or digest is invalid,
    /// or if an `s3://` URL is requested without `allow_s3`.
    pub fn validate(&self, label: &str, allow_s3: bool) -> Result<()> {
        let valid_scheme =
            self.url.starts_with("https://") || (allow_s3 && self.url.starts_with("s3://"));
        if !valid_scheme {
            return Err(AwsPluginError::ConfigInvalid(format!(
                "artifact '{label}' must use https:// (or s3:// with --enrollment secret)"
            )));
        }
        if self.url.len() > ARTIFACT_URL_BYTES_MAX
            || self
                .url
                .bytes()
                .any(|b| !b.is_ascii_graphic() || matches!(b, b'\'' | b'@' | b'?' | b'#'))
        {
            return Err(AwsPluginError::ConfigInvalid(format!(
                "artifact '{label}' URL contains disallowed characters or exceeds 2048 bytes"
            )));
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AwsPluginError::ConfigInvalid(format!(
                "artifact '{label}' sha256 must be 64 hex characters"
            )));
        }
        Ok(())
    }
}

/// Pinned binaries for one Linux CPU architecture (`aarch64` or `x86_64`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchArtifacts {
    /// Core daemon binary (`kleyad`).
    pub kleyad: ArtifactPin,
    /// Nodes capability daemon binary (`kleya-noded`).
    #[serde(rename = "kleya-noded")]
    pub kleya_noded: ArtifactPin,
    /// CLI binary (`kleya`).
    pub kleya: ArtifactPin,
    /// Optional AWS workload enrollment helper (`kleya-enroll-aws`).
    #[serde(default, rename = "kleya-enroll-aws")]
    pub kleya_enroll_aws: Option<ArtifactPin>,
    /// Optional Spaces capability daemon binary (`kleya-spaced`).
    #[serde(default, rename = "kleya-spaced")]
    pub kleya_spaced: Option<ArtifactPin>,
}

/// Architecture-keyed release binary pins supplied via `provider_config.artifacts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseArtifacts {
    /// Linux `aarch64` binaries.
    #[serde(default)]
    pub arm64: Option<ArchArtifacts>,
    /// Linux `x86_64` binaries.
    #[serde(default)]
    pub x86_64: Option<ArchArtifacts>,
}

fn default_region() -> String {
    DEFAULT_REGION.into()
}

fn default_instance_type() -> String {
    DEFAULT_INSTANCE_TYPE.into()
}

const fn default_market() -> MarketKind {
    MarketKind::Spot
}

const fn default_disk_gib() -> u32 {
    DISK_GIB_DEFAULT
}

/// Check the size of a root disk in GiB.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] outside `EC2_DISK_GIB_MIN..=EC2_DISK_GIB_MAX`.
pub fn check_disk_gib(gib: u32) -> Result<u32> {
    if !(EC2_DISK_GIB_MIN..=EC2_DISK_GIB_MAX).contains(&gib) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "a disk of {gib} GiB is out of range for an EC2 Node: \
             choose {EC2_DISK_GIB_MIN} to {EC2_DISK_GIB_MAX} GiB"
        )));
    }
    Ok(gib)
}

fn default_ami_alias() -> String {
    DEFAULT_AMI_ALIAS.into()
}

const fn default_true() -> bool {
    true
}

const fn default_node_major() -> u8 {
    DEFAULT_NODE_MAJOR
}

fn default_python_version() -> String {
    DEFAULT_PYTHON_VERSION.into()
}

/// Validated AWS provider configuration extracted from `provider_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AwsProviderConfig {
    /// Target AWS region (default `eu-west-1`).
    #[serde(default = "default_region")]
    pub region: String,
    /// Optional AWS CLI profile name.
    #[serde(default)]
    pub profile: Option<String>,
    /// The only account in which this configuration may be used.
    #[serde(default)]
    pub account_id: Option<String>,
    /// KMS key for `--enrollment secret` that kleya did not make.
    #[serde(default)]
    pub enrollment_key_arn: Option<String>,
    /// Instance profile for `--enrollment secret` that kleya did not make.
    #[serde(default)]
    pub instance_profile_arn: Option<String>,
    /// Optional custom AWS endpoint URL (e.g. Floci emulator).
    #[serde(default)]
    pub endpoint_url: Option<String>,
    /// The backend of a launch that does not choose one (default `ec2`).
    #[serde(default)]
    pub backend: Backend,
    /// Default EC2 instance type (default `m8g.xlarge`).
    #[serde(default = "default_instance_type")]
    pub instance_type: String,
    /// Default capacity market (`spot` or `on-demand`, default `spot`).
    #[serde(default = "default_market")]
    pub market: MarketKind,
    /// Size of the root disk in GiB (default `100`).
    #[serde(default = "default_disk_gib")]
    pub disk_gib: u32,
    /// Spot request persistence (`one-time` or `persistent`), `one-time` if it is not set. It
    /// has no meaning for `on-demand`.
    #[serde(default)]
    pub spot_type: Option<SpotType>,
    /// AL2023 AMI alias (`amazon-linux-2023-arm64` or `amazon-linux-2023-x86_64`).
    #[serde(default = "default_ami_alias")]
    pub ami_alias: String,
    /// Optional explicit AMI ID overriding `ami_alias`.
    #[serde(default)]
    pub ami_id: Option<String>,
    /// Optional explicit subnet ID overriding default VPC resolution.
    #[serde(default)]
    pub subnet_id: Option<String>,
    /// Whether to install `xterm-ghostty` terminfo during bootstrap (default `true`).
    #[serde(default = "default_true")]
    pub install_ghostty_terminfo: bool,
    /// Whether to install AL2023 `"Development Tools"` group (default `false`).
    #[serde(default)]
    pub install_dev_tools: bool,
    /// Node.js major version (`>= 18`, default `24`).
    #[serde(default = "default_node_major")]
    pub node_major: u8,
    /// Python minor version (default `"3.12"`).
    #[serde(default = "default_python_version")]
    pub python_version: String,
    /// Pinned Linux binary artifacts for first-boot installation.
    #[serde(default)]
    pub artifacts: ReleaseArtifacts,
}

impl Default for AwsProviderConfig {
    fn default() -> Self {
        Self {
            region: default_region(),
            profile: None,
            account_id: None,
            enrollment_key_arn: None,
            instance_profile_arn: None,
            endpoint_url: None,
            backend: Backend::default(),
            instance_type: default_instance_type(),
            market: default_market(),
            disk_gib: default_disk_gib(),
            spot_type: None,
            ami_alias: default_ami_alias(),
            ami_id: None,
            subnet_id: None,
            install_ghostty_terminfo: true,
            install_dev_tools: false,
            node_major: default_node_major(),
            python_version: default_python_version(),
            artifacts: ReleaseArtifacts::default(),
        }
    }
}

impl AwsProviderConfig {
    /// Parse and validate `provider_config` JSON from a `node-provider/v1` request.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if the JSON object contains
    /// invalid fields, malformed IDs, or out-of-range settings.
    pub fn from_value(value: &serde_json::Value) -> Result<Self> {
        if !value.is_object() {
            return Err(AwsPluginError::ConfigInvalid(
                "provider_config must be a JSON object".into(),
            ));
        }
        let cfg: Self = serde_json::from_value(value.clone()).map_err(|e| {
            AwsPluginError::ConfigInvalid(format!("invalid aws provider_config: {e}"))
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate all fields of [`AwsProviderConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] on invalid region, AMI, subnet,
    /// instance type, or bootstrap version fields.
    pub fn validate(&self) -> Result<()> {
        Region::new(&self.region)?;
        if self.instance_type.trim().is_empty() || self.instance_type.chars().any(char::is_control)
        {
            return Err(AwsPluginError::ConfigInvalid(
                "instance_type must be a nonempty control-free string".into(),
            ));
        }
        check_disk_gib(self.disk_gib)?;
        if let Some(account) = &self.account_id {
            check_account(account)?;
        }
        if self.enrollment_key_arn.is_some() != self.instance_profile_arn.is_some() {
            return Err(AwsPluginError::ConfigInvalid(
                "set both enrollment_key_arn and instance_profile_arn, or neither: the role in \
                 the profile has to be allowed to use that key"
                    .into(),
            ));
        }
        if let Some(ami) = &self.ami_id {
            AmiId::new(ami)?;
        } else if !matches!(
            self.ami_alias.as_str(),
            "amazon-linux-2023-arm64" | "amazon-linux-2023-x86_64"
        ) {
            return Err(AwsPluginError::ConfigInvalid(format!(
                "unknown ami_alias '{}'",
                self.ami_alias
            )));
        }
        if let Some(subnet) = &self.subnet_id {
            SubnetId::new(subnet)?;
        }
        if self.node_major < 18 {
            return Err(AwsPluginError::ConfigInvalid(
                "node_major must be >= 18".into(),
            ));
        }
        if self.python_version.is_empty()
            || !self
                .python_version
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.')
        {
            return Err(AwsPluginError::ConfigInvalid(
                "python_version must be numeric (e.g. 3.12)".into(),
            ));
        }
        Ok(())
    }

    /// The settings of the AWS SDK for the region, profile and endpoint of this configuration.
    pub async fn sdk(&self) -> SdkConfig {
        let endpoint = self.effective_endpoint_url();
        load_sdk_config(&self.region, endpoint.as_deref(), self.profile.as_deref()).await
    }

    /// Resolve effective custom endpoint URL (config takes precedence over env).
    #[must_use]
    pub fn effective_endpoint_url(&self) -> Option<String> {
        self.endpoint_url
            .clone()
            .or_else(|| std::env::var("KLEYA_AWS_ENDPOINT_URL").ok())
            .filter(|s| !s.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_spec_compliant() {
        let cfg = AwsProviderConfig::from_value(&json!({})).unwrap();
        assert_eq!(cfg.region, "eu-west-1");
        assert_eq!(cfg.instance_type, "m8g.xlarge");
        assert_eq!(cfg.market, MarketKind::Spot);
        assert_eq!(cfg.spot_type, None);
        assert_eq!(cfg.disk_gib, 100);
        assert_eq!(cfg.ami_alias, "amazon-linux-2023-arm64");
        assert!(cfg.install_ghostty_terminfo);
    }

    #[test]
    fn a_configured_backend_has_to_exist() {
        let read = |value| AwsProviderConfig::from_value(&value);
        assert_eq!(read(json!({})).unwrap().backend, Backend::Ec2);
        let named = read(json!({"backend": "ec2"})).unwrap();
        assert_eq!(named.backend, Backend::Ec2);
        assert_eq!(serde_json::to_value(&named).unwrap()["backend"], "ec2");
        for other in ["fargate", "microvm"] {
            let err = read(json!({ "backend": other })).unwrap_err();
            assert_eq!(err.code(), node_core::ProviderErrorCode::ConfigInvalid);
            let told = format!("does not know the backend '{other}', only 'ec2'");
            assert!(err.to_string().contains(&told), "{err}");
        }
    }

    #[test]
    fn disk_size_is_bounded() {
        for gib in [8, 9, 16_383, 16_384] {
            let cfg = AwsProviderConfig::from_value(&json!({ "disk_gib": gib })).unwrap();
            assert_eq!(cfg.disk_gib, gib);
        }
        for gib in [0, 7, 16_385] {
            let err = AwsProviderConfig::from_value(&json!({ "disk_gib": gib })).unwrap_err();
            assert!(err.to_string().contains("8 to 16384 GiB"), "{err}");
        }
    }

    #[test]
    fn an_account_is_checked_and_the_two_arns_belong_together() {
        let read = |value| AwsProviderConfig::from_value(&value);
        let cfg = read(json!({"account_id": "111122223333"})).unwrap();
        assert_eq!(cfg.account_id.as_deref(), Some("111122223333"));
        for wrong in [
            json!("11112222333"),
            json!("1111222233334"),
            json!(111_122_223_333_u64),
        ] {
            assert!(read(json!({ "account_id": wrong })).is_err());
        }
        let (key, profile) = ("arn:key", "arn:profile");
        let both = json!({"enrollment_key_arn": key, "instance_profile_arn": profile});
        assert!(read(both).is_ok());
        assert!(read(json!({ "enrollment_key_arn": key })).is_err());
        assert!(read(json!({ "instance_profile_arn": profile })).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_bad_region() {
        assert!(AwsProviderConfig::from_value(&json!({"unknown": 1})).is_err());
        assert!(AwsProviderConfig::from_value(&json!({"region": "not a region"})).is_err());
        assert!(AwsProviderConfig::from_value(&json!({"ami_alias": "ubuntu"})).is_err());
    }

    #[test]
    fn artifact_pin_rejects_s3_without_secret_mode_and_unsafe_urls() {
        let s3 = ArtifactPin {
            url: "s3://bucket/kleyad".into(),
            sha256: "a".repeat(64),
        };
        assert!(s3.validate("kleyad", false).is_err());
        assert!(s3.validate("kleyad", true).is_ok());

        let bad_url = ArtifactPin {
            url: "https://example.org/bin'evil".into(),
            sha256: "a".repeat(64),
        };
        assert!(bad_url.validate("kleyad", true).is_err());

        let bad_sha = ArtifactPin {
            url: "https://example.org/kleyad".into(),
            sha256: "short".into(),
        };
        assert!(bad_sha.validate("kleyad", true).is_err());
    }
}

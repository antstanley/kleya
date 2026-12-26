//! Controller-side AWS secret enrollment (`enrollment-preflight` and `enrollment-seal`).
//!
//! Workload-side `IMDSv2` + KMS decryption lives exclusively in `kleya-enroll-aws`.

use crate::{
    config::AwsProviderConfig,
    identity,
    setup::{Place, Setup},
    AwsPluginError, Result,
};
use aws_config::SdkConfig;
use aws_sdk_kms::{primitives::Blob, Client as KmsClient};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use std::collections::HashMap;
use zeroize::Zeroizing;

fn config_error(detail: &str) -> AwsPluginError {
    AwsPluginError::ConfigInvalid(format!(
        "secret enrollment cannot use enrollment_key_arn and instance_profile_arn of \
         [providers.aws]: {detail}. Correct them, or remove both and run `kleya node provider \
         setup aws`"
    ))
}

/// Validate KMS key ARN shape for `account` and `region`, returning the AWS partition.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if the ARN does not match
/// `arn:<partition>:kms:<region>:<account>:key/<key-id>`.
///
/// # Panics
///
/// Panics if `account` or `region` is empty.
pub fn parse_kms_partition<'a>(key_arn: &'a str, account: &str, region: &str) -> Result<&'a str> {
    assert_ne!(account, "");
    assert_ne!(region, "");
    let part = key_arn
        .split(':')
        .nth(1)
        .filter(|v| matches!(*v, "aws" | "aws-cn" | "aws-us-gov"))
        .ok_or_else(|| config_error("invalid KMS partition"))?;
    let suffix = key_arn
        .strip_prefix(&format!("arn:{part}:kms:{region}:{account}:key/"))
        .ok_or_else(|| config_error("KMS key ARN does not match account or region"))?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(config_error("invalid KMS key identifier"));
    }
    Ok(part)
}

/// Build the KMS encryption context binding a sealed secret to one EC2 instance ARN.
///
/// # Panics
///
/// Panics if `partition` or `host_id` is empty.
#[must_use]
pub fn build_seal_encryption_context(
    partition: &str,
    region: &str,
    account: &str,
    host_id: &str,
    nonce: &str,
    controller: &str,
    node_endpoint: &str,
) -> HashMap<String, String> {
    assert_ne!(partition, "");
    assert_ne!(host_id, "");
    let instance_arn = format!("arn:{partition}:ec2:{region}:{account}:instance/{host_id}");
    HashMap::from([
        ("purpose".into(), "kleya/enroll/1".into()),
        ("instance".into(), instance_arn),
        ("nonce".into(), nonce.to_owned()),
        ("controller".into(), controller.to_owned()),
        ("service".into(), node_endpoint.to_owned()),
    ])
}

/// Find and check what `--enrollment secret` needs: the key and instance profile that the
/// configuration names, or else those that the setup of this account and region made.
///
/// Returns `(scope, delivery_key_arn)`.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if one is missing or cannot be used, and
/// [`AwsPluginError::Sdk`] if one cannot be read.
pub async fn preflight(sdk: &SdkConfig, cfg: &AwsProviderConfig) -> Result<(String, String)> {
    let identity = identity::resolve(sdk, cfg.account_id.as_deref()).await?;
    let place = Place::of(&identity, &cfg.region, cfg.profile.as_deref());
    let scope = place.scope();
    let key = match (&cfg.enrollment_key_arn, &cfg.instance_profile_arn) {
        (Some(key), Some(profile)) => {
            check_configured(sdk, &place, key, profile).await?;
            key.clone()
        }
        _ => Setup::new(sdk, place).enrollment().await?.key_arn,
    };
    Ok((scope, key))
}

/// Verify a single-role instance profile and a symmetric key that kleya did not make.
async fn check_configured(cfg: &SdkConfig, place: &Place, key: &str, profile: &str) -> Result<()> {
    let account = &place.account;
    let partition = parse_kms_partition(key, account, &place.region)?;
    if !profile.starts_with(&format!("arn:{partition}:iam::{account}:instance-profile/")) {
        return Err(config_error(
            "instance profile ARN account/partition mismatch",
        ));
    }
    let profile_name = profile
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| config_error("empty instance profile name"))?;
    let iam_out = aws_sdk_iam::Client::new(cfg)
        .get_instance_profile()
        .instance_profile_name(profile_name)
        .send()
        .await
        .map_err(AwsPluginError::sdk)?;
    let details = iam_out
        .instance_profile()
        .ok_or(AwsPluginError::MissingField("instance_profile"))?;
    if details.arn() != profile || details.roles().len() != 1 {
        return Err(config_error(
            "instance profile ARN must match exactly and attach exactly one role",
        ));
    }
    let kms_out = KmsClient::new(cfg)
        .describe_key()
        .key_id(key)
        .send()
        .await
        .map_err(AwsPluginError::sdk)?;
    let meta = kms_out
        .key_metadata()
        .ok_or(AwsPluginError::MissingField("key_metadata"))?;
    if meta.arn() != Some(key)
        || !meta.enabled()
        || meta.key_spec().map(aws_sdk_kms::types::KeySpec::as_str) != Some("SYMMETRIC_DEFAULT")
        || meta
            .key_usage()
            .map(aws_sdk_kms::types::KeyUsageType::as_str)
            != Some("ENCRYPT_DECRYPT")
    {
        return Err(config_error(
            "KMS key must be enabled, symmetric, and ENCRYPT_DECRYPT",
        ));
    }
    Ok(())
}

/// Parameters required to seal an enrollment secret via AWS KMS.
pub struct SealRequest<'a> {
    /// AWS region for the KMS key and EC2 instance ARN.
    pub region: &'a str,
    /// The only account in which this may happen.
    pub account_id: Option<&'a str>,
    /// Pinned KMS key ARN.
    pub delivery_key: &'a str,
    /// Target EC2 instance ID.
    pub host_id: &'a str,
    /// 64-hex launch nonce.
    pub nonce: &'a str,
    /// Controller 64-hex `iroh::EndpointId`.
    pub controller: &'a str,
    /// Node 64-hex `iroh::EndpointId`.
    pub node_endpoint: &'a str,
    /// Base64-encoded 32-byte enrollment secret.
    pub secret_b64: &'a str,
}

/// Seal a 32-byte base64 enrollment secret with AWS KMS bound to the target EC2 instance ARN.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] on bad key ARN or secret length, or
/// [`AwsPluginError::Sdk`] if KMS `Encrypt` fails or returns a mismatched key ARN.
pub async fn seal(cfg: &SdkConfig, req: &SealRequest<'_>) -> Result<String> {
    kleya_core::model::instance::InstanceId::new(req.host_id)?;
    if !node_core::is_lower_hex_64(req.nonce)
        || !node_core::is_lower_hex_64(req.controller)
        || !node_core::is_lower_hex_64(req.node_endpoint)
    {
        return Err(AwsPluginError::ConfigInvalid(
            "nonce, controller, and node_endpoint must be 64 lowercase hex chars".into(),
        ));
    }
    let raw =
        Zeroizing::new(B64.decode(req.secret_b64).map_err(|_| {
            AwsPluginError::ConfigInvalid("invalid base64 enrollment secret".into())
        })?);
    let secret: Zeroizing<[u8; 32]> =
        Zeroizing::new(raw.as_slice().try_into().map_err(|_| {
            AwsPluginError::ConfigInvalid("enrollment secret must be 32 bytes".into())
        })?);
    let account = identity::resolve(cfg, req.account_id).await?.account;
    let partition = parse_kms_partition(req.delivery_key, &account, req.region)?;
    let context = build_seal_encryption_context(
        partition,
        req.region,
        &account,
        req.host_id,
        req.nonce,
        req.controller,
        req.node_endpoint,
    );
    let out = KmsClient::new(cfg)
        .encrypt()
        .key_id(req.delivery_key)
        .set_encryption_context(Some(context))
        .plaintext(Blob::new(secret.as_slice()))
        .send()
        .await
        .map_err(AwsPluginError::sdk)?;
    if out.key_id() != Some(req.delivery_key) {
        return Err(AwsPluginError::MissingField(
            "matching kms key_id in encrypt response",
        ));
    }
    let ciphertext = out
        .ciphertext_blob()
        .ok_or(AwsPluginError::MissingField("ciphertext_blob"))?;
    Ok(B64.encode(ciphertext.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_kms_key_arn_partition_and_context() {
        let key = "arn:aws:kms:eu-west-1:123456789012:key/1234abcd-12ab-34cd-56ef-1234567890ab";
        let part = parse_kms_partition(key, "123456789012", "eu-west-1").unwrap();
        assert_eq!(part, "aws");
        assert!(parse_kms_partition(key, "999999999999", "eu-west-1").is_err());
        assert!(parse_kms_partition(key, "123456789012", "us-east-1").is_err());
        assert!(parse_kms_partition(
            "arn:aws-bad:kms:eu-west-1:123456789012:key/abc",
            "123456789012",
            "eu-west-1"
        )
        .is_err());

        let ctx = build_seal_encryption_context(
            part,
            "eu-west-1",
            "123456789012",
            "i-0123456789abcdef0",
            &"a".repeat(64),
            &"b".repeat(64),
            &"c".repeat(64),
        );
        assert_eq!(
            ctx.get("purpose").map(String::as_str),
            Some("kleya/enroll/1")
        );
        assert_eq!(
            ctx.get("instance").map(String::as_str),
            Some("arn:aws:ec2:eu-west-1:123456789012:instance/i-0123456789abcdef0")
        );
    }
}

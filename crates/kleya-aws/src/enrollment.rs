//! AWS enrollment. Only a box's `IMDSv2` credentials may open its envelope.
use aws_config::{imds, SdkConfig};
use aws_sdk_kms::{primitives::Blob, Client};
use kleya_core::{
    remote::{Delivery, EnrollmentProvider},
    Error, Result,
};
use std::collections::HashMap;
use zeroize::Zeroizing;

fn unavailable() -> Error {
    Error::adapter(
        "aws-enrollment",
        std::io::Error::other("unable to verify AWS enrollment prerequisites or deliver proof. For manual launches use --enrollment fingerprint"),
    )
}
fn config_error() -> Error {
    Error::ConfigInvalid{reason:"secret enrollment requires KLEYA_AWS_ENROLLMENT_KEY_ARN and KLEYA_AWS_ENROLLMENT_PROFILE_ARN in the selected account. Alternatively use --enrollment fingerprint".into()}
}
pub async fn account(cfg: &SdkConfig) -> Result<String> {
    let id = aws_sdk_sts::Client::new(cfg)
        .get_caller_identity()
        .send()
        .await
        .map_err(|_| unavailable())?
        .account
        .ok_or_else(unavailable)?;
    if id.len() != 12 || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err(unavailable());
    }
    Ok(id)
}

pub async fn preflight(cfg: &SdkConfig, account: &str, region: &str) -> Result<String> {
    let key = std::env::var("KLEYA_AWS_ENROLLMENT_KEY_ARN").map_err(|_| config_error())?;
    let profile = std::env::var("KLEYA_AWS_ENROLLMENT_PROFILE_ARN").map_err(|_| config_error())?;
    let partition = partition(&key, account, region)?;
    if !profile.starts_with(&format!("arn:{partition}:iam::{account}:instance-profile/")) {
        return Err(config_error());
    }
    let name = profile
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .ok_or_else(config_error)?;
    let out = aws_sdk_iam::Client::new(cfg)
        .get_instance_profile()
        .instance_profile_name(name)
        .send()
        .await
        .map_err(|_| unavailable())?;
    let details = out.instance_profile().ok_or_else(unavailable)?;
    if details.arn() != profile || details.roles().len() != 1 {
        return Err(config_error());
    }
    let out = Client::new(cfg)
        .describe_key()
        .key_id(&key)
        .send()
        .await
        .map_err(|_| unavailable())?;
    let metadata = out.key_metadata().ok_or_else(unavailable)?;
    if metadata.arn() != Some(key.as_str())
        || !metadata.enabled()
        || metadata.key_spec().map(aws_sdk_kms::types::KeySpec::as_str) != Some("SYMMETRIC_DEFAULT")
        || metadata
            .key_usage()
            .map(aws_sdk_kms::types::KeyUsageType::as_str)
            != Some("ENCRYPT_DECRYPT")
    {
        return Err(config_error());
    }
    Ok(key)
}

fn partition<'a>(key: &'a str, account: &str, region: &str) -> Result<&'a str> {
    let part = key
        .split(':')
        .nth(1)
        .filter(|v| matches!(*v, "aws" | "aws-cn" | "aws-us-gov"))
        .ok_or_else(config_error)?;
    let suffix = key
        .strip_prefix(&format!("arn:{part}:kms:{region}:{account}:key/"))
        .ok_or_else(config_error)?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(config_error());
    }
    Ok(part)
}

/// EC2 instance identity document fields available without an instance profile.
pub struct WorkloadIdentity {
    pub instance: String,
    pub region: String,
    pub account: String,
}

impl WorkloadIdentity {
    fn parse(document: &str) -> Result<Self> {
        let info: serde_json::Value = serde_json::from_str(document).map_err(|_| unavailable())?;
        let field = |name| {
            info.get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(unavailable)
        };
        let account = field("accountId")?;
        if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
            return Err(unavailable());
        }
        Ok(Self {
            instance: kleya_core::model::instance::InstanceId::new(field("instanceId")?)?
                .to_string(),
            region: kleya_core::model::region::Region::new(field("region")?)?.to_string(),
            account: account.into(),
        })
    }

    pub async fn load() -> Result<Self> {
        let document = imds::Client::builder()
            .build()
            .get("/latest/dynamic/instance-identity/document")
            .await
            .map_err(|_| unavailable())?;
        Self::parse(document.as_ref())
    }
}

/// Resolve workload metadata only when the controller actually sends a challenge.
/// A manual enrollment or a repeated commit must work without a delivery client.
pub struct WorkloadDelivery<'a>(pub &'a str);

#[async_trait::async_trait]
impl EnrollmentProvider for WorkloadDelivery<'_> {
    async fn seal(&self, _: &Delivery<'_>, _: &[u8; 32]) -> Result<Vec<u8>> {
        Err(unavailable())
    }

    async fn open(&self, d: &Delivery<'_>, envelope: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
        KmsDelivery::workload(self.0).await?.open(d, envelope).await
    }
}

pub struct KmsDelivery {
    client: Client,
    key: String,
    arn_prefix: String,
    workload: Option<String>,
}

impl KmsDelivery {
    pub fn controller(cfg: &SdkConfig, key: &str, account: &str, region: &str) -> Result<Self> {
        let part = partition(key, account, region)?;
        Ok(Self {
            client: Client::new(cfg),
            key: key.into(),
            arn_prefix: format!("arn:{part}:ec2:{region}:{account}:instance/"),
            workload: None,
        })
    }
    pub async fn workload(key: &str) -> Result<Self> {
        let client = imds::Client::builder().build();
        let identity = WorkloadIdentity::load().await?;
        let credentials = imds::credentials::ImdsCredentialsProvider::builder()
            .imds_client(client)
            .build();
        let cfg = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_types::region::Region::new(identity.region.clone()))
            .credentials_provider(credentials)
            .load()
            .await;
        let mut adapter = Self::controller(&cfg, key, &identity.account, &identity.region)?;
        adapter.workload = Some(identity.instance);
        Ok(adapter)
    }
    fn context(&self, d: &Delivery<'_>) -> HashMap<String, String> {
        HashMap::from([
            ("purpose".into(), "kleya/enroll/1".into()),
            (
                "instance".into(),
                format!("{}{}", self.arn_prefix, d.instance),
            ),
            ("nonce".into(), d.nonce.into()),
            ("controller".into(), d.controller.into()),
            ("service".into(), d.service.into()),
        ])
    }
}

#[async_trait::async_trait]
impl EnrollmentProvider for KmsDelivery {
    async fn seal(&self, d: &Delivery<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
        if self.workload.is_some() {
            return Err(unavailable());
        }
        let out = self
            .client
            .encrypt()
            .key_id(&self.key)
            .set_encryption_context(Some(self.context(d)))
            .plaintext(Blob::new(secret.as_slice()))
            .send()
            .await
            .map_err(|_| unavailable())?;
        if out.key_id() != Some(self.key.as_str()) {
            return Err(unavailable());
        }
        Ok(out.ciphertext_blob.ok_or_else(unavailable)?.into_inner())
    }
    async fn open(&self, d: &Delivery<'_>, envelope: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
        if self.workload.as_deref() != Some(d.instance) {
            return Err(unavailable());
        }
        let out = self
            .client
            .decrypt()
            .key_id(&self.key)
            .set_encryption_context(Some(self.context(d)))
            .ciphertext_blob(Blob::new(envelope))
            .send()
            .await
            .map_err(|_| unavailable())?;
        let plain = Zeroizing::new(out.plaintext.ok_or_else(unavailable)?.into_inner());
        if out.key_id.as_deref() != Some(self.key.as_str()) {
            return Err(unavailable());
        }
        Ok(Zeroizing::new(
            plain.as_slice().try_into().map_err(|_| unavailable())?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_requires_complete_identity() -> Result<()> {
        let id = WorkloadIdentity::parse(
            r#"{"instanceId":"i-01234567","region":"eu-west-1","accountId":"012345678901"}"#,
        )?;
        assert_eq!(id.account, "012345678901");
        assert_eq!(id.region, "eu-west-1");
        assert_eq!(id.instance, "i-01234567");
        for bad in [
            r#"{"instanceId":"i-01234567","region":"eu-west-1"}"#,
            r#"{"instanceId":"i-01234567","region":"eu-west-1","accountId":"workload"}"#,
            r#"{"instanceId":"i-01234567","region":"local","accountId":"012345678901"}"#,
        ] {
            assert!(WorkloadIdentity::parse(bad).is_err());
        }
        Ok(())
    }
}

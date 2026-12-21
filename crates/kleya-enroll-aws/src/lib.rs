//! Standalone `enroll-provider/v1` AWS workload enrollment helper (`kleya-enroll-aws`).
//!
//! Links ONLY `aws-config` (`IMDSv2`) and `aws-sdk-kms` (`Decrypt`) — zero EC2, SSM,
//! IAM, or STS SDKs. Reconstructs the target instance ARN exclusively from local
//! `IMDSv2` metadata, verifies `WorkloadIdentity.instance == host_id` and
//! `response.key_id == delivery_key`, and zeroes plaintext buffers before exiting.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

use async_trait::async_trait;
use aws_config::imds;
use aws_sdk_kms::{primitives::Blob, Client as KmsClient};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    limits::ENROLL_HELPER_OUTPUT_BYTES_MAX,
    model::{instance::InstanceId, region::Region},
    Blake3Digest, Error, IrohEndpointId, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use zeroize::{Zeroize, Zeroizing};

/// Canonical protocol string for `enroll-provider/v1`.
pub const ENROLL_PROVIDER_PROTOCOL_V1: &str = "enroll-provider/v1";

/// Maximum stdin request size in bytes (`64 KiB`).
pub const REQUEST_BYTES_MAX: usize = ENROLL_HELPER_OUTPUT_BYTES_MAX;

const _: () = assert!(REQUEST_BYTES_MAX == 65_536);

fn unavailable(msg: &str) -> Error {
    Error::adapter("aws-enroll-helper", std::io::Error::other(msg))
}

/// One-shot stdin JSON-RPC request (`enroll-provider/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollOpenRequest {
    /// Must equal [`ENROLL_PROVIDER_PROTOCOL_V1`].
    pub protocol: String,
    /// Expected AWS KMS key ARN (`arn:<partition>:kms:<region>:<account>:key/<id>`).
    pub delivery_key: String,
    /// Expected EC2 instance ID verified against `IMDSv2` metadata.
    pub host_id: String,
    /// Public 32-byte launch correlation nonce.
    pub nonce: Blake3Digest,
    /// Controller endpoint identifier bound in encryption context.
    pub controller: IrohEndpointId,
    /// Node endpoint identifier bound in encryption context.
    pub node_endpoint: IrohEndpointId,
    /// Standard base64-encoded KMS ciphertext envelope.
    pub envelope_b64: String,
}

/// One-shot stdout JSON-RPC response (`enroll-provider/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum EnrollOpenResponse {
    /// Decrypted 32-byte enrollment secret encoded as 44-character standard base64.
    Secret {
        /// Base64 encoding of the 32-byte secret (zeroized on drop).
        secret_b64: String,
    },
    /// Sanitized error reply.
    Error {
        /// Failure reason free of secret material.
        reason: String,
    },
}

impl Drop for EnrollOpenResponse {
    fn drop(&mut self) {
        if let Self::Secret { secret_b64 } = self {
            secret_b64.zeroize();
        }
    }
}

/// EC2 instance identity document fields obtained exclusively from local `IMDSv2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadIdentity {
    /// EC2 instance identifier (`i-...`).
    pub instance: String,
    /// AWS region (e.g. `eu-west-1`).
    pub region: String,
    /// 12-digit AWS account ID.
    pub account: String,
}

impl WorkloadIdentity {
    /// Parse and validate an `IMDSv2` `/latest/dynamic/instance-identity/document` JSON payload.
    pub fn parse(document: &str) -> Result<Self> {
        let info: serde_json::Value =
            serde_json::from_str(document).map_err(|_| unavailable("invalid IMDSv2 document"))?;
        let field = |name: &str| {
            info.get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| unavailable("missing required IMDSv2 identity field"))
        };
        let account = field("accountId")?;
        if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
            return Err(unavailable("invalid IMDSv2 accountId"));
        }
        let instance = InstanceId::new(field("instanceId")?)?.to_string();
        let region = Region::new(field("region")?)?.to_string();
        assert_eq!(account.len(), 12);
        Ok(Self {
            instance,
            region,
            account: account.to_owned(),
        })
    }

    /// Load workload metadata from local `IMDSv2`.
    pub async fn load_imds() -> Result<Self> {
        let document = imds::Client::builder()
            .build()
            .get("/latest/dynamic/instance-identity/document")
            .await
            .map_err(|_| unavailable("unable to read IMDSv2 instance identity document"))?;
        Self::parse(document.as_ref())
    }
}

/// Validate `delivery_key` as a KMS key ARN matching `(account, region)` and return its partition.
pub fn parse_kms_partition<'a>(key_arn: &'a str, account: &str, region: &str) -> Result<&'a str> {
    let part = key_arn
        .split(':')
        .nth(1)
        .filter(|v| matches!(*v, "aws" | "aws-cn" | "aws-us-gov"))
        .ok_or_else(|| unavailable("invalid AWS KMS key partition"))?;
    let expected_prefix = format!("arn:{part}:kms:{region}:{account}:key/");
    let suffix = key_arn
        .strip_prefix(&expected_prefix)
        .ok_or_else(|| unavailable("KMS delivery_key does not match workload account or region"))?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(unavailable("invalid AWS KMS key identifier suffix"));
    }
    Ok(part)
}

/// Build the canonical AWS KMS encryption context binding workload ARN, nonce, and both endpoints.
#[must_use]
pub fn build_encryption_context(
    partition: &str,
    identity: &WorkloadIdentity,
    request: &EnrollOpenRequest,
) -> HashMap<String, String> {
    HashMap::from([
        ("purpose".into(), "kleya/enroll/1".into()),
        (
            "instance".into(),
            format!(
                "arn:{partition}:ec2:{}:{}:instance/{}",
                identity.region, identity.account, identity.instance
            ),
        ),
        ("nonce".into(), request.nonce.as_str().to_owned()),
        ("controller".into(), request.controller.as_str().to_owned()),
        ("service".into(), request.node_endpoint.as_str().to_owned()),
    ])
}

/// Output of a KMS Decrypt call before length and key verification.
pub struct DecryptedEnvelope {
    /// Key ARN reported by KMS in the Decrypt response.
    pub key_id: Option<String>,
    /// Decrypted plaintext bytes wrapped in [`Zeroizing`].
    pub plaintext: Zeroizing<Vec<u8>>,
}

/// Workload identity and KMS Decrypt backend (real AWS IMDSv2+KMS in production, mock in tests).
#[async_trait]
pub trait AwsWorkloadBackend: Send + Sync {
    /// Load local EC2 workload identity via `IMDSv2`.
    async fn workload_identity(&self) -> Result<WorkloadIdentity>;

    /// Invoke AWS KMS `Decrypt` using `IMDSv2` credentials ONLY.
    async fn kms_decrypt(
        &self,
        region: &str,
        key_id: &str,
        encryption_context: HashMap<String, String>,
        ciphertext: Vec<u8>,
    ) -> Result<DecryptedEnvelope>;
}

/// Production AWS backend using exclusively `IMDSv2` metadata + `IMDSv2` credentials + `aws-sdk-kms` Decrypt.
pub struct LiveAwsWorkloadBackend;

#[async_trait]
impl AwsWorkloadBackend for LiveAwsWorkloadBackend {
    async fn workload_identity(&self) -> Result<WorkloadIdentity> {
        WorkloadIdentity::load_imds().await
    }

    async fn kms_decrypt(
        &self,
        region: &str,
        key_id: &str,
        encryption_context: HashMap<String, String>,
        ciphertext: Vec<u8>,
    ) -> Result<DecryptedEnvelope> {
        let imds_client = imds::Client::builder().build();
        let credentials = imds::credentials::ImdsCredentialsProvider::builder()
            .imds_client(imds_client)
            .build();
        let kms_cfg = aws_sdk_kms::Config::builder()
            .behavior_version(aws_sdk_kms::config::BehaviorVersion::latest())
            .region(aws_types::region::Region::new(region.to_owned()))
            .credentials_provider(credentials)
            .build();
        let out = KmsClient::from_conf(kms_cfg)
            .decrypt()
            .key_id(key_id)
            .set_encryption_context(Some(encryption_context))
            .ciphertext_blob(Blob::new(ciphertext))
            .send()
            .await
            .map_err(|_| unavailable("AWS KMS decrypt failed"))?;
        let plaintext = Zeroizing::new(
            out.plaintext
                .ok_or_else(|| unavailable("AWS KMS decrypt returned no plaintext"))?
                .into_inner(),
        );
        Ok(DecryptedEnvelope {
            key_id: out.key_id,
            plaintext,
        })
    }
}

/// Validate and open an [`EnrollOpenRequest`] against `backend`, zeroizing all secret
/// buffers before returning the 32-byte secret in [`Zeroizing`].
pub async fn open_enrollment_secret(
    request: &EnrollOpenRequest,
    backend: &dyn AwsWorkloadBackend,
) -> Result<Zeroizing<[u8; 32]>> {
    if request.protocol != ENROLL_PROVIDER_PROTOCOL_V1 {
        return Err(unavailable("unsupported enroll-provider protocol"));
    }
    if request.delivery_key.is_empty()
        || request.host_id.is_empty()
        || request.envelope_b64.is_empty()
    {
        return Err(unavailable("missing required enroll-open fields"));
    }

    let identity = backend.workload_identity().await?;
    if identity.instance != request.host_id {
        return Err(unavailable(
            "enroll request host_id does not match local IMDSv2 instanceId",
        ));
    }

    let partition =
        parse_kms_partition(&request.delivery_key, &identity.account, &identity.region)?;
    let ciphertext = STANDARD
        .decode(&request.envelope_b64)
        .map_err(|_| unavailable("invalid base64 ciphertext envelope"))?;
    if ciphertext.is_empty() {
        return Err(unavailable("empty ciphertext envelope"));
    }

    let ctx = build_encryption_context(partition, &identity, request);
    let decrypted = backend
        .kms_decrypt(&identity.region, &request.delivery_key, ctx, ciphertext)
        .await?;

    if decrypted.key_id.as_deref() != Some(request.delivery_key.as_str()) {
        return Err(unavailable("KMS decrypt key_id did not match delivery_key"));
    }
    let secret: [u8; 32] = decrypted
        .plaintext
        .as_slice()
        .try_into()
        .map_err(|_| unavailable("KMS plaintext secret must be exactly 32 bytes"))?;
    assert_eq!(secret.len(), 32);
    Ok(Zeroizing::new(secret))
}

/// Process a single raw JSON line from stdin and produce a serializable [`EnrollOpenResponse`].
pub async fn handle_json_line(line: &str, backend: &dyn AwsWorkloadBackend) -> EnrollOpenResponse {
    let request: EnrollOpenRequest = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(_) => {
            return EnrollOpenResponse::Error {
                reason: "invalid enroll-provider/v1 JSON request".into(),
            };
        }
    };
    match open_enrollment_secret(&request, backend).await {
        Ok(secret) => EnrollOpenResponse::Secret {
            secret_b64: STANDARD.encode(secret.as_slice()),
        },
        Err(e) => {
            let reason: String = e
                .to_string()
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            EnrollOpenResponse::Error {
                reason: if reason.is_empty() {
                    "enrollment decryption failed".into()
                } else {
                    reason
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend {
        identity: WorkloadIdentity,
        reply_key_id: Option<String>,
        reply_plain: Vec<u8>,
    }

    #[async_trait]
    impl AwsWorkloadBackend for MockBackend {
        async fn workload_identity(&self) -> Result<WorkloadIdentity> {
            Ok(self.identity.clone())
        }

        async fn kms_decrypt(
            &self,
            region: &str,
            _key_id: &str,
            ctx: HashMap<String, String>,
            _ciphertext: Vec<u8>,
        ) -> Result<DecryptedEnvelope> {
            assert_eq!(region, self.identity.region);
            assert_eq!(
                ctx.get("purpose").map(String::as_str),
                Some("kleya/enroll/1")
            );
            assert!(ctx
                .get("instance")
                .is_some_and(|v| v.ends_with(&format!(":instance/{}", self.identity.instance))));
            Ok(DecryptedEnvelope {
                key_id: self.reply_key_id.clone(),
                plaintext: Zeroizing::new(self.reply_plain.clone()),
            })
        }
    }

    fn sample_req(host_id: &str, key_arn: &str) -> EnrollOpenRequest {
        EnrollOpenRequest {
            protocol: ENROLL_PROVIDER_PROTOCOL_V1.into(),
            delivery_key: key_arn.into(),
            host_id: host_id.into(),
            nonce: Blake3Digest::new("a".repeat(64)).unwrap(),
            controller: IrohEndpointId::new("1".repeat(64)).unwrap(),
            node_endpoint: IrohEndpointId::new("2".repeat(64)).unwrap(),
            envelope_b64: STANDARD.encode(b"kms-ciphertext"),
        }
    }

    #[test]
    fn workload_identity_parses_valid_imds_and_rejects_bad_docs() {
        let id = WorkloadIdentity::parse(
            r#"{"instanceId":"i-01234567","region":"eu-west-1","accountId":"012345678901"}"#,
        )
        .unwrap();
        assert_eq!(id.instance, "i-01234567");
        assert_eq!(id.region, "eu-west-1");
        assert_eq!(id.account, "012345678901");

        for bad in [
            r#"{"instanceId":"i-01234567","region":"eu-west-1"}"#,
            r#"{"instanceId":"bad","region":"eu-west-1","accountId":"012345678901"}"#,
            r#"{"instanceId":"i-01234567","region":"eu-west-1","accountId":"not12digits"}"#,
        ] {
            assert!(WorkloadIdentity::parse(bad).is_err());
        }
    }

    #[tokio::test]
    async fn verifies_host_id_delivery_key_and_32_byte_secret() {
        let key_arn = "arn:aws:kms:eu-west-1:012345678901:key/1234abcd-5678";
        let secret = [0x77u8; 32];
        let identity = WorkloadIdentity {
            instance: "i-01234567".into(),
            region: "eu-west-1".into(),
            account: "012345678901".into(),
        };

        // Happy path
        let good = MockBackend {
            identity: identity.clone(),
            reply_key_id: Some(key_arn.into()),
            reply_plain: secret.to_vec(),
        };
        let line = serde_json::to_string(&sample_req("i-01234567", key_arn)).unwrap();
        let resp = handle_json_line(&line, &good).await;
        assert_eq!(
            resp,
            EnrollOpenResponse::Secret {
                secret_b64: STANDARD.encode(secret),
            }
        );

        // Mismatched host_id rejected
        let bad_host = serde_json::to_string(&sample_req("i-99999999", key_arn)).unwrap();
        assert!(matches!(
            handle_json_line(&bad_host, &good).await,
            EnrollOpenResponse::Error { .. }
        ));

        // Mismatched KMS response key_id rejected
        let wrong_key = MockBackend {
            identity: identity.clone(),
            reply_key_id: Some("arn:aws:kms:eu-west-1:012345678901:key/other".into()),
            reply_plain: secret.to_vec(),
        };
        assert!(matches!(
            handle_json_line(&line, &wrong_key).await,
            EnrollOpenResponse::Error { .. }
        ));

        // Wrong plaintext length rejected
        let short_plain = MockBackend {
            identity,
            reply_key_id: Some(key_arn.into()),
            reply_plain: vec![0x77u8; 16],
        };
        assert!(matches!(
            handle_json_line(&line, &short_plain).await,
            EnrollOpenResponse::Error { .. }
        ));
    }
}

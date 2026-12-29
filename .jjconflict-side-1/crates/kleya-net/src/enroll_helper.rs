//! Out-of-process one-shot `enroll-provider/v1` helper invocation so `kleyad`
//! links zero cloud SDKs.

use crate::storage::failure;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    limits::{ENROLL_HELPER_OUTPUT_BYTES_MAX, ENROLL_HELPER_TIMEOUT_SECONDS},
    Error, PluginName, Result,
};
use kleya_ipc::{verify_trusted_executable, EnrollOpenRequest, EnrollOpenResponse};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use zeroize::Zeroizing;

/// Public context authenticated by a controller-side enrollment sealer.
pub struct SealContext<'a> {
    /// Target host identifier.
    pub host_id: &'a str,
    /// Public launch correlation nonce (64 lowercase hex).
    pub nonce: &'a str,
    /// Controller `EndpointId` (64 lowercase hex).
    pub controller: &'a str,
    /// Node `EndpointId` (64 lowercase hex).
    pub node_endpoint: &'a str,
}

/// Controller-side secret sealing port (implemented by `kleya-node-<provider>` RPC or test mocks).
#[async_trait]
pub trait ControllerSealer: Send + Sync {
    /// Seal a fresh 32-byte secret for the target workload.
    async fn seal(&self, context: &SealContext<'_>, secret: &[u8; 32]) -> Result<Vec<u8>>;
}

/// Out-of-process stdio JSON-RPC sealer invoking `<bin_dir>/kleya-node-<provider>` (`enrollment-seal`).
#[derive(Debug, Clone)]
pub struct ProcessControllerSealer {
    bin_dir: PathBuf,
    provider: PluginName,
    delivery_key: String,
    provider_config: serde_json::Value,
    timeout: Duration,
}

impl ProcessControllerSealer {
    /// Construct a trusted sealer looking up `kleya-node-<provider>` inside `bin_dir`.
    #[must_use]
    pub fn new(
        bin_dir: PathBuf,
        provider: PluginName,
        delivery_key: String,
        provider_config: serde_json::Value,
    ) -> Self {
        Self {
            bin_dir,
            provider,
            delivery_key,
            provider_config,
            timeout: Duration::from_secs(ENROLL_HELPER_TIMEOUT_SECONDS),
        }
    }

    fn binary_name(&self) -> String {
        format!("kleya-node-{}", self.provider.as_str())
    }
}

#[async_trait]
impl ControllerSealer for ProcessControllerSealer {
    async fn seal(&self, context: &SealContext<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
        let exe = verify_trusted_executable(&self.bin_dir, &self.binary_name())?;
        let secret_b64 = Zeroizing::new(STANDARD.encode(secret));
        let req = serde_json::json!({
            "kind": "enrollment-seal",
            "id": 1u64,
            "protocol": "node-provider/v1",
            "delivery_key": self.delivery_key,
            "host_id": context.host_id,
            "nonce": context.nonce,
            "controller": context.controller,
            "node_endpoint": context.node_endpoint,
            "secret_b64": secret_b64.as_str(),
            "provider_config": self.provider_config,
        });
        let mut payload = Zeroizing::new(
            serde_json::to_vec(&req).map_err(|_| failure("cannot encode enrollment-seal"))?,
        );
        payload.push(b'\n');

        let mut child = Command::new(&exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| failure("provider sealer missing stdin"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| failure("provider sealer missing stdout"))?;

        let exchange = async {
            stdin.write_all(&payload).await?;
            let _ = stdin.shutdown().await;
            drop(stdin);
            let mut out = Vec::new();
            let mut limited = (&mut stdout).take((ENROLL_HELPER_OUTPUT_BYTES_MAX + 1) as u64);
            limited.read_to_end(&mut out).await?;
            let _ = child.wait().await;
            if out.len() > ENROLL_HELPER_OUTPUT_BYTES_MAX {
                return Err(failure("provider sealer output exceeded 64 KiB cap"));
            }
            let text = std::str::from_utf8(&out)
                .map_err(|_| failure("provider sealer emitted non-UTF-8 output"))?;
            let line = text
                .lines()
                .next()
                .ok_or_else(|| failure("provider sealer produced empty output"))?;
            let parsed: serde_json::Value = serde_json::from_str(line)
                .map_err(|_| failure("invalid JSON from provider sealer"))?;
            match parsed.get("kind").and_then(serde_json::Value::as_str) {
                Some("sealed") => {
                    let env_b64 = parsed
                        .get("envelope_b64")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| failure("missing envelope_b64 in sealed reply"))?;
                    STANDARD
                        .decode(env_b64)
                        .map_err(|_| failure("invalid base64 in sealed reply"))
                }
                Some("error") => {
                    let msg = parsed
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("enrollment-seal failed");
                    Err(Error::PluginFailed {
                        plugin: self.provider.as_str().to_owned(),
                        code: "enrollment-seal".into(),
                        message: msg.to_owned(),
                    })
                }
                _ => Err(failure("unexpected response to enrollment-seal")),
            }
        };

        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| failure("provider sealer timed out"))?
    }
}

/// Node-side workload secret opener port (implemented by [`ProcessEnrollOpener`] or test mocks).
#[async_trait]
pub trait EnrollOpener: Send + Sync {
    /// Open a sealed enrollment envelope and return the 32-byte secret in `Zeroizing` memory.
    async fn open(&self, request: &EnrollOpenRequest) -> Result<Zeroizing<[u8; 32]>>;
}

/// One-shot stdio JSON-RPC opener spawning `<bin_dir>/kleya-enroll-<provider>` once per boot.
#[derive(Debug, Clone)]
pub struct ProcessEnrollOpener {
    bin_dir: PathBuf,
    provider: PluginName,
    timeout: Duration,
}

impl ProcessEnrollOpener {
    /// Construct a trusted opener looking up `kleya-enroll-<provider>` inside `bin_dir`.
    #[must_use]
    pub fn new(bin_dir: PathBuf, provider: PluginName) -> Self {
        Self {
            bin_dir,
            provider,
            timeout: Duration::from_secs(ENROLL_HELPER_TIMEOUT_SECONDS),
        }
    }

    /// Override the helper execution timeout (useful in tests).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Expected helper binary name (`kleya-enroll-<provider>`).
    #[must_use]
    pub fn binary_name(&self) -> String {
        format!("kleya-enroll-{}", self.provider.as_str())
    }

    /// Borrow the configured trusted binary directory.
    #[must_use]
    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }
}

#[async_trait]
impl EnrollOpener for ProcessEnrollOpener {
    async fn open(&self, request: &EnrollOpenRequest) -> Result<Zeroizing<[u8; 32]>> {
        request.validate()?;
        let exe = verify_trusted_executable(&self.bin_dir, &self.binary_name())?;
        let mut payload = serde_json::to_vec(request)
            .map_err(|_| failure("cannot encode enroll-open request"))?;
        payload.push(b'\n');

        let mut child = Command::new(&exe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| failure("enroll helper missing stdin pipe"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| failure("enroll helper missing stdout pipe"))?;

        let exchange = async {
            let write_fut = async move {
                let res = stdin.write_all(&payload).await;
                let _ = stdin.shutdown().await;
                res
            };
            let read_fut = async {
                let mut out = Zeroizing::new(Vec::new());
                let mut limited = (&mut stdout).take((ENROLL_HELPER_OUTPUT_BYTES_MAX + 1) as u64);
                let res = limited.read_to_end(&mut out).await;
                (out, res)
            };
            let (write_res, (out, read_res)) = tokio::join!(write_fut, read_fut);
            read_res?;
            let status = child.wait().await?;
            if let Err(e) = write_res {
                if e.kind() != std::io::ErrorKind::BrokenPipe || out.is_empty() {
                    return Err(e.into());
                }
            }
            if out.len() > ENROLL_HELPER_OUTPUT_BYTES_MAX {
                return Err(failure("enroll helper output exceeded 64 KiB cap"));
            }
            if !status.success() {
                return Err(failure("enroll helper exited with non-zero status"));
            }
            let text = std::str::from_utf8(&out)
                .map_err(|_| failure("enroll helper output is not valid UTF-8"))?;
            let line = text
                .lines()
                .next()
                .ok_or_else(|| failure("enroll helper produced empty output"))?;
            let response: EnrollOpenResponse =
                serde_json::from_str(line).map_err(|_| failure("invalid enroll helper JSON"))?;
            response.validate()?;
            match &response {
                EnrollOpenResponse::Secret { secret_b64 } => {
                    let raw = Zeroizing::new(
                        STANDARD
                            .decode(secret_b64.as_str())
                            .map_err(|_| failure("invalid base64 in enroll helper reply"))?,
                    );
                    let arr: [u8; 32] = raw
                        .as_slice()
                        .try_into()
                        .map_err(|_| failure("enroll helper secret must be 32 bytes"))?;
                    Ok(Zeroizing::new(arr))
                }
                EnrollOpenResponse::Error { reason } => Err(Error::PluginFailed {
                    plugin: self.provider.as_str().to_owned(),
                    code: "enroll-open".into(),
                    message: reason.clone(),
                }),
            }
        };

        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| failure("enroll helper timed out"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{Blake3Digest, IrohEndpointId};
    use kleya_ipc::ENROLL_PROVIDER_PROTOCOL_V1;
    use std::os::unix::fs::PermissionsExt;

    fn sample_request() -> EnrollOpenRequest {
        EnrollOpenRequest {
            protocol: ENROLL_PROVIDER_PROTOCOL_V1.into(),
            delivery_key: "arn:aws:kms:eu-west-1:012345678901:key/test".into(),
            host_id: "i-01234567".into(),
            nonce: Blake3Digest::new("a".repeat(64)).unwrap(),
            controller: IrohEndpointId::new("1".repeat(64)).unwrap(),
            node_endpoint: IrohEndpointId::new("2".repeat(64)).unwrap(),
            envelope_b64: STANDARD.encode(b"sealed-bytes"),
        }
    }

    #[tokio::test]
    async fn process_enroll_opener_roundtrips_mock_helper() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;

        let secret = [0x5Au8; 32];
        let secret_b64 = STANDARD.encode(secret);
        let helper = bin.join("kleya-enroll-mock");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nread line\nprintf '{{\"kind\":\"secret\",\"secret_b64\":\"{secret_b64}\"}}\\n'\n"
            ),
        )?;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))?;

        let opener = ProcessEnrollOpener::new(bin.clone(), PluginName::new("mock")?);
        let recovered = opener.open(&sample_request()).await?;
        assert_eq!(*recovered, secret);

        // Structured error reply maps to Error::PluginFailed
        std::fs::write(
            &helper,
            "#!/bin/sh\nread line\nprintf '{\"kind\":\"error\",\"reason\":\"kms denied\"}\\n'\n",
        )?;
        let err = opener.open(&sample_request()).await.unwrap_err();
        assert!(matches!(err, Error::PluginFailed { .. }));
        Ok(())
    }
}

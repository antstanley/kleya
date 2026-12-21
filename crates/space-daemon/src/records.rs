//! Sealed S3 control-record I/O, signed-commit object parsing, and the three-step
//! commit verification chain shared by the daemon and the one-shot worker.

use crate::limits::{COMMIT_OBJECT_BYTES_MAX, GIT_TIMEOUT};
use serde::{de::DeserializeOwned, Serialize};
use space_core::{
    crypto::{open_envelope, s3_keys, seal_envelope, verify_commit_chain, SpaceDomainKeys},
    model::{
        worker::validate_rev, AuthorIdentity, Blake3Digest, CommitAttestation, CommitSigningCert,
        HybridSigningPublicKey, SealedEnvelope, SpaceId,
    },
    ports::{ObjectStore, PutCondition},
    Result, SpaceError,
};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

pub use space_core::leases::{GIT_LOCK_AAD, LEASE_AAD, QUARANTINE_AAD};

/// AEAD associated data for `manifest.sealed`.
pub const MANIFEST_AAD: &[u8] = b"kleya-space-manifest-v1";
/// AEAD associated data for `roots/{union_cas,coord}.sealed`.
pub const SLICE_ROOT_AAD: &[u8] = b"kleya-space-slice-root-v1";
/// AEAD associated data for `commits/certs/<cert_mac>.sealed`.
pub const COMMIT_CERT_AAD: &[u8] = b"kleya-space-commit-cert-v1";
/// AEAD associated data for `commits/sigs/<payload_mac>.sealed`.
pub const COMMIT_SIG_AAD: &[u8] = b"kleya-space-commit-sig-v1";
/// AEAD associated data for `peers/<endpoint_mac>.sealed`.
pub const PEER_PRESENCE_AAD: &[u8] = b"kleya-space-peer-presence-v1";

/// Seal `value` into a fresh-salt [`SealedEnvelope`] JSON object and store it at `key`.
pub async fn put_sealed<T: Serialize + Sync>(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    key: &str,
    aad: &[u8],
    value: &T,
    condition: PutCondition,
) -> Result<String> {
    let env = seal_envelope(keys, aad, value)?;
    let body = serde_json::to_vec(&env).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode SealedEnvelope: {e}"),
    })?;
    store.put(key, body, condition).await
}

/// Fetch and open a [`SealedEnvelope`] JSON object, returning `Ok(None)` when absent.
pub async fn get_sealed<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    key: &str,
    aad: &[u8],
) -> Result<Option<T>> {
    let Some(obj) = store.get(key).await? else {
        return Ok(None);
    };
    let env: SealedEnvelope =
        serde_json::from_slice(&obj.bytes).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to decode SealedEnvelope at '{key}': {e}"),
        })?;
    open_envelope(keys, aad, &env).map(Some)
}

/// Split a raw Git commit object into `(unsigned payload P, SSHSIG armor)`.
///
/// Removes the `gpgsig` header and its space-prefixed continuation lines exactly as Git
/// and Jujutsu do before verifying, leaving every other byte untouched.
pub fn split_signed_commit(raw: &[u8]) -> Result<(Vec<u8>, String)> {
    let header_end = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .map_or(raw.len(), |p| p + 1);
    let (headers, rest) = raw.split_at(header_end);
    let mut payload = Vec::with_capacity(raw.len());
    let mut sig_lines: Vec<&[u8]> = Vec::new();
    let mut in_sig = false;
    let mut found = false;
    for line in headers.split_inclusive(|b| *b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(value) = body
            .strip_prefix(b"gpgsig ")
            .or_else(|| body.strip_prefix(b"gpgsig-sha256 "))
        {
            if found {
                return Err(SpaceError::Validation {
                    reason: "commit carries more than one gpgsig header".into(),
                });
            }
            found = true;
            in_sig = true;
            sig_lines.push(value);
            continue;
        }
        if in_sig {
            if let Some(cont) = body.strip_prefix(b" ") {
                sig_lines.push(cont);
                continue;
            }
            in_sig = false;
        }
        payload.extend_from_slice(line);
    }
    if !found {
        return Err(SpaceError::NotFound {
            key: "gpgsig header".into(),
        });
    }
    payload.extend_from_slice(rest);
    let mut sig = sig_lines.join(&b'\n');
    sig.push(b'\n');
    let sig = String::from_utf8(sig).map_err(|_| SpaceError::Validation {
        reason: "gpgsig header is not UTF-8".into(),
    })?;
    Ok((payload, sig))
}

/// Read a raw commit object via `git -C <repo> cat-file commit <rev>` with a bounded stream cap.
pub async fn read_commit_object(repo: &Path, rev: &str) -> Result<Vec<u8>> {
    validate_rev(rev)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.fsmonitor=false",
            "cat-file",
            "commit",
            "--end-of-options",
            rev,
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(GIT_TIMEOUT, async {
        let mut child = cmd.spawn()?;
        let mut stdout_buf = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let limit = u64::try_from(COMMIT_OBJECT_BYTES_MAX + 1).unwrap_or(u64::MAX);
            stdout.take(limit).read_to_end(&mut stdout_buf).await?;
        }
        let status = child.wait().await?;
        if stdout_buf.len() > COMMIT_OBJECT_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "commit object",
                bytes: stdout_buf.len(),
                max: COMMIT_OBJECT_BYTES_MAX,
            });
        }
        if !status.success() {
            return Err(SpaceError::NotFound {
                key: format!("commit {rev}"),
            });
        }
        Ok(stdout_buf)
    })
    .await
    .map_err(|_| {
        SpaceError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "git cat-file timed out",
        ))
    })?
}

/// Source of published commit attestations and certificates.
#[async_trait::async_trait]
pub trait CommitRecords: Send + Sync {
    /// Look up the attestation for an unsigned payload digest.
    async fn attestation(&self, payload_blake3: &Blake3Digest)
        -> Result<Option<CommitAttestation>>;
    /// Look up a commit-signing certificate by `cert_id`.
    async fn cert(&self, cert_id: &Blake3Digest) -> Result<Option<CommitSigningCert>>;
}

/// [`CommitRecords`] backed by sealed `commits/{certs,sigs}/*.sealed` objects.
pub struct S3CommitRecords<'a> {
    /// Object store adapter.
    pub store: &'a dyn ObjectStore,
    /// Derived domain subkeys.
    pub keys: &'a SpaceDomainKeys,
}

#[async_trait::async_trait]
impl CommitRecords for S3CommitRecords<'_> {
    async fn attestation(
        &self,
        payload_blake3: &Blake3Digest,
    ) -> Result<Option<CommitAttestation>> {
        let key = s3_keys::commit_sig(self.keys, payload_blake3);
        get_sealed(self.store, self.keys, &key, COMMIT_SIG_AAD).await
    }

    async fn cert(&self, cert_id: &Blake3Digest) -> Result<Option<CommitSigningCert>> {
        let key = s3_keys::commit_cert(self.keys, cert_id);
        get_sealed(self.store, self.keys, &key, COMMIT_CERT_AAD).await
    }
}

/// Verify a signed commit object end to end: `CommitSigningCert` chain to the `SpaceId`,
/// `CommitAttestation` under the commit key, and the embedded `SSHSIG` over payload `P`.
pub async fn verify_commit_object(
    raw: &[u8],
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    records: &dyn CommitRecords,
) -> Result<(Blake3Digest, AuthorIdentity)> {
    let (payload, sshsig) = split_signed_commit(raw)?;
    let payload_blake3 = Blake3Digest::hash(&payload);
    let att = records
        .attestation(&payload_blake3)
        .await?
        .ok_or_else(|| SpaceError::NotFound {
            key: format!("commit attestation {payload_blake3}"),
        })?;
    let cert = records
        .cert(&att.cert_id)
        .await?
        .ok_or_else(|| SpaceError::NotFound {
            key: format!("commit signing cert {}", att.cert_id),
        })?;
    // Git strips the trailing newline of the signature buffer on some versions.
    let trimmed = sshsig.trim_end_matches('\n').to_owned();
    let candidates = [sshsig.clone(), trimmed];
    let mut last_err = None;
    for armor in &candidates {
        match verify_commit_chain(space_id, root_public_key, &cert, &att, &payload, armor) {
            Ok(()) => return Ok((cert.cert_id, cert.author.clone())),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| SpaceError::SignatureInvalid {
        reason: "commit verification failed".into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_signed_commit_restores_payload_and_signature() {
        let payload = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nmessage\n\nbody\n";
        let sig = "-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----\n";
        let mut signed = Vec::new();
        let (head, tail) =
            payload.split_at(payload.windows(2).position(|w| w == b"\n\n").unwrap() + 1);
        signed.extend_from_slice(head);
        signed.extend_from_slice(b"gpgsig ");
        let lines: Vec<&str> = sig.trim_end().split('\n').collect();
        signed.extend_from_slice(lines[0].as_bytes());
        signed.push(b'\n');
        for l in &lines[1..] {
            signed.push(b' ');
            signed.extend_from_slice(l.as_bytes());
            signed.push(b'\n');
        }
        signed.extend_from_slice(tail);

        let (p, s) = split_signed_commit(&signed).unwrap();
        assert_eq!(p, payload);
        assert_eq!(s, sig);
        assert!(split_signed_commit(payload).is_err());
    }
}

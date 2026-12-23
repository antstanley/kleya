//! Unattended per-(workspace, epoch) commit signing (`SSHSIG` + `CommitAttestation`)
//! and deterministic virtual `repo/.git/kleya-space/allowed_signers` rendering.

use crate::{
    access::Revocations,
    crypto::{
        hybrid::HybridSigningKeyPair,
        records::{sign_commit_attestation, verify_commit_attestation, verify_commit_signing_cert},
    },
    error::{Result, SpaceError},
    model::{
        Blake3Digest, CommitAttestation, CommitSigningCert, CommitVcs, HybridSigningPublicKey,
        SpaceId,
    },
    record_time::RecordTime,
};
use ssh_key::{
    private::{Ed25519Keypair, KeypairData},
    public::{Ed25519PublicKey, KeyData},
    HashAlg, LineEnding, PrivateKey, PublicKey, SshSig,
};
use std::fmt::Write as _;

/// OpenSSH `SSHSIG` namespace used by `git` and `jj` commit signatures.
pub const SSHSIG_GIT_NAMESPACE: &str = "git";

/// Output of signing an unsigned commit payload `P`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedCommitOutput {
    /// OpenSSH `SSHSIG` PEM armor (`-----BEGIN SSH SIGNATURE-----...`).
    pub sshsig_pem: String,
    /// Detached post-quantum `mldsa65-ed25519` attestation stored under `commits/sigs/`.
    pub attestation: CommitAttestation,
}

/// Format an OpenSSH `ssh-ed25519 <base64>` public key string from a [`HybridSigningPublicKey`].
pub fn format_openssh_ed25519_pubkey(key: &HybridSigningPublicKey) -> Result<String> {
    let (_, ed_pub) = key.decode_raw()?;
    let pubkey = PublicKey::new(KeyData::Ed25519(Ed25519PublicKey(ed_pub)), "");
    let formatted = pubkey.to_openssh().map_err(|e| SpaceError::Crypto {
        reason: format!("failed to format OpenSSH Ed25519 public key: {e}"),
    })?;
    debug_assert!(formatted.starts_with("ssh-ed25519 "));
    Ok(formatted)
}

/// Format a Unix timestamp as OpenSSH `allowed_signers` UTC format `YYYYMMDDHHMMSSZ`.
fn format_allowed_signers_utc(unix_secs: u64) -> String {
    // Civil date conversion from days since 1970-01-01 (Howard Hinnant algorithm).
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(0);
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}{m:02}{d:02}{hour:02}{minute:02}{second:02}Z")
}

/// Deterministically synthesize the virtual read-only `repo/.git/kleya-space/allowed_signers`
/// file ordered by `cert_id`.
///
/// A key whose grant was revoked is valid only until then.
pub fn format_allowed_signers(certs: &[CommitSigningCert], access: &Revocations) -> Result<String> {
    let mut sorted: Vec<&CommitSigningCert> = certs.iter().collect();
    sorted.sort_by_key(|c| c.cert_id);
    let mut out = String::new();
    for cert in sorted {
        cert.author.validate()?;
        let pub_line = format_openssh_ed25519_pubkey(&cert.commit_public_key)?;
        let valid_after = format_allowed_signers_utc(cert.issued_at);
        let ended_at = cert.grant.as_ref().and_then(|g| access.ended_at(g));
        let ends_at = ended_at.map_or(cert.expires_at, |at| at.min(cert.expires_at));
        let valid_before = format_allowed_signers_utc(ends_at);
        let _ = writeln!(
            out,
            "{} namespaces=\"{}\",valid-after=\"{}\",valid-before=\"{}\" {}",
            cert.author.author_email, SSHSIG_GIT_NAMESPACE, valid_after, valid_before, pub_line
        );
    }
    Ok(out)
}

/// Sign an unsigned Git or Jujutsu commit payload `P` with the ephemeral workspace subkey,
/// producing both standard OpenSSH `SSHSIG` PEM armor (`Ed25519` half) and a detached
/// post-quantum `CommitAttestation` (`mldsa65-ed25519` over `payload_blake3` + `sshsig_blake3`).
pub fn sign_commit_sshsig_and_attest(
    commit_signer: &HybridSigningKeyPair,
    cert: &CommitSigningCert,
    vcs: CommitVcs,
    unsigned_payload: &[u8],
    commit_id: Option<String>,
    now_unix: u64,
) -> Result<SignedCommitOutput> {
    if now_unix < cert.issued_at {
        return Err(SpaceError::Unauthorized {
            reason: format!(
                "commit timestamp {now_unix} precedes CommitSigningCert.issued_at {}",
                cert.issued_at
            ),
        });
    }
    if now_unix >= cert.expires_at {
        return Err(SpaceError::GrantExpired {
            expires_at: cert.expires_at,
            now: now_unix,
        });
    }
    if commit_signer.public_key() != &cert.commit_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "commit_signer does not match CommitSigningCert.commit_public_key".into(),
        });
    }
    let ed_kp = Ed25519Keypair::from_seed(commit_signer.ed25519_seed());
    let ssh_priv =
        PrivateKey::new(KeypairData::Ed25519(ed_kp), "").map_err(|e| SpaceError::Crypto {
            reason: format!("failed to construct OpenSSH Ed25519 keypair: {e}"),
        })?;
    let sshsig = SshSig::sign(
        &ssh_priv,
        SSHSIG_GIT_NAMESPACE,
        HashAlg::Sha512,
        unsigned_payload,
    )
    .map_err(|e| SpaceError::Crypto {
        reason: format!("OpenSSH SSHSIG signing failed: {e}"),
    })?;
    let sshsig_pem = sshsig
        .to_pem(LineEnding::LF)
        .map_err(|e| SpaceError::Crypto {
            reason: format!("SSHSIG PEM encoding failed: {e}"),
        })?;
    let payload_blake3 = Blake3Digest::hash(unsigned_payload);
    let sshsig_blake3 = Blake3Digest::hash(sshsig_pem.as_bytes());
    let attestation = sign_commit_attestation(
        commit_signer,
        cert.space_id,
        cert.workspace.clone(),
        cert.epoch,
        cert.cert_id,
        vcs,
        payload_blake3,
        sshsig_blake3,
        commit_id,
        now_unix,
    )?;
    Ok(SignedCommitOutput {
        sshsig_pem,
        attestation,
    })
}

/// Perform the full 3-step commit verification required by `kleya space verify-commit`:
/// 1. Verify [`CommitSigningCert`] chain back to `space_id` (`root_public_key`).
/// 2. Verify [`CommitAttestation`]'s hybrid `mldsa65-ed25519` signature under `cert.commit_public_key`
///    and digest bindings to `unsigned_payload` and `sshsig_pem`.
/// 3. Verify the embedded OpenSSH `SSHSIG` over `unsigned_payload` under `cert.commit_public_key`'s
///    `Ed25519` half.
///
/// The certificate and the attestation are each judged at their own storage time.
pub fn verify_commit_chain(
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    (cert, cert_time): (&CommitSigningCert, &RecordTime),
    (attestation, attestation_time): (&CommitAttestation, &RecordTime),
    unsigned_payload: &[u8],
    sshsig_pem: &str,
) -> Result<()> {
    // Step 1: Verify the certificate chain back to `space_id`.
    verify_commit_signing_cert(cert, space_id, root_public_key, access, cert_time)?;

    // Step 2: Verify hybrid attestation and digest bindings.
    let expected_payload = Blake3Digest::hash(unsigned_payload);
    if attestation.payload_blake3 != expected_payload {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected_payload.to_hex(),
            actual: attestation.payload_blake3.to_hex(),
        });
    }
    let expected_sshsig = Blake3Digest::hash(sshsig_pem.as_bytes());
    if attestation.sshsig_blake3 != expected_sshsig {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected_sshsig.to_hex(),
            actual: attestation.sshsig_blake3.to_hex(),
        });
    }
    verify_commit_attestation(attestation, cert, access, attestation_time)?;

    // Step 3: Verify embedded OpenSSH SSHSIG over `unsigned_payload`.
    let parsed_sig = SshSig::from_pem(sshsig_pem).map_err(|e| SpaceError::SignatureInvalid {
        reason: format!("invalid SSHSIG PEM: {e}"),
    })?;
    let (_, ed_pub) = cert.commit_public_key.decode_raw()?;
    let ssh_pub = PublicKey::new(KeyData::Ed25519(Ed25519PublicKey(ed_pub)), "");
    ssh_pub
        .verify(SSHSIG_GIT_NAMESPACE, unsigned_payload, &parsed_sig)
        .map_err(|e| SpaceError::SignatureInvalid {
            reason: format!("SSHSIG verification failed: {e}"),
        })?;
    Ok(())
}

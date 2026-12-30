//! Sealed S3 control-record I/O, signed-commit object parsing, and the three-step
//! commit verification chain shared by the daemon and the one-shot worker.

use crate::limits::{COMMIT_OBJECT_BYTES_MAX, GIT_TIMEOUT};
use kleya_ipc::{find_program, ProgramPlace};
use serde::Serialize;
use space_core::{
    access::Revocations,
    authority::{open_record, put_record, seal_record, RecordAuthority, COMMIT_SIG_AAD},
    crypto::{s3_keys, verify_commit_chain, verify_space_manifest, SpaceDomainKeys},
    model::{
        worker::validate_rev, AuthorIdentity, Blake3Digest, CommitAttestation, CommitSigningCert,
        HybridSigningPublicKey, SpaceId, SpaceManifest,
    },
    ports::{ObjectStore, PutCondition},
    record_time::RecordTime,
    Result, SpaceError,
};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

/// AEAD associated data for `manifest.sealed`.
pub const MANIFEST_AAD: &[u8] = b"kleya-space-manifest-v1";

/// Seal `value` into a fresh-salt `SealedEnvelope` JSON object and store it at `key`, within the
/// time limit for records.
pub async fn put_sealed<T: Serialize + Sync>(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    key: &str,
    aad: &[u8],
    value: &T,
    condition: PutCondition,
) -> Result<String> {
    let body = seal_record(keys, aad, value)?;
    put_record(store, key, body, condition).await
}

/// Verified `manifest.sealed` and the `ETag` it was read at.
#[derive(Debug, Clone)]
pub struct StoredManifest {
    /// Manifest whose root signature, identity and key check were verified.
    pub manifest: SpaceManifest,
    /// `ETag` for a conditional replacement.
    pub etag: String,
}

/// Read and verify `manifest.sealed`, returning `Ok(None)` when absent.
///
/// Every reader does this before it reads any other record, because the manifest's
/// `store_copies` decide how storage times are judged.
pub async fn read_manifest(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
) -> Result<Option<StoredManifest>> {
    let Some(obj) = store.get(s3_keys::manifest()).await? else {
        return Ok(None);
    };
    let manifest = open_manifest(keys, space_id, &obj.bytes)?;
    let etag = obj.etag;
    Ok(Some(StoredManifest { manifest, etag }))
}

/// Open and verify the object that was read as `manifest.sealed`.
pub(crate) fn open_manifest(
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
    bytes: &[u8],
) -> Result<SpaceManifest> {
    let manifest: SpaceManifest = open_record(keys, s3_keys::manifest(), MANIFEST_AAD, bytes)?;
    verify_space_manifest(&manifest, space_id, keys)?;
    Ok(manifest)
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
        return Err(SpaceError::SignatureInvalid {
            reason: "the commit is not signed".into(),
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
/// The `git` is one that counts at this `place`.
pub async fn read_commit_object(place: &ProgramPlace, repo: &Path, rev: &str) -> Result<Vec<u8>> {
    validate_rev(rev)?;
    let git = space_nfs::beside_tasks(|| find_program("git", &[], place));
    let mut cmd = Command::new(git.map_err(std::io::Error::from)?);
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
        let mut child = space_nfs::beside_tasks(|| cmd.spawn())?;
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

/// Source of published commit attestations and certificates, each with the time at which it is
/// to be judged.
#[async_trait::async_trait]
pub trait CommitRecords: Send + Sync {
    /// Look up the attestation for an unsigned payload digest.
    async fn attestation(
        &self,
        payload_blake3: &Blake3Digest,
    ) -> Result<Option<(CommitAttestation, RecordTime)>>;
    /// Look up a commit-signing certificate by `cert_id`.
    async fn cert(&self, cert_id: &Blake3Digest)
        -> Result<Option<(CommitSigningCert, RecordTime)>>;
}

/// [`CommitRecords`] backed by sealed `commits/{certs,sigs}/*.sealed` objects.
pub struct S3CommitRecords<'a> {
    /// Object store adapter.
    pub store: &'a dyn ObjectStore,
    /// Rules, keys and copy windows of the Space.
    pub authority: RecordAuthority<'a>,
}

#[async_trait::async_trait]
impl CommitRecords for S3CommitRecords<'_> {
    async fn attestation(
        &self,
        payload_blake3: &Blake3Digest,
    ) -> Result<Option<(CommitAttestation, RecordTime)>> {
        let key = s3_keys::commit_sig(self.authority.keys, payload_blake3);
        let Some(stored) = self.store.get_record(&key).await? else {
            return Ok(None);
        };
        // Judged by `verify_commit_object`, which also requires that it is for this payload.
        let att = open_record(self.authority.keys, &key, COMMIT_SIG_AAD, &stored.bytes)?;
        let time = RecordTime::stored(&key, &stored, self.authority.store_copies);
        Ok(Some((att, time)))
    }

    async fn cert(
        &self,
        cert_id: &Blake3Digest,
    ) -> Result<Option<(CommitSigningCert, RecordTime)>> {
        let key = s3_keys::commit_cert(self.authority.keys, cert_id);
        let Some(stored) = self.store.get_record(&key).await? else {
            return Ok(None);
        };
        let cert = self.authority.commit_cert(&key, &stored)?.into_record();
        let time = RecordTime::stored(&key, &stored, self.authority.store_copies);
        Ok(Some((cert, time)))
    }
}

/// What the checks of a commit have shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitVerdict {
    /// It was signed in this Space, under a grant that counted.
    Verified {
        /// Certificate of the key that signed it.
        cert_id: Blake3Digest,
        /// Author that the certificate names.
        author: AuthorIdentity,
    },
    /// It was not, or nothing shows that it was.
    NotVerified {
        /// The check that it fails.
        reason: String,
    },
}

/// Whether `err` says that a commit fails a check, and not that the check could not be made.
const fn is_verdict(err: &SpaceError) -> bool {
    matches!(
        err,
        SpaceError::IntegrityMismatch { .. }
            | SpaceError::RecordTimeRejected { .. }
            | SpaceError::GrantExpired { .. }
            | SpaceError::GrantRevoked { .. }
            | SpaceError::Unauthorized { .. }
            | SpaceError::Validation { .. }
            | SpaceError::Crypto { .. }
            // The store has answered, with a record that nobody can read.
            | SpaceError::Serialization { .. }
    )
}

/// Verify a signed commit object end to end: `CommitSigningCert` chain to the `SpaceId`,
/// `CommitAttestation` under the commit key, and the embedded `SSHSIG` over payload `P`.
/// The certificate and the attestation are each judged at their own time.
///
/// Fails only if the checks could not be made, for example because the store does not answer.
pub async fn verify_commit_object(
    raw: &[u8],
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    records: &dyn CommitRecords,
) -> Result<CommitVerdict> {
    match check_commit_object(raw, space_id, root_public_key, access, records).await {
        Ok((cert_id, author)) => Ok(CommitVerdict::Verified { cert_id, author }),
        Err(SpaceError::SignatureInvalid { reason }) => Ok(CommitVerdict::NotVerified { reason }),
        Err(err) if is_verdict(&err) => Ok(CommitVerdict::NotVerified {
            reason: err.to_string(),
        }),
        Err(err) => Err(err),
    }
}

async fn check_commit_object(
    raw: &[u8],
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    records: &dyn CommitRecords,
) -> Result<(Blake3Digest, AuthorIdentity)> {
    let (payload, sshsig) = split_signed_commit(raw)?;
    let payload_blake3 = Blake3Digest::hash(&payload);
    let (att, att_time) = records.attestation(&payload_blake3).await?.ok_or_else(|| {
        SpaceError::SignatureInvalid {
            reason: "the Space has no attestation of this commit. It was not signed in this \
                         Space, or its attestation is not stored yet or was too late"
                .into(),
        }
    })?;
    let (cert, cert_time) =
        records
            .cert(&att.cert_id)
            .await?
            .ok_or_else(|| SpaceError::SignatureInvalid {
                reason: format!("the Space has no certificate {} for its key", att.cert_id),
            })?;
    // Git strips the trailing newline of the signature buffer on some versions.
    let trimmed = sshsig.trim_end_matches('\n').to_owned();
    let candidates = [sshsig.clone(), trimmed];
    let mut last_err = None;
    for armor in &candidates {
        let (cert, att) = ((&cert, &cert_time), (&att, &att_time));
        let chain = verify_commit_chain(
            space_id,
            root_public_key,
            access,
            cert,
            att,
            &payload,
            armor,
        );
        match chain {
            Ok(()) => return Ok((cert.0.cert_id, cert.0.author.clone())),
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
    use space_core::{
        crypto::HybridSigningKeyPair, fakes::first_access, model::KeyId, RecordTimeReason,
    };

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
        let unsigned = split_signed_commit(payload).unwrap_err().to_string();
        assert!(unsigned.ends_with("the commit is not signed"), "{unsigned}");
    }

    type Answer = fn() -> Result<Option<(CommitAttestation, RecordTime)>>;

    /// A store whose answer to every look-up of an attestation is this one.
    struct Answers(Answer);

    #[async_trait::async_trait]
    impl CommitRecords for Answers {
        async fn attestation(
            &self,
            _: &Blake3Digest,
        ) -> Result<Option<(CommitAttestation, RecordTime)>> {
            (self.0)()
        }

        async fn cert(&self, _: &Blake3Digest) -> Result<Option<(CommitSigningCert, RecordTime)>> {
            Ok(None)
        }
    }

    async fn judge(raw: &[u8], records: Answers) -> Result<CommitVerdict> {
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let root = HybridSigningKeyPair::from_seeds([1; 32], [2; 32])?;
        let id = SpaceId::from_digest(Blake3Digest::from_bytes([3; 32]));
        let access = first_access(&keys);
        verify_commit_object(raw, &id, root.public_key(), access.revocations(), &records).await
    }

    const SIGNED: &[u8] = b"tree 1\ngpgsig a\n b\n\nmessage\n";

    #[tokio::test]
    async fn a_commit_without_one_whole_signature_or_an_attestation_is_not_verified() {
        for (raw, why) in [
            (&b"tree 1\n\nmessage\n"[..], "the commit is not signed"),
            (b"gpgsig a\ngpgsig-sha256 b\n\nm\n", "more than one gpgsig"),
            (b"gpgsig \xff\n\nm\n", "not UTF-8"),
            (SIGNED, "the Space has no attestation of this commit"),
        ] {
            let verdict = judge(raw, Answers(|| Ok(None))).await.unwrap();
            let CommitVerdict::NotVerified { reason } = verdict else {
                panic!("{why}: {verdict:?}");
            };
            assert!(reason.contains(why), "{reason}");
        }
    }

    #[tokio::test]
    async fn only_a_store_that_has_answered_gives_a_verdict() {
        let refused: [fn() -> SpaceError; 8] = [
            || SpaceError::IntegrityMismatch {
                expected: "a".into(),
                actual: "b".into(),
            },
            || SpaceError::RecordTimeRejected {
                key: "a".into(),
                reason: RecordTimeReason::Multipart,
            },
            || SpaceError::GrantExpired {
                expires_at: 1,
                now: 2,
            },
            || SpaceError::GrantRevoked { revoked_at: 1 },
            || SpaceError::Unauthorized { reason: "a".into() },
            || SpaceError::Validation { reason: "a".into() },
            || SpaceError::Crypto { reason: "a".into() },
            || SpaceError::Serialization { reason: "a".into() },
        ];
        for refusal in refused {
            assert!(is_verdict(&refusal()), "{}", refusal());
        }
        let unknown: [Answer; 3] = [
            || Err(SpaceError::storage("s3", "the store cannot be reached")),
            || Err(std::io::Error::other("a").into()),
            || {
                Err(SpaceError::UnknownKeyId {
                    key_id: KeyId::FIRST,
                })
            },
        ];
        for answer in unknown {
            assert!(judge(SIGNED, Answers(answer)).await.is_err());
        }
        let damaged = Answers(|| Err(SpaceError::Serialization { reason: "a".into() }));
        let verdict = judge(SIGNED, damaged).await.unwrap();
        let expected = CommitVerdict::NotVerified {
            reason: "serialization error: a".into(),
        };
        assert_eq!(verdict, expected);
    }
}

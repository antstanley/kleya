//! Durable identities and launch-scoped trust transitions.
use super::{
    failure,
    storage::{self, atomic, optional},
};
use iroh::{EndpointId, SecretKey};
use kleya_core::{
    remote::{Enrollment, FRAME_MAX},
    Result,
};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use zeroize::Zeroizing;

pub fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| failure("system random source failed"))?;
    Ok(bytes)
}

pub fn lock(dir: &Path) -> Result<File> {
    storage::private_dir(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    file.try_lock()
        .map_err(|_| failure("Kleya endpoint is busy"))?;
    Ok(file)
}

/// Call only under the endpoint lock. Missing keys must not silently rotate.
pub fn identity(dir: &Path, create: bool) -> Result<SecretKey> {
    let path = dir.join("identity");
    if let Some(data) = optional(&path, 32)? {
        let bytes = Zeroizing::new(data);
        let meta = path.symlink_metadata()?;
        // A root console may read an existing key, for example to print the
        // fingerprint. Only the owner may create or replace one.
        let user = rustix::process::geteuid();
        if meta.mode() & 0o077 != 0
            || (meta.uid() != user.as_raw() && (create || !user.is_root()))
            || meta.nlink() != 1
        {
            return Err(failure("insecure endpoint key permissions"));
        }
        return Ok(SecretKey::from_bytes(
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| failure("invalid endpoint key"))?,
        ));
    }
    if !create {
        return Err(failure("missing endpoint key"));
    }
    let key = SecretKey::generate();
    atomic(&path, Zeroizing::new(key.to_bytes()).as_slice())?;
    Ok(key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Paired,
    Revoked,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub provider: String,
    pub account: String,
    pub region: String,
    pub instance: String,
    pub nonce: String,
    pub controller: EndpointId,
    pub service: Option<EndpointId>,
    pub enrollment: Enrollment,
    pub state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_key: Option<String>,
}

pub fn nonce_bytes(nonce: &str) -> Result<[u8; 32]> {
    let mut out = [0; 32];
    hex::decode_to_slice(nonce, &mut out).map_err(|_| failure("invalid launch nonce"))?;
    if hex::encode(out) != nonce {
        return Err(failure("invalid launch nonce"));
    }
    Ok(out)
}

impl Binding {
    fn validate(&self) -> Result<()> {
        nonce_bytes(&self.nonce)?;
        if [&self.provider, &self.account, &self.region, &self.instance]
            .iter()
            .any(|s| s.is_empty())
            || (self.state == State::Pending) != self.service.is_none()
            || (self.provider == "aws"
                && self.state == State::Pending
                && self.enrollment == Enrollment::Secret
                && self.delivery_key.as_ref().is_none_or(String::is_empty))
        {
            return Err(failure("inconsistent enrollment record"));
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        optional(path, FRAME_MAX)?
            .map(|data| {
                let binding: Self =
                    serde_json::from_slice(&data).map_err(|_| failure("invalid trust record"))?;
                binding.validate()?;
                Ok(binding)
            })
            .transpose()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        atomic(
            path,
            &serde_json::to_vec(self).map_err(|_| failure("cannot encode trust record"))?,
        )
    }

    pub fn manual(&mut self, path: &Path) -> Result<()> {
        if self.state != State::Pending {
            return Err(failure("manual enrollment requires a pending launch"));
        }
        self.enrollment = Enrollment::Fingerprint;
        self.delivery_key = None;
        self.save(path)
    }

    pub fn commit(&mut self, path: &Path, id: EndpointId) -> Result<()> {
        if self.state == State::Paired && self.service == Some(id) {
            return Ok(());
        }
        if self.state != State::Pending {
            return Err(failure("endpoint identity mismatch or revoked"));
        }
        let mut new = self.clone();
        new.service = Some(id);
        new.state = State::Paired;
        new.delivery_key = None;
        new.save(path)?;
        *self = new;
        Ok(())
    }

    pub fn revoke(&mut self, path: &Path) -> Result<()> {
        if self.state != State::Paired {
            return Err(failure("revocation requires a paired instance"));
        }
        self.state = State::Revoked;
        self.save(path)
    }
}

/// Both endpoints use transport-authenticated identities in the same order.
#[must_use]
pub fn transcript(
    nonce: &[u8; 32],
    controller: EndpointId,
    service: EndpointId,
    challenge: &[u8; 32],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    for field in [
        b"kleya/enroll/1".as_slice(),
        nonce,
        controller.as_bytes(),
        service.as_bytes(),
        challenge,
    ] {
        bytes.extend_from_slice(&u32::try_from(field.len()).unwrap_or(u32::MAX).to_be_bytes());
        bytes.extend_from_slice(field);
    }
    bytes
}
#[must_use]
pub fn proof(secret: &[u8; 32], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), data)
        .as_ref()
        .to_vec()
}
pub fn verify(secret: &[u8; 32], data: &[u8], tag: &[u8]) -> Result<()> {
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, secret), data, tag)
        .map_err(|_| failure("enrollment proof rejected"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_is_peer_and_challenge_specific() -> Result<()> {
        let (c, s) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let data = transcript(&[0; 32], c, s, &[1; 32]);
        let tag = proof(&[2; 32], &data);
        verify(&[2; 32], &data, &tag)?;
        for altered in [
            transcript(&[0; 32], s, c, &[1; 32]),
            transcript(&[0; 32], c, s, &[2; 32]),
            transcript(&[1; 32], c, s, &[1; 32]),
        ] {
            assert!(verify(&[2; 32], &altered, &tag).is_err());
        }
        Ok(())
    }

    #[test]
    fn transitions_survive_restarts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = &tmp.path().join("store");
        let _guard = lock(dir)?;
        assert!(lock(dir).is_err());
        let c = identity(dir, true)?.public();
        assert_eq!(identity(dir, false)?.public(), c);
        let path = dir.join("trust");
        let mut b = Binding {
            provider: "aws".into(),
            account: "1".into(),
            region: "r".into(),
            instance: "i".into(),
            nonce: hex::encode(random()?),
            controller: c,
            service: None,
            enrollment: Enrollment::Secret,
            state: State::Pending,
            delivery_key: Some("key".into()),
        };
        b.save(&path)?;
        b.manual(&path)?;
        let mut b = Binding::load(&path)?.ok_or_else(|| failure("missing"))?;
        assert_eq!(b.enrollment, Enrollment::Fingerprint);
        let peer = SecretKey::generate().public();
        b.commit(&path, peer)?;
        b.commit(&path, peer)?;
        assert!(b.commit(&path, c).is_err());
        assert!(b.manual(&path).is_err());
        b.revoke(&path)?;
        assert!(Binding::load(&path)?.is_some_and(|mut b| b.commit(&path, peer).is_err()));
        Ok(())
    }
}

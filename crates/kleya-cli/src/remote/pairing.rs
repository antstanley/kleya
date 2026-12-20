//! A controller owns a single pending challenge. No process frames are accepted
//! until both sides have committed the endpoint pair and post-quantum proof.
use super::{
    failure,
    revision::{self, Verdict},
    trust::{self, Binding, HandshakeKeys, State, TranscriptInput},
    wire::{protocol, Control, Frame, ProofMode},
};
use aws_lc_rs::{
    kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768},
    signature::{KeyPair as _, PqdsaKeyPair},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use iroh::{endpoint::Connection, EndpointId};
use kleya_core::{
    remote::{Delivery, Enrollment, EnrollmentProvider},
    Result,
};
use std::{path::Path, time::Duration};
use tokio::io::AsyncReadExt as _;
use zeroize::Zeroizing;

const WINDOW: Duration = Duration::from_secs(60);

fn rejected() -> kleya_core::Error {
    failure("enrollment rejected")
}
fn timeout() -> kleya_core::Error {
    failure("enrollment proof expired")
}

struct Encapsulated {
    ek_raw: Vec<u8>,
    ct_raw: Vec<u8>,
    shared: Zeroizing<[u8; 32]>,
}

struct ServiceChallenge<'a> {
    local: EndpointId,
    pqc: &'a PqdsaKeyPair,
    kem_pub: &'a str,
    envelope: Option<&'a str>,
    challenge: &'a [u8; 32],
}

fn generate_kem() -> Result<(DecapsulationKey, Vec<u8>)> {
    let dk = DecapsulationKey::generate(&ML_KEM_768)
        .map_err(|_| failure("post-quantum key encapsulation failed"))?;
    let ek = dk
        .encapsulation_key()
        .map_err(|_| failure("post-quantum key encapsulation failed"))?;
    let raw = ek
        .key_bytes()
        .map_err(|_| failure("post-quantum key encapsulation failed"))?;
    let bytes = raw.as_ref().to_vec();
    assert_eq!(bytes.len(), trust::ML_KEM_768_EK_BYTES);
    debug_assert!(bytes.iter().any(|&b| b != 0));
    Ok((dk, bytes))
}

fn encapsulate_kem(kem_pub: &str) -> Result<Encapsulated> {
    let ek_raw = STANDARD.decode(kem_pub).map_err(|_| protocol())?;
    if ek_raw.len() != trust::ML_KEM_768_EK_BYTES {
        return Err(rejected());
    }
    let ek = EncapsulationKey::new(&ML_KEM_768, &ek_raw).map_err(|_| rejected())?;
    let (ct, ss) = ek
        .encapsulate()
        .map_err(|_| failure("post-quantum key encapsulation failed"))?;
    let ss_bytes: [u8; 32] = ss.as_ref().try_into().map_err(|_| rejected())?;
    assert_eq!(ct.as_ref().len(), trust::ML_KEM_768_CT_BYTES);
    assert_eq!(ss_bytes.len(), trust::ML_KEM_768_SS_BYTES);
    Ok(Encapsulated {
        ek_raw,
        ct_raw: ct.as_ref().to_vec(),
        shared: Zeroizing::new(ss_bytes),
    })
}

fn decapsulate_kem(dk: &DecapsulationKey, kem_ct: &str) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>)> {
    let ct_raw = STANDARD.decode(kem_ct).map_err(|_| protocol())?;
    if ct_raw.len() != trust::ML_KEM_768_CT_BYTES {
        return Err(rejected());
    }
    let ss = dk
        .decapsulate(Ciphertext::from(ct_raw.as_slice()))
        .map_err(|_| rejected())?;
    let ss_bytes: [u8; 32] = ss.as_ref().try_into().map_err(|_| rejected())?;
    assert_eq!(ct_raw.len(), trust::ML_KEM_768_CT_BYTES);
    assert_eq!(ss_bytes.len(), trust::ML_KEM_768_SS_BYTES);
    Ok((ct_raw, Zeroizing::new(ss_bytes)))
}

struct ReceivedProof {
    kem_ct: String,
    pqc_pub: String,
    pqc_sig: String,
    mode: ProofMode,
    tag: [u8; 32],
}

async fn issue_challenge<W: tokio::io::AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin>(
    channel: &mut Control<W, R>,
    b: &Binding,
    service: EndpointId,
    provider: Option<&dyn EnrollmentProvider>,
    ek_raw: &[u8],
    challenge: [u8; 32],
) -> Result<(Option<Zeroizing<[u8; 32]>>, ReceivedProof)> {
    let (kms_secret, envelope) = if b.state == State::Pending && b.enrollment == Enrollment::Secret
    {
        let p = provider.ok_or_else(rejected)?;
        let secret = Zeroizing::new(trust::random()?);
        let delivery = Delivery {
            instance: &b.instance,
            nonce: &b.nonce,
            controller: &b.controller.to_string(),
            service: &service.to_string(),
        };
        let sealed = hex::encode(p.seal(&delivery, &secret).await?);
        (Some(secret), Some(sealed))
    } else {
        (None, None)
    };
    channel
        .send(&Frame::Challenge {
            kem_pub: STANDARD.encode(ek_raw),
            envelope,
            challenge,
        })
        .await?;
    let Frame::Proof {
        kem_ct,
        pqc_pub,
        pqc_sig,
        mode,
        tag,
    } = channel.receive().await?
    else {
        return Err(rejected());
    };
    Ok((
        kms_secret,
        ReceivedProof {
            kem_ct,
            pqc_pub,
            pqc_sig,
            mode,
            tag,
        },
    ))
}

struct ControllerProofCtx<'a> {
    peer: EndpointId,
    fingerprint: Option<&'a str>,
    pqc_pub: &'a [u8],
    pqc_hash: &'a str,
    kem_ss: &'a [u8; 32],
    kms_secret: Option<&'a [u8; 32]>,
    mode: ProofMode,
    data: &'a [u8],
}

fn derive_controller_keys(
    b: &Binding,
    ctx: &ControllerProofCtx<'_>,
) -> Result<(HandshakeKeys, bool)> {
    debug_assert_eq!(ctx.pqc_pub.len(), trust::ML_DSA_65_PUB_BYTES);
    debug_assert_eq!(ctx.data.len(), trust::TRANSCRIPT_BYTES);
    let derive =
        |context, secret| trust::derive_handshake_keys(context, secret, ctx.kem_ss, ctx.data);
    let existing_pk = b.pairing_key_bytes()?;
    match (b.state, existing_pk.as_ref(), ctx.mode) {
        (State::Pending, None, ProofMode::Pending) => {
            let keys = match b.enrollment {
                Enrollment::Fingerprint => {
                    let expected = ctx.fingerprint.ok_or_else(rejected)?;
                    if !trust::service_fingerprint(ctx.peer, ctx.pqc_pub)
                        .eq_ignore_ascii_case(expected)
                    {
                        return Err(rejected());
                    }
                    derive(trust::ENROLL_MANUAL_CONTEXT, None)
                }
                Enrollment::Secret => {
                    let secret = ctx.kms_secret.ok_or_else(rejected)?;
                    derive(trust::ENROLL_SECRET_CONTEXT, Some(secret))
                }
            };
            Ok((keys, true))
        }
        (State::Paired, Some(pk), ProofMode::Paired) => {
            if b.service_pqc.as_deref() != Some(ctx.pqc_hash) {
                return Err(rejected());
            }
            Ok((derive(trust::SESSION_REKEY_CONTEXT, Some(pk)), false))
        }
        (State::Paired, Some(_), ProofMode::Pending) => {
            if b.service_pqc.as_deref() != Some(ctx.pqc_hash) {
                return Err(rejected());
            }
            Ok((derive(trust::ENROLL_MANUAL_CONTEXT, None), true))
        }
        (State::Paired, None, ProofMode::Upgrade) if b.service_pqc.is_none() => {
            Ok((derive(trust::ENROLL_MANUAL_CONTEXT, None), true))
        }
        _ => Err(rejected()),
    }
}

/// The local key must correspond to the record. Other boxes dialing the same
/// controller are ignored until their own invocation.
pub struct Admission<'a> {
    pub record: &'a mut Binding,
    pub path: &'a Path,
    pub fingerprint: Option<&'a str>,
    pub provider: Option<&'a dyn EnrollmentProvider>,
}

impl Admission<'_> {
    /// A dial from anyone but the service this record waits for is passed
    /// over, and so is whatever revision it announces. See
    /// [`revision::verdict`] for who may end the command.
    pub async fn accept(&mut self, c: &Connection) -> Result<Option<Control>> {
        let b = &mut *self.record;
        let peer = c.remote_id();
        if b.state == State::Revoked {
            return Err(rejected());
        }
        if b.service.is_some_and(|id| id != peer) {
            return Ok(None);
        }
        let known = b.service == Some(peer);
        let hello = async {
            let mut channel = Control::accept(c).await?;
            let theirs = revision::receive(&mut channel.rx).await?;
            revision::send(&mut channel.tx, revision::LOCAL).await?;
            let greeting = channel.receive().await;
            Ok::<_, kleya_core::Error>((channel, theirs, greeting))
        };
        let Ok(Ok((mut channel, theirs, greeting))) =
            tokio::time::timeout(Duration::from_secs(10), hello).await
        else {
            return Ok(None);
        };
        let matched = matches!(&greeting, Ok(Frame::Hello { instance, nonce, .. })
            if *instance == b.instance && *nonce == b.nonce);
        let allow = revision::allowed();
        let local = revision::LOCAL;
        let theirs = theirs.as_deref();
        match revision::verdict(theirs, local, known, matched, allow) {
            Verdict::Proceed => (),
            Verdict::Allowed => {
                revision::warn(&b.instance, theirs.unwrap_or(revision::UNKNOWN), local);
            }
            Verdict::Ignore => return Ok(None),
            Verdict::Refuse => {
                c.close(revision::REFUSED.into(), local.as_bytes());
                let theirs = theirs.unwrap_or(revision::UNKNOWN);
                return Err(revision::mismatch(&b.instance, theirs, local, allow));
            }
        }
        self.verify(peer, &mut channel).await?;
        Ok(Some(channel))
    }

    pub(super) async fn verify<
        W: tokio::io::AsyncWrite + Unpin,
        R: tokio::io::AsyncRead + Unpin,
    >(
        &mut self,
        peer: EndpointId,
        channel: &mut Control<W, R>,
    ) -> Result<()> {
        if self.record.state == State::Revoked || self.record.service.is_some_and(|id| id != peer) {
            return Err(rejected());
        }
        if self.record.state == State::Pending
            && self.record.enrollment == Enrollment::Fingerprint
            && self.fingerprint.is_none()
        {
            return Err(failure(
                "verify the service fingerprint using kleya remote enroll",
            ));
        }
        let (dk, ek_raw) = generate_kem()?;
        let challenge = trust::random()?;
        let (kms_secret, proof) = tokio::time::timeout(
            WINDOW,
            issue_challenge(
                channel,
                self.record,
                peer,
                self.provider,
                &ek_raw,
                challenge,
            ),
        )
        .await
        .map_err(|_| timeout())??;
        let secret_ref = kms_secret.as_deref();
        let ack_tag = self.check_proof(peer, &dk, &ek_raw, &challenge, secret_ref, &proof)?;
        channel
            .send(&Frame::Commit {
                method: self.record.enrollment,
                tag: ack_tag,
            })
            .await?;
        if !matches!(channel.receive().await?, Frame::Paired) {
            return Err(rejected());
        }
        Ok(())
    }

    fn check_proof(
        &mut self,
        peer: EndpointId,
        dk: &DecapsulationKey,
        ek_raw: &[u8],
        challenge: &[u8; 32],
        kms_secret: Option<&[u8; 32]>,
        proof: &ReceivedProof,
    ) -> Result<[u8; 32]> {
        debug_assert_eq!(ek_raw.len(), trust::ML_KEM_768_EK_BYTES);
        let (ct_raw, kem_ss) = decapsulate_kem(dk, &proof.kem_ct)?;
        let pqc_pub = STANDARD.decode(&proof.pqc_pub).map_err(|_| protocol())?;
        let pqc_sig = STANDARD.decode(&proof.pqc_sig).map_err(|_| protocol())?;
        if pqc_pub.len() != trust::ML_DSA_65_PUB_BYTES
            || pqc_sig.len() != trust::ML_DSA_65_SIG_BYTES
        {
            return Err(rejected());
        }
        let nonce = trust::nonce_bytes(&self.record.nonce)?;
        let data = trust::transcript(&TranscriptInput {
            nonce: &nonce,
            controller: self.record.controller,
            service: peer,
            challenge,
            kem_pub: ek_raw,
            kem_ct: &ct_raw,
            service_pqc_pub: &pqc_pub,
        });
        trust::pqc_verify(&pqc_pub, &data, &pqc_sig)?;
        let pqc_hash = trust::pqc_digest(&pqc_pub);
        let (keys, persist) = derive_controller_keys(
            self.record,
            &ControllerProofCtx {
                peer,
                fingerprint: self.fingerprint,
                pqc_pub: &pqc_pub,
                pqc_hash: &pqc_hash,
                kem_ss: &kem_ss,
                kms_secret,
                mode: proof.mode,
                data: &data,
            },
        )?;
        trust::verify_tag(&keys.service_proof, &data, &proof.tag)?;
        if persist {
            self.record
                .commit_pqc(self.path, peer, &pqc_hash, &keys.pairing)?;
        }
        debug_assert_eq!(self.record.state, State::Paired);
        Ok(trust::proof_tag(&keys.controller_ack, &data))
    }
}

async fn open_secret(
    b: &Binding,
    service: EndpointId,
    provider: &dyn EnrollmentProvider,
    envelope: &str,
) -> Result<Zeroizing<[u8; 32]>> {
    let delivery = Delivery {
        instance: &b.instance,
        nonce: &b.nonce,
        controller: &b.controller.to_string(),
        service: &service.to_string(),
    };
    let raw = hex::decode(envelope).map_err(|_| protocol())?;
    tokio::time::timeout(WINDOW, provider.open(&delivery, &raw))
        .await
        .map_err(|_| timeout())?
}

/// Announce this build's revision and greet, as a service does first on its
/// control stream. Both leave together, so the announcement costs no round
/// trip.
pub async fn greet<W: tokio::io::AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin>(
    channel: &mut Control<W, R>,
    b: &Binding,
    boot: &str,
    announced: &str,
) -> Result<()> {
    revision::send(&mut channel.tx, announced).await?;
    channel
        .send(&Frame::Hello {
            instance: b.instance.clone(),
            nonce: b.nonce.clone(),
            boot: boot.to_owned(),
        })
        .await
}

/// The revision of a controller that closed this connection because it is
/// built from another one.
pub(super) fn refused(c: &Connection) -> Option<String> {
    use iroh::endpoint::ConnectionError;
    let Some(ConnectionError::ApplicationClosed(close)) = c.close_reason() else {
        return None;
    };
    if close.error_code != revision::REFUSED.into() {
        return None;
    }
    Some(String::from_utf8_lossy(&close.reason).into_owned())
}

fn differs(theirs: &str) {
    tracing::warn!(
        "the controller is built from revision {theirs} and this service from revision {}: \
         it refuses this service unless its operator allows the mismatch, until the service \
         on this box or the controller is updated",
        revision::LOCAL
    );
}

/// What a controller wants of a service it has greeted.
pub enum Greeted {
    /// A session, on a control stream both ends have committed to.
    Session(Control),
    /// To replace this service, see [`super::update`]. Nothing was committed.
    Update(Control),
}

/// A committed controller can repeat commit after losing an acknowledgement.
/// A controller that asks for an update instead is refused here: only a
/// service that can replace itself takes that, through [`greeted`].
pub async fn service(
    c: &Connection,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Control> {
    let dir = path.parent().ok_or_else(protocol)?;
    let pqc = trust::pqc_identity(dir, true)?;
    match greeted(c, local, &pqc, b, path, provider).await? {
        Greeted::Session(channel) => Ok(channel),
        Greeted::Update(_) => Err(protocol()),
    }
}

pub async fn greeted(
    c: &Connection,
    local: EndpointId,
    pqc: &PqdsaKeyPair,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Greeted> {
    let mut said = false;
    let result = paired(c, local, pqc, b, path, provider, &mut said).await;
    if result.is_err() && !said {
        if let Some(theirs) = refused(c) {
            differs(&theirs);
        }
    }
    result
}

async fn paired(
    c: &Connection,
    local: EndpointId,
    pqc: &PqdsaKeyPair,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
    said: &mut bool,
) -> Result<Greeted> {
    if b.controller != c.remote_id()
        || b.state == State::Revoked
        || b.service.is_some_and(|id| id != local)
    {
        return Err(rejected());
    }
    let mut channel = Control::open(c).await?;
    greet(&mut channel, b, super::daemon::boot()?, revision::LOCAL).await?;
    let theirs = revision::receive(&mut channel.rx)
        .await?
        .ok_or_else(protocol)?;
    let first = channel.rx.read_u8().await;
    if matches!(first, Ok(first) if super::update::begins(first, &mut channel.rx).await?) {
        return Ok(Greeted::Update(channel));
    }
    if theirs != revision::LOCAL {
        differs(&theirs);
        *said = true;
    }
    let first = first?;
    let frame = super::wire::receive_after(first, &mut channel.rx).await?;
    commit(channel, frame, local, pqc, b, path, provider).await
}

#[cfg(test)]
pub(super) async fn finish_service(
    mut channel: Control,
    local: EndpointId,
    pqc: &PqdsaKeyPair,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Control> {
    let frame = channel.receive().await?;
    match commit(channel, frame, local, pqc, b, path, provider).await? {
        Greeted::Session(ch) => Ok(ch),
        Greeted::Update(_) => Err(protocol()),
    }
}

async fn derive_service_keys(
    channel: &mut Control,
    b: &Binding,
    provider: Option<&dyn EnrollmentProvider>,
    req: &ServiceChallenge<'_>,
    kem_ss: &[u8; 32],
    data: &[u8],
) -> Result<(HandshakeKeys, ProofMode)> {
    let pqc_pub = req.pqc.public_key().as_ref();
    debug_assert_eq!(pqc_pub.len(), trust::ML_DSA_65_PUB_BYTES);
    debug_assert_eq!(data.len(), trust::TRANSCRIPT_BYTES);
    let existing_pk = b.pairing_key_bytes()?;
    match (b.state, existing_pk.as_ref(), req.envelope) {
        (State::Pending, None, Some(env)) => {
            if b.enrollment != Enrollment::Secret {
                return Err(rejected());
            }
            let p = provider.ok_or_else(rejected)?;
            let secret = match open_secret(b, req.local, p, env).await {
                Ok(secret) => secret,
                Err(e) => {
                    channel
                        .send(&Frame::Failed("enrollment proof unavailable".into()))
                        .await?;
                    return Err(e);
                }
            };
            let keys = trust::derive_handshake_keys(
                trust::ENROLL_SECRET_CONTEXT,
                Some(&secret),
                kem_ss,
                data,
            );
            Ok((keys, ProofMode::Pending))
        }
        (State::Pending, None, None) => Ok((
            trust::derive_handshake_keys(trust::ENROLL_MANUAL_CONTEXT, None, kem_ss, data),
            ProofMode::Pending,
        )),
        (State::Paired, Some(pk), None) => {
            if b.service_pqc.as_deref() != Some(trust::pqc_digest(pqc_pub).as_str()) {
                return Err(rejected());
            }
            Ok((
                trust::derive_handshake_keys(trust::SESSION_REKEY_CONTEXT, Some(pk), kem_ss, data),
                ProofMode::Paired,
            ))
        }
        (State::Paired, None, None) if b.service_pqc.is_none() => Ok((
            trust::derive_handshake_keys(trust::ENROLL_MANUAL_CONTEXT, None, kem_ss, data),
            ProofMode::Upgrade,
        )),
        _ => Err(rejected()),
    }
}

async fn prepare_service_proof(
    channel: &mut Control,
    b: &Binding,
    provider: Option<&dyn EnrollmentProvider>,
    req: &ServiceChallenge<'_>,
) -> Result<(Vec<u8>, HandshakeKeys, ProofMode)> {
    let enc = encapsulate_kem(req.kem_pub)?;
    let pqc_pub = req.pqc.public_key().as_ref();
    let nonce = trust::nonce_bytes(&b.nonce)?;
    let data = trust::transcript(&TranscriptInput {
        nonce: &nonce,
        controller: b.controller,
        service: req.local,
        challenge: req.challenge,
        kem_pub: &enc.ek_raw,
        kem_ct: &enc.ct_raw,
        service_pqc_pub: pqc_pub,
    });
    let (keys, mode) = derive_service_keys(channel, b, provider, req, &enc.shared, &data).await?;
    let sig = trust::pqc_sign(req.pqc, &data)?;
    debug_assert_eq!(data.len(), trust::TRANSCRIPT_BYTES);
    debug_assert_eq!(sig.len(), trust::ML_DSA_65_SIG_BYTES);
    channel
        .send(&Frame::Proof {
            kem_ct: STANDARD.encode(&enc.ct_raw),
            pqc_pub: STANDARD.encode(pqc_pub),
            pqc_sig: STANDARD.encode(&sig),
            mode,
            tag: trust::proof_tag(&keys.service_proof, &data),
        })
        .await?;
    Ok((data, keys, mode))
}

async fn commit(
    mut channel: Control,
    frame: Frame,
    local: EndpointId,
    pqc: &PqdsaKeyPair,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Greeted> {
    let Frame::Challenge {
        kem_pub,
        envelope,
        challenge,
    } = frame
    else {
        return Err(protocol());
    };
    let req = ServiceChallenge {
        local,
        pqc,
        kem_pub: &kem_pub,
        envelope: envelope.as_deref(),
        challenge: &challenge,
    };
    let (data, keys, mode) = prepare_service_proof(&mut channel, b, provider, &req).await?;
    let Frame::Commit { method, tag } = channel.receive().await? else {
        return Err(protocol());
    };
    trust::verify_tag(&keys.controller_ack, &data, &tag)?;
    if method != b.enrollment {
        if method != Enrollment::Fingerprint {
            return Err(rejected());
        }
        b.manual(path)?;
    }
    if matches!(mode, ProofMode::Pending | ProofMode::Upgrade) {
        let pqc_hash = trust::pqc_digest(pqc.public_key().as_ref());
        b.commit_pqc(path, local, &pqc_hash, &keys.pairing)?;
    }
    debug_assert_eq!(b.state, State::Paired);
    debug_assert!(b.service_pqc.is_some() && b.pairing_key.is_some());
    channel.send(&Frame::Paired).await?;
    Ok(Greeted::Session(channel))
}

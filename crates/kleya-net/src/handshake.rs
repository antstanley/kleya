//! Post-quantum `kleya/core/1` enrollment and reconnect handshake (`Challenge` -> `Proof`
//! -> `Commit` -> `Paired`) using ephemeral `ML-KEM-768`, durable `ML-DSA-65`, and
//! two-tier `BLAKE3-XOF` key schedules.

use crate::{
    enroll_helper::{ControllerSealer, EnrollOpener, SealContext},
    identity::{
        self, host_fingerprint, pairing_key_bytes, pqc_digest, pqc_sign, pqc_verify, random_32,
        HostIdentity, ML_DSA_65_PUB_BYTES, ML_DSA_65_SIG_BYTES, ML_KEM_768_CT_BYTES,
        ML_KEM_768_EK_BYTES, ML_KEM_768_SS_BYTES,
    },
    leaving::Commitments,
    records::TrustRecord,
    revision::{self, Verdict},
    storage::failure,
    transport::{export_channel_binding, CLOSE_DRAIN_TIMEOUT},
};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    EndpointId,
};
use kleya_core::{remote::Enrollment, Blake3Digest, Error, IrohEndpointId, Result};
use kleya_ipc::{
    read_frame, read_frame_after, write_frame, CoreErrorCode, CoreFrame, CoreProofMode,
    EnrollOpenRequest, HostBinding, HostBindingState, ENROLL_PROVIDER_PROTOCOL_V1,
};
use std::{fmt, io, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use zeroize::Zeroizing;

/// Domain prefix for the canonical `kleya/core/1` enrollment transcript.
pub const TRANSCRIPT_DOMAIN: &[u8] = b"kleya/core-enroll/1";

/// Exact byte length of the length-prefixed canonical transcript:
/// 9 length prefixes (4 bytes each) + domain (19) + 5x32B fields + EK + CT + ML-DSA-65 pub.
pub const TRANSCRIPT_BYTES: usize = 9 * 4
    + TRANSCRIPT_DOMAIN.len()
    + 32 * 5
    + ML_KEM_768_EK_BYTES
    + ML_KEM_768_CT_BYTES
    + ML_DSA_65_PUB_BYTES;

const _: () = assert!(TRANSCRIPT_DOMAIN.len() == 19);
const _: () = assert!(TRANSCRIPT_BYTES == 4_439);

/// BLAKE3-XOF context for automatic `--enrollment secret` handshakes.
pub const CORE_SECRET_XOF_CONTEXT: &str = "kleya 2026-12-21 core-secret xof v1";
/// BLAKE3-XOF context for manual `--enrollment fingerprint` and lost-commit recovery handshakes.
pub const CORE_MANUAL_XOF_CONTEXT: &str = "kleya 2026-12-21 core-manual xof v1";
/// BLAKE3-XOF context for paired reconnect handshakes.
pub const CORE_REKEY_XOF_CONTEXT: &str = "kleya 2026-12-21 core-rekey xof v1";

/// Initial greeting / revision exchange bound (10 seconds).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// One-active-challenge monotonic deadline (60 seconds).
pub const HANDSHAKE_WINDOW: Duration = Duration::from_secs(60);

fn rejected() -> Error {
    failure("kleya/core/1 enrollment rejected")
}

fn protocol() -> Error {
    failure("invalid kleya/core/1 protocol state")
}

fn expired() -> Error {
    failure("kleya/core/1 enrollment proof expired")
}

/// Framed `CoreFrame` bidirectional control stream on `kleya/core/1`.
pub struct CoreControl<W = SendStream, R = RecvStream> {
    /// Outbound stream half.
    pub tx: W,
    /// Inbound stream half.
    pub rx: R,
}

impl CoreControl {
    /// Open a new bidirectional control stream on a QUIC connection.
    pub async fn open(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn
            .open_bi()
            .await
            .map_err(|_| failure("failed to open core control stream"))?;
        Ok(Self { tx, rx })
    }

    /// Accept the next bidirectional control stream on a QUIC connection.
    pub async fn accept(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn
            .accept_bi()
            .await
            .map_err(|_| failure("failed to accept core control stream"))?;
        Ok(Self { tx, rx })
    }
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> CoreControl<W, R> {
    /// Send a framed [`CoreFrame`].
    pub async fn send(&mut self, frame: &CoreFrame) -> Result<()> {
        write_frame(&mut self.tx, frame).await
    }

    /// Receive a framed [`CoreFrame`].
    pub async fn receive(&mut self) -> Result<CoreFrame> {
        read_frame(&mut self.rx).await
    }
}

/// Inputs bound into the canonical `kleya/core/1` transcript.
pub struct TranscriptInput<'a> {
    /// 32-byte launch correlation nonce.
    pub nonce: &'a [u8; 32],
    /// Controller Ed25519 `EndpointId`.
    pub controller: EndpointId,
    /// Node Ed25519 `EndpointId`.
    pub node: EndpointId,
    /// Fresh 32-byte controller challenge.
    pub challenge: &'a [u8; 32],
    /// Raw 1,184-byte ML-KEM-768 encapsulation key.
    pub kem_pub: &'a [u8],
    /// Raw 1,088-byte ML-KEM-768 ciphertext.
    pub kem_ct: &'a [u8],
    /// Raw 1,952-byte Node ML-DSA-65 public key.
    pub node_pqc_pub: &'a [u8],
    /// TLS 1.3 exporter value of the QUIC connection that carries the handshake.
    pub channel_binding: &'a [u8; 32],
}

/// Build the 4-byte BE length-prefixed canonical transcript over all 9 fields.
#[must_use]
pub fn transcript(input: &TranscriptInput<'_>) -> Vec<u8> {
    assert_eq!(input.kem_pub.len(), ML_KEM_768_EK_BYTES);
    assert_eq!(input.kem_ct.len(), ML_KEM_768_CT_BYTES);
    assert_eq!(input.node_pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    let fields = [
        TRANSCRIPT_DOMAIN,
        input.nonce.as_slice(),
        input.controller.as_bytes().as_slice(),
        input.node.as_bytes().as_slice(),
        input.challenge.as_slice(),
        input.kem_pub,
        input.kem_ct,
        input.node_pqc_pub,
        input.channel_binding.as_slice(),
    ];
    let mut out = Vec::with_capacity(TRANSCRIPT_BYTES);
    for field in fields {
        let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(field);
    }
    assert_eq!(out.len(), TRANSCRIPT_BYTES);
    out
}

/// Three independent 256-bit symmetric keys derived via `BLAKE3-XOF`.
pub struct HandshakeKeys {
    /// Durable 32-byte pairing key persisted in `HostBinding`.
    pub pairing: Zeroizing<[u8; 32]>,
    /// Key used by the Node to authenticate `CoreFrame::Proof`.
    pub node_proof: Zeroizing<[u8; 32]>,
    /// Key used by the controller to authenticate `CoreFrame::Commit`.
    pub controller_ack: Zeroizing<[u8; 32]>,
}

/// Two-tier `BLAKE3` KDF + `BLAKE3-XOF` producing `(pairing_key, node_proof_key, controller_ack_key)`.
#[must_use]
pub fn derive_handshake_keys(
    context: &str,
    secret: Option<&[u8; 32]>,
    kem_ss: &[u8; 32],
    transcript_bytes: &[u8],
) -> HandshakeKeys {
    assert_ne!(context, "");
    assert_eq!(transcript_bytes.len(), TRANSCRIPT_BYTES);
    let th = blake3::hash(transcript_bytes);
    let mut hasher = blake3::Hasher::new_derive_key(context);
    match secret {
        Some(s) => {
            hasher.update(&[0x01]);
            hasher.update(s);
        }
        None => {
            hasher.update(&[0x00]);
        }
    }
    hasher.update(kem_ss);
    hasher.update(th.as_bytes());
    let mut xof = hasher.finalize_xof();
    let mut pairing = Zeroizing::new([0u8; 32]);
    let mut node_proof = Zeroizing::new([0u8; 32]);
    let mut controller_ack = Zeroizing::new([0u8; 32]);
    xof.fill(&mut *pairing);
    xof.fill(&mut *node_proof);
    xof.fill(&mut *controller_ack);
    assert_ne!(*node_proof, *controller_ack);
    HandshakeKeys {
        pairing,
        node_proof,
        controller_ack,
    }
}

/// Compute a 32-byte `BLAKE3` keyed MAC tag over `data`.
#[must_use]
pub fn proof_tag(key: &[u8; 32], data: &[u8]) -> Blake3Digest {
    Blake3Digest::from_bytes(blake3::keyed_hash(key, data).as_bytes())
}

/// Constant-time verification of a 32-byte `BLAKE3` keyed MAC tag over `data`.
pub fn verify_tag(key: &[u8; 32], data: &[u8], tag: &Blake3Digest) -> Result<()> {
    let raw = tag.to_bytes()?;
    if blake3::keyed_hash(key, data) == blake3::Hash::from(raw) {
        Ok(())
    } else {
        Err(rejected())
    }
}

/// Constant-time verification of all 64 hex digits (32 bytes) of the composite host fingerprint.
pub fn verify_fingerprint(actual: &Blake3Digest, expected: &str) -> Result<()> {
    let normalized = expected.to_ascii_lowercase();
    let expected_digest = Blake3Digest::new(normalized).map_err(|_| rejected())?;
    let actual_bytes = actual.to_bytes()?;
    let expected_bytes = expected_digest.to_bytes()?;
    if blake3::Hash::from(actual_bytes) == blake3::Hash::from(expected_bytes) {
        Ok(())
    } else {
        Err(rejected())
    }
}

fn generate_kem() -> Result<(DecapsulationKey, Vec<u8>)> {
    let dk = DecapsulationKey::generate(&ML_KEM_768)
        .map_err(|_| failure("ML-KEM-768 key generation failed"))?;
    let ek = dk
        .encapsulation_key()
        .map_err(|_| failure("ML-KEM-768 encapsulation key failed"))?;
    let raw = ek
        .key_bytes()
        .map_err(|_| failure("ML-KEM-768 key bytes failed"))?;
    let bytes = raw.as_ref().to_vec();
    assert_eq!(bytes.len(), ML_KEM_768_EK_BYTES);
    Ok((dk, bytes))
}

struct Encapsulated {
    ek_raw: Vec<u8>,
    ct_raw: Vec<u8>,
    shared: Zeroizing<[u8; 32]>,
}

fn encapsulate_kem(kem_pub_b64: &str) -> Result<Encapsulated> {
    let ek_raw = STANDARD.decode(kem_pub_b64).map_err(|_| protocol())?;
    if ek_raw.len() != ML_KEM_768_EK_BYTES {
        return Err(rejected());
    }
    let ek = EncapsulationKey::new(&ML_KEM_768, &ek_raw).map_err(|_| rejected())?;
    let (ct, ss) = ek
        .encapsulate()
        .map_err(|_| failure("ML-KEM-768 encapsulate failed"))?;
    let ss_bytes: [u8; 32] = ss.as_ref().try_into().map_err(|_| rejected())?;
    assert_eq!(ct.as_ref().len(), ML_KEM_768_CT_BYTES);
    assert_eq!(ss_bytes.len(), ML_KEM_768_SS_BYTES);
    Ok(Encapsulated {
        ek_raw,
        ct_raw: ct.as_ref().to_vec(),
        shared: Zeroizing::new(ss_bytes),
    })
}

fn decapsulate_kem(
    dk: &DecapsulationKey,
    kem_ct_b64: &str,
) -> Result<(Vec<u8>, Zeroizing<[u8; 32]>)> {
    let ct_raw = STANDARD.decode(kem_ct_b64).map_err(|_| protocol())?;
    if ct_raw.len() != ML_KEM_768_CT_BYTES {
        return Err(rejected());
    }
    let ss = dk
        .decapsulate(Ciphertext::from(ct_raw.as_slice()))
        .map_err(|_| rejected())?;
    let ss_bytes: [u8; 32] = ss.as_ref().try_into().map_err(|_| rejected())?;
    assert_eq!(ss_bytes.len(), ML_KEM_768_SS_BYTES);
    Ok((ct_raw, Zeroizing::new(ss_bytes)))
}

/// What a controller wants to do with an authenticated Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionPurpose {
    /// Open a session with a pending or paired Node.
    Session,
    /// Tell a Node that it is revoked. The peer must prove the pairing that was revoked, and may
    /// run any build revision, because it can no longer be updated.
    RevocationNotice,
}

/// Controller-side admission parameters for a `kleya/core/1` handshake.
pub struct ControllerAdmission<'a> {
    /// Mutable binding persisted atomically on enrollment or lost-commit recovery.
    pub binding: &'a mut HostBinding,
    /// Where [`Self::binding`] is persisted.
    pub record: TrustRecord<'a>,
    /// What the session is for.
    pub purpose: AdmissionPurpose,
    /// Expected composite host fingerprint (required for pending `fingerprint` enrollment).
    pub fingerprint: Option<&'a str>,
    /// Optional compute provider sealer (required for pending `secret` enrollment).
    pub sealer: Option<&'a dyn ControllerSealer>,
    /// Local build revision announced on `kleya/core/1`.
    pub local_revision: &'a str,
    /// Whether mismatched remote revisions are explicitly allowed.
    pub allow_revision_mismatch: bool,
    /// Held while a pairing is stored on one side and perhaps not yet on the other.
    pub commitments: Commitments,
}

impl ControllerAdmission<'_> {
    /// A revoked Node is greeted only to be told so, and no other Node is greeted for that.
    fn admits_state(&self) -> bool {
        let revoked = self.binding.state == HostBindingState::Revoked;
        revoked == (self.purpose == AdmissionPurpose::RevocationNotice)
    }
}

/// Why a controller did not complete a `kleya/core/1` handshake with a matching Node.
#[derive(Debug)]
pub enum HandshakeFailure {
    /// The Node announced another build revision and nothing admits it.
    RevisionMismatch {
        /// Node that announced the revision.
        host_id: String,
        /// Revision of this controller.
        local: String,
        /// Revision the Node announced, or [`revision::UNKNOWN`].
        remote: String,
    },
    /// The connection was lost, or [`HANDSHAKE_WINDOW`] passed without an answer.
    Lost(Error),
    /// The peer did not prove that it is the bound Node, or this host could not check it.
    Refused(Error),
    /// The provider on this host did not seal the secret for a Node that is not paired yet. The
    /// Node was not asked.
    Unsealed {
        /// Node to pair with.
        host_id: String,
        /// Why the provider failed.
        source: Error,
    },
}

impl fmt::Display for HandshakeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RevisionMismatch {
                host_id,
                local,
                remote,
            } => write!(
                f,
                "kleyad on {host_id} runs revision {remote} and this host runs {local}; \
                 run: kleya node update {host_id}"
            ),
            Self::Lost(e) | Self::Refused(e) => e.fmt(f),
            Self::Unsealed { host_id, source } => write!(
                f,
                "this host could not prepare the pairing with Node '{host_id}': {source}"
            ),
        }
    }
}

impl From<Error> for HandshakeFailure {
    fn from(error: Error) -> Self {
        Self::Refused(error)
    }
}

impl From<HandshakeFailure> for Error {
    fn from(failure: HandshakeFailure) -> Self {
        match failure {
            HandshakeFailure::Lost(e)
            | HandshakeFailure::Refused(e)
            | HandshakeFailure::Unsealed { source: e, .. } => e,
            HandshakeFailure::RevisionMismatch { .. } => {
                Self::Io(io::Error::other(failure.to_string()))
            }
        }
    }
}

/// Sort a failed frame exchange: bytes that are no valid frame are the peer's refusal to follow
/// the protocol, and every other failure is that of the stream or its connection.
fn exchange_failure(error: Error) -> HandshakeFailure {
    match &error {
        Error::Io(e) if e.kind() != io::ErrorKind::InvalidData => HandshakeFailure::Lost(error),
        _ => HandshakeFailure::Refused(error),
    }
}

/// Send `frame` and read the answer within [`HANDSHAKE_WINDOW`].
async fn ask<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    ch: &mut CoreControl<W, R>,
    frame: &CoreFrame,
) -> std::result::Result<CoreFrame, HandshakeFailure> {
    let exchange = async {
        ch.send(frame).await?;
        ch.receive().await
    };
    match tokio::time::timeout(HANDSHAKE_WINDOW, exchange).await {
        Ok(answer) => answer.map_err(exchange_failure),
        Err(_) => Err(HandshakeFailure::Lost(expired())),
    }
}

/// Authenticated controller side of one `kleya/core/1` connection.
pub struct ControllerSession {
    /// Control stream, ready for the first request.
    pub control: CoreControl,
    /// Boot identifier from the Node's `Hello`.
    pub boot: String,
    /// Build revision the Node announced, or [`revision::UNKNOWN`].
    pub node_revision: String,
}

/// Boot identifier from the greeting of a Node, if it is the one `binding` names.
fn matching_boot(greeting: CoreFrame, binding: &HostBinding) -> Option<String> {
    greeting.validate().ok()?;
    match greeting {
        CoreFrame::Hello {
            host_id,
            nonce,
            boot,
        } if host_id == binding.host_id && nonce == binding.nonce => Some(boot),
        _ => None,
    }
}

/// Execute the controller side of the `kleya/core/1` handshake on an already-accepted
/// QUIC connection (`Ok(None)` if the dialer does not match this binding).
pub async fn controller_handshake(
    conn: &Connection,
    admission: &mut ControllerAdmission<'_>,
) -> std::result::Result<Option<ControllerSession>, HandshakeFailure> {
    let peer = conn.remote_id();
    let peer_id = IrohEndpointId::from_bytes(peer.as_bytes());
    if !admission.admits_state() {
        return Err(rejected().into());
    }
    if admission
        .binding
        .node_endpoint
        .as_ref()
        .is_some_and(|pinned| pinned != &peer_id)
    {
        return Ok(None);
    }
    let known = admission.binding.node_endpoint.as_ref() == Some(&peer_id);

    let hello = async {
        let mut ch = CoreControl::accept(conn).await?;
        let theirs = revision::receive(&mut ch.rx).await?;
        revision::send(&mut ch.tx, admission.local_revision).await?;
        let greeting = ch.receive().await;
        Ok::<_, Error>((ch, theirs, greeting))
    };
    let Ok(Ok((mut ch, theirs, greeting))) = tokio::time::timeout(HELLO_TIMEOUT, hello).await
    else {
        return Ok(None);
    };

    let boot = greeting
        .ok()
        .and_then(|g| matching_boot(g, admission.binding));
    let matched = boot.is_some();
    let any_revision = admission.allow_revision_mismatch
        || admission.purpose == AdmissionPurpose::RevocationNotice;
    match revision::verdict(
        theirs.as_deref(),
        admission.local_revision,
        known,
        matched,
        any_revision,
    ) {
        Verdict::Proceed | Verdict::Allowed => (),
        Verdict::Ignore => return Ok(None),
        Verdict::Refuse => {
            conn.close(
                revision::REFUSED.into(),
                admission.local_revision.as_bytes(),
            );
            return Err(HandshakeFailure::RevisionMismatch {
                host_id: admission.binding.host_id.clone(),
                local: admission.local_revision.to_owned(),
                remote: theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned()),
            });
        }
    }

    let channel_binding = export_channel_binding(conn)?.to_bytes()?;
    controller_verify_channel(peer, &channel_binding, &mut ch, admission).await?;
    Ok(Some(ControllerSession {
        control: ch,
        boot: boot.unwrap_or_default(),
        node_revision: theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned()),
    }))
}

/// What the controller chose for one handshake and checks the Node's proof against.
struct Challenged<'a> {
    peer: EndpointId,
    channel_binding: &'a [u8; 32],
    dk: DecapsulationKey,
    ek_raw: Vec<u8>,
    challenge: [u8; 32],
}

struct ReceivedProof {
    kem_ct: String,
    pqc_pub: String,
    pqc_sig: String,
    mode: CoreProofMode,
    tag: Blake3Digest,
}

async fn send_challenge_and_recv_proof<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    peer_id: &IrohEndpointId,
    ch: &mut CoreControl<W, R>,
    admission: &ControllerAdmission<'_>,
    ek_raw: &[u8],
    challenge: Blake3Digest,
) -> std::result::Result<(Option<Zeroizing<[u8; 32]>>, ReceivedProof), HandshakeFailure> {
    let (kms_secret, envelope) = if admission.binding.state == HostBindingState::Pending
        && admission.binding.enrollment == Enrollment::Secret
    {
        let sealer = admission.sealer.ok_or_else(rejected)?;
        let secret = Zeroizing::new(random_32()?);
        let ctx = SealContext {
            host_id: &admission.binding.host_id,
            nonce: admission.binding.nonce.as_str(),
            controller: admission.binding.controller.as_str(),
            node_endpoint: peer_id.as_str(),
        };
        let sealed = sealer.seal(&ctx, &secret).await;
        let ciphertext = sealed.map_err(|source| HandshakeFailure::Unsealed {
            host_id: admission.binding.host_id.clone(),
            source,
        })?;
        (Some(secret), Some(STANDARD.encode(ciphertext)))
    } else {
        (None, None)
    };

    let opening = CoreFrame::Challenge {
        kem_pub: STANDARD.encode(ek_raw),
        envelope,
        challenge,
    };
    let proof = ask(ch, &opening).await?;

    let CoreFrame::Proof {
        kem_ct,
        pqc_pub,
        pqc_sig,
        mode,
        tag,
    } = proof
    else {
        return Err(rejected().into());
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

fn verify_and_commit_controller_proof(
    sent: &Challenged<'_>,
    kms_secret: Option<&[u8; 32]>,
    proof: &ReceivedProof,
    admission: &mut ControllerAdmission<'_>,
) -> Result<Blake3Digest> {
    let peer = sent.peer;
    let (ct_raw, kem_ss) = decapsulate_kem(&sent.dk, &proof.kem_ct)?;
    let pqc_pub_raw = STANDARD.decode(&proof.pqc_pub).map_err(|_| protocol())?;
    let pqc_sig_raw = STANDARD.decode(&proof.pqc_sig).map_err(|_| protocol())?;
    if pqc_pub_raw.len() != ML_DSA_65_PUB_BYTES || pqc_sig_raw.len() != ML_DSA_65_SIG_BYTES {
        return Err(rejected());
    }

    let controller_ep = EndpointId::from_bytes(&admission.binding.controller.to_bytes()?)
        .map_err(|_| protocol())?;
    let nonce_bytes = admission.binding.nonce.to_bytes()?;
    let data = transcript(&TranscriptInput {
        nonce: &nonce_bytes,
        controller: controller_ep,
        node: peer,
        challenge: &sent.challenge,
        kem_pub: &sent.ek_raw,
        kem_ct: &ct_raw,
        node_pqc_pub: &pqc_pub_raw,
        channel_binding: sent.channel_binding,
    });
    pqc_verify(&pqc_pub_raw, &data, &pqc_sig_raw)?;
    let pqc_hash = pqc_digest(&pqc_pub_raw);

    let existing_pk = pairing_key_bytes(admission.binding)?;
    let (keys, persist) = match (admission.binding.state, existing_pk.as_ref(), proof.mode) {
        (HostBindingState::Pending, None, CoreProofMode::Pending) => {
            let keys = match admission.binding.enrollment {
                Enrollment::Fingerprint => {
                    let expected = admission.fingerprint.ok_or_else(rejected)?;
                    let actual = host_fingerprint(peer, &pqc_pub_raw);
                    verify_fingerprint(&actual, expected)?;
                    derive_handshake_keys(CORE_MANUAL_XOF_CONTEXT, None, &kem_ss, &data)
                }
                Enrollment::Secret => {
                    let secret = kms_secret.ok_or_else(rejected)?;
                    derive_handshake_keys(CORE_SECRET_XOF_CONTEXT, Some(secret), &kem_ss, &data)
                }
            };
            (keys, true)
        }
        // A revoked record gets here only for a notice, which needs the same proof as a session.
        (HostBindingState::Paired | HostBindingState::Revoked, Some(pk), CoreProofMode::Paired) => {
            if admission.binding.node_pqc.as_ref() != Some(&pqc_hash) {
                return Err(rejected());
            }
            (
                derive_handshake_keys(CORE_REKEY_XOF_CONTEXT, Some(pk), &kem_ss, &data),
                false,
            )
        }
        (HostBindingState::Paired, Some(_), CoreProofMode::Pending) => {
            if admission.binding.node_pqc.as_ref() != Some(&pqc_hash) {
                return Err(rejected());
            }
            (
                derive_handshake_keys(CORE_MANUAL_XOF_CONTEXT, None, &kem_ss, &data),
                true,
            )
        }
        _ => return Err(rejected()),
    };

    verify_tag(&keys.node_proof, &data, &proof.tag)?;
    if persist {
        let record = admission.record;
        record.commit(admission.binding, peer, &pqc_hash, &keys.pairing)?;
    }
    assert_ne!(admission.binding.state, HostBindingState::Pending);
    assert!(admission.admits_state());
    Ok(proof_tag(&keys.controller_ack, &data))
}

/// Run `Challenge` -> `Proof` -> `Commit` -> `Paired` on an already-greeted `CoreControl`.
/// `channel_binding` is the exporter value of the connection that carries `ch`.
pub async fn controller_verify_channel<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    peer: EndpointId,
    channel_binding: &[u8; 32],
    ch: &mut CoreControl<W, R>,
    admission: &mut ControllerAdmission<'_>,
) -> std::result::Result<(), HandshakeFailure> {
    let peer_id = IrohEndpointId::from_bytes(peer.as_bytes());
    if !admission.admits_state()
        || admission
            .binding
            .node_endpoint
            .as_ref()
            .is_some_and(|pinned| pinned != &peer_id)
    {
        return Err(rejected().into());
    }
    if admission.binding.state == HostBindingState::Pending
        && admission.binding.enrollment == Enrollment::Fingerprint
        && admission.fingerprint.is_none()
    {
        return Err(failure("fingerprint required to enroll pending host").into());
    }

    let (dk, ek_raw) = generate_kem()?;
    let sent = Challenged {
        peer,
        channel_binding,
        dk,
        ek_raw,
        challenge: random_32()?,
    };
    let challenge = Blake3Digest::from_bytes(&sent.challenge);
    let (kms_secret, proof) =
        send_challenge_and_recv_proof(&peer_id, ch, admission, &sent.ek_raw, challenge).await?;
    // Any other proof changes no record. The Node must hear of a pairing that this host has stored.
    let _pairing = (proof.mode == CoreProofMode::Pending).then(|| admission.commitments.begin());
    let ack_tag =
        verify_and_commit_controller_proof(&sent, kms_secret.as_deref(), &proof, admission)?;

    let commit = CoreFrame::Commit {
        method: admission.binding.enrollment,
        tag: ack_tag,
    };
    if !matches!(ask(ch, &commit).await?, CoreFrame::Paired) {
        return Err(rejected().into());
    }
    Ok(())
}

/// Execute the Node side of the `kleya/core/1` handshake on a connection with its controller
/// (outbound dial from Node or inbound dial from Controller).
///
/// The only opening accepted after the revision announcements is `CoreFrame::Challenge`.
pub async fn node_handshake(
    conn: &Connection,
    local: &HostIdentity,
    binding: &mut HostBinding,
    record: TrustRecord<'_>,
    boot: &str,
    local_revision: &str,
    opener: Option<&dyn EnrollOpener>,
) -> Result<CoreControl> {
    let remote = IrohEndpointId::from_bytes(conn.remote_id().as_bytes());
    let local_id = local.endpoint_id();
    if binding.controller != remote
        || binding.state == HostBindingState::Revoked
        || binding
            .node_endpoint
            .as_ref()
            .is_some_and(|pinned| pinned != &local_id)
    {
        return Err(rejected());
    }

    let hello_frame = CoreFrame::Hello {
        host_id: binding.host_id.clone(),
        nonce: binding.nonce.clone(),
        boot: boot.to_owned(),
    };
    hello_frame.validate()?;

    let opening = tokio::time::timeout(HELLO_TIMEOUT, async {
        let mut ch = CoreControl::open(conn).await?;
        revision::send(&mut ch.tx, local_revision).await?;
        ch.send(&hello_frame).await?;
        let _theirs = revision::receive(&mut ch.rx).await?.ok_or_else(protocol)?;
        let first = ch.rx.read_u8().await?;
        Ok::<_, Error>((ch, first))
    })
    .await
    .map_err(|_| expired())??;
    let (mut ch, first) = opening;

    let frame: CoreFrame =
        tokio::time::timeout(HANDSHAKE_WINDOW, read_frame_after(first, &mut ch.rx))
            .await
            .map_err(|_| expired())??;
    let channel_binding = export_channel_binding(conn)?.to_bytes()?;
    let first = NodeOpening {
        frame,
        channel_binding,
    };
    node_finish_handshake(ch, first, local, binding, record, opener).await
}

/// The controller's first frame and the exporter value of the connection it arrived on.
struct NodeOpening {
    frame: CoreFrame,
    channel_binding: [u8; 32],
}

#[allow(clippy::too_many_arguments)]
async fn derive_node_keys<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    ch: &mut CoreControl<W, R>,
    local: &HostIdentity,
    binding: &HostBinding,
    envelope: Option<&str>,
    kem_ss: &[u8; 32],
    data: &[u8],
    opener: Option<&dyn EnrollOpener>,
) -> Result<(HandshakeKeys, CoreProofMode)> {
    let existing_pk = pairing_key_bytes(binding)?;
    match (binding.state, existing_pk.as_ref(), envelope) {
        (HostBindingState::Pending, None, Some(env_b64)) => {
            if binding.enrollment != Enrollment::Secret {
                return Err(rejected());
            }
            let delivery_key = binding
                .delivery_key
                .as_deref()
                .ok_or_else(rejected)?
                .to_owned();
            let opener = opener.ok_or_else(rejected)?;
            let req = EnrollOpenRequest {
                protocol: ENROLL_PROVIDER_PROTOCOL_V1.into(),
                delivery_key,
                host_id: binding.host_id.clone(),
                nonce: binding.nonce.clone(),
                controller: binding.controller.clone(),
                node_endpoint: local.endpoint_id(),
                envelope_b64: env_b64.to_owned(),
            };
            let secret = match tokio::time::timeout(HANDSHAKE_WINDOW, opener.open(&req)).await {
                Ok(Ok(secret)) => secret,
                Ok(Err(e)) => {
                    let _ = ch
                        .send(&CoreFrame::Error {
                            code: CoreErrorCode::Unauthorized,
                            reason: "enrollment secret open failed".into(),
                        })
                        .await;
                    // The caller closes the connection, which would drop this refusal while it
                    // is on its way. The controller closes once it has it.
                    let _ = tokio::time::timeout(CLOSE_DRAIN_TIMEOUT, ch.receive()).await;
                    return Err(e);
                }
                Err(_) => return Err(expired()),
            };
            Ok((
                derive_handshake_keys(CORE_SECRET_XOF_CONTEXT, Some(&secret), kem_ss, data),
                CoreProofMode::Pending,
            ))
        }
        (HostBindingState::Pending, None, None) => Ok((
            derive_handshake_keys(CORE_MANUAL_XOF_CONTEXT, None, kem_ss, data),
            CoreProofMode::Pending,
        )),
        (HostBindingState::Paired, Some(pk), None) => {
            if binding.node_pqc.as_ref() != Some(&local.pqc_digest()) {
                return Err(rejected());
            }
            Ok((
                derive_handshake_keys(CORE_REKEY_XOF_CONTEXT, Some(pk), kem_ss, data),
                CoreProofMode::Paired,
            ))
        }
        _ => Err(rejected()),
    }
}

async fn node_finish_handshake<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    mut ch: CoreControl<W, R>,
    first: NodeOpening,
    local: &HostIdentity,
    binding: &mut HostBinding,
    record: TrustRecord<'_>,
    opener: Option<&dyn EnrollOpener>,
) -> Result<CoreControl<W, R>> {
    let CoreFrame::Challenge {
        kem_pub,
        envelope,
        challenge,
    } = first.frame
    else {
        return Err(protocol());
    };
    let enc = encapsulate_kem(&kem_pub)?;
    let challenge_raw = challenge.to_bytes()?;
    let nonce_bytes = binding.nonce.to_bytes()?;
    let controller_ep =
        EndpointId::from_bytes(&binding.controller.to_bytes()?).map_err(|_| protocol())?;
    let pqc_pub = local.pqc_public_bytes();
    let data = transcript(&TranscriptInput {
        nonce: &nonce_bytes,
        controller: controller_ep,
        node: local.iroh_id(),
        challenge: &challenge_raw,
        kem_pub: &enc.ek_raw,
        kem_ct: &enc.ct_raw,
        node_pqc_pub: pqc_pub,
        channel_binding: &first.channel_binding,
    });

    let (keys, mode) = derive_node_keys(
        &mut ch,
        local,
        binding,
        envelope.as_deref(),
        &enc.shared,
        &data,
        opener,
    )
    .await?;

    let sig = pqc_sign(&local.pqc, &data)?;
    let commit_frame = tokio::time::timeout(HANDSHAKE_WINDOW, async {
        ch.send(&CoreFrame::Proof {
            kem_ct: STANDARD.encode(&enc.ct_raw),
            pqc_pub: STANDARD.encode(pqc_pub),
            pqc_sig: STANDARD.encode(&sig),
            mode,
            tag: proof_tag(&keys.node_proof, &data),
        })
        .await?;
        ch.receive().await
    })
    .await
    .map_err(|_| expired())??;

    let CoreFrame::Commit { method, tag } = commit_frame else {
        return Err(protocol());
    };
    verify_tag(&keys.controller_ack, &data, &tag)?;
    if method != binding.enrollment {
        if method != Enrollment::Fingerprint {
            return Err(rejected());
        }
        record.switch_to_manual(binding)?;
    }
    if mode == CoreProofMode::Pending {
        record.commit(binding, local.iroh_id(), &local.pqc_digest(), &keys.pairing)?;
    }
    assert_eq!(binding.state, HostBindingState::Paired);
    tokio::time::timeout(HANDSHAKE_WINDOW, ch.send(&CoreFrame::Paired))
        .await
        .map_err(|_| expired())??;
    Ok(ch)
}

/// Re-export identity helper used by handshake tests and callers.
#[must_use]
pub fn pqc_public_digest(pqc_pub: &[u8]) -> Blake3Digest {
    identity::pqc_digest(pqc_pub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::TrustRecords;
    use crate::transport::{bind_endpoint, dial_alpn};
    use async_trait::async_trait;
    use kleya_core::{AlpnName, PluginName};
    use kleya_ipc::NodeKind;

    struct MockSealerOpener {
        xor_mask: u8,
    }

    #[async_trait]
    impl ControllerSealer for MockSealerOpener {
        async fn seal(&self, _ctx: &SealContext<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
            Ok(secret.iter().map(|b| b ^ self.xor_mask).collect())
        }
    }

    #[async_trait]
    impl EnrollOpener for MockSealerOpener {
        async fn open(&self, req: &EnrollOpenRequest) -> Result<Zeroizing<[u8; 32]>> {
            let raw = STANDARD.decode(&req.envelope_b64).map_err(|_| protocol())?;
            let plain: Vec<u8> = raw.iter().map(|b| b ^ self.xor_mask).collect();
            let arr: [u8; 32] = plain.as_slice().try_into().map_err(|_| protocol())?;
            Ok(Zeroizing::new(arr))
        }
    }

    /// [`controller_handshake`] with the error type of [`node_handshake`], to join the two.
    async fn admit(
        conn: &Connection,
        admission: &mut ControllerAdmission<'_>,
    ) -> Result<Option<ControllerSession>> {
        Ok(controller_handshake(conn, admission).await?)
    }

    async fn loopback_pair(
        ctrl_id: &HostIdentity,
        node_id: &HostIdentity,
    ) -> Result<(iroh::Endpoint, iroh::Endpoint, Connection, Connection)> {
        let alpn = AlpnName::core_v1();
        let server_ep = bind_endpoint(
            ctrl_id.transport.clone(),
            vec![alpn.as_bytes().to_vec()],
            true,
        )
        .await?;
        let client_ep = bind_endpoint(node_id.transport.clone(), vec![], true).await?;
        let mut addr = iroh::EndpointAddr::new(server_ep.id());
        for sock in server_ep.bound_sockets() {
            if sock.is_ipv4() {
                addr = addr.with_ip_addr(([127, 0, 0, 1], sock.port()).into());
            }
        }
        let (node_conn, ctrl_conn) = tokio::try_join!(dial_alpn(&client_ep, addr, &alpn), async {
            server_ep
                .accept()
                .await
                .ok_or_else(protocol)?
                .await
                .map_err(|_| protocol())
        })?;
        Ok((server_ep, client_ep, ctrl_conn, node_conn))
    }

    #[tokio::test]
    async fn secret_enrollment_and_paired_rekey_roundtrip() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let nonce = Blake3Digest::from_bytes(&random_32()?);

        let mut ctrl_binding = HostBinding {
            node_kind: NodeKind::AwsEc2,
            provider: PluginName::new("aws")?,
            scope: "012345678901/eu-west-1".into(),
            host_id: "i-01234567".into(),
            nonce: nonce.clone(),
            delivery_key: Some("arn:aws:kms:eu-west-1:012345678901:key/test".into()),
            controller: ctrl_id.endpoint_id(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Secret,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };
        let mut node_binding = ctrl_binding.clone();
        let ctrl_path = tmp.path().join("ctrl-binding.json");
        let node_path = tmp.path().join("node-binding.json");
        let mock = MockSealerOpener { xor_mask: 0xA5 };

        // 1. Initial secret enrollment
        let (_s1, _c1, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let mut admission = ControllerAdmission {
            binding: &mut ctrl_binding,
            record: records.at(&ctrl_path),
            purpose: AdmissionPurpose::Session,
            fingerprint: None,
            sealer: Some(&mock),
            local_revision: "rev123456789",
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        };
        let (ctrl_res, _) = tokio::try_join!(
            admit(&ctrl_conn, &mut admission),
            node_handshake(
                &node_conn,
                &node_id,
                &mut node_binding,
                records.at(&node_path),
                "boot-1",
                "rev123456789",
                Some(&mock),
            ),
        )?;
        assert!(ctrl_res.is_some());
        assert_eq!(ctrl_binding.state, HostBindingState::Paired);
        assert_eq!(node_binding.state, HostBindingState::Paired);
        assert_eq!(ctrl_binding.pairing_key, node_binding.pairing_key);
        assert_eq!(ctrl_binding.node_pqc, Some(node_id.pqc_digest()));

        // 2. Paired reconnect (no sealer/opener needed!)
        let (_s2, _c2, ctrl_conn2, node_conn2) = loopback_pair(&ctrl_id, &node_id).await?;
        let mut admission2 = ControllerAdmission {
            binding: &mut ctrl_binding,
            record: records.at(&ctrl_path),
            purpose: AdmissionPurpose::Session,
            fingerprint: None,
            sealer: None,
            local_revision: "rev123456789",
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        };
        let (ctrl_res2, _) = tokio::try_join!(
            admit(&ctrl_conn2, &mut admission2),
            node_handshake(
                &node_conn2,
                &node_id,
                &mut node_binding,
                records.at(&node_path),
                "boot-2",
                "rev123456789",
                None,
            ),
        )?;
        assert!(ctrl_res2.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn fingerprint_enrollment_rejects_wrong_fingerprint_and_accepts_right_one() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let nonce = Blake3Digest::from_bytes(&random_32()?);

        let base = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce,
            delivery_key: None,
            controller: ctrl_id.endpoint_id(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };

        // Wrong fingerprint rejected
        let mut cb = base.clone();
        let mut nb = base.clone();
        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let wrong_fp = "0".repeat(64);
        let bad_c_path = tmp.path().join("bad-c.json");
        let bad_n_path = tmp.path().join("bad-n.json");
        let mut bad_adm = ControllerAdmission {
            binding: &mut cb,
            record: records.at(&bad_c_path),
            purpose: AdmissionPurpose::Session,
            fingerprint: Some(&wrong_fp),
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        };
        let (c_res, _) = tokio::join!(
            admit(&ctrl_conn, &mut bad_adm),
            node_handshake(
                &node_conn,
                &node_id,
                &mut nb,
                records.at(&bad_n_path),
                "boot-1",
                "rev1",
                None,
            )
        );
        assert!(c_res.is_err());

        // Right fingerprint succeeds
        let mut cb2 = base.clone();
        let mut nb2 = base;
        let (_s2, _c2, ctrl_conn2, node_conn2) = loopback_pair(&ctrl_id, &node_id).await?;
        let right_fp = node_id.fingerprint();
        let good_c_path = tmp.path().join("good-c.json");
        let good_n_path = tmp.path().join("good-n.json");
        let mut good_adm = ControllerAdmission {
            binding: &mut cb2,
            record: records.at(&good_c_path),
            purpose: AdmissionPurpose::Session,
            fingerprint: Some(right_fp.as_str()),
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        };
        let (c_ok, _) = tokio::try_join!(
            admit(&ctrl_conn2, &mut good_adm),
            node_handshake(
                &node_conn2,
                &node_id,
                &mut nb2,
                records.at(&good_n_path),
                "boot-1",
                "rev1",
                None,
            )
        )?;
        assert!(c_ok.is_some());
        assert_eq!(cb2.state, HostBindingState::Paired);
        Ok(())
    }

    #[tokio::test]
    async fn lost_commit_recovery_rotates_pairing_key_only_for_matching_pqc_pin() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let nonce = Blake3Digest::from_bytes(&random_32()?);

        // Controller already persisted Paired (commit was lost in transit), Node still Pending
        let old_pk = Blake3Digest::from_bytes(&[0x11; 32]);
        let mut ctrl_binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-lost".into(),
            nonce: nonce.clone(),
            delivery_key: None,
            controller: ctrl_id.endpoint_id(),
            node_endpoint: Some(node_id.endpoint_id()),
            node_pqc: Some(node_id.pqc_digest()),
            pairing_key: Some(old_pk.clone()),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        };
        let mut node_binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-lost".into(),
            nonce,
            delivery_key: None,
            controller: ctrl_id.endpoint_id(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };

        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let ctrl_rec_path = tmp.path().join("ctrl-recover.json");
        let node_rec_path = tmp.path().join("node-recover.json");
        let mut admission = ControllerAdmission {
            binding: &mut ctrl_binding,
            record: records.at(&ctrl_rec_path),
            purpose: AdmissionPurpose::Session,
            fingerprint: None,
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        };
        let (c_res, _) = tokio::try_join!(
            admit(&ctrl_conn, &mut admission),
            node_handshake(
                &node_conn,
                &node_id,
                &mut node_binding,
                records.at(&node_rec_path),
                "boot-rec",
                "rev1",
                None,
            )
        )?;
        assert!(c_res.is_some());
        assert_eq!(node_binding.state, HostBindingState::Paired);
        assert_eq!(ctrl_binding.pairing_key, node_binding.pairing_key);
        assert_ne!(ctrl_binding.pairing_key, Some(old_pk));
        Ok(())
    }

    const REV: &str = "rev1";

    /// Matching `paired` records of one controller and one Node.
    fn paired_bindings(ctrl: &HostIdentity, node: &HostIdentity) -> Result<HostBinding> {
        Ok(HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&random_32()?),
            delivery_key: None,
            controller: ctrl.endpoint_id(),
            node_endpoint: Some(node.endpoint_id()),
            node_pqc: Some(node.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&random_32()?)),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        })
    }

    fn pending(paired: &HostBinding) -> HostBinding {
        HostBinding {
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            state: HostBindingState::Pending,
            ..paired.clone()
        }
    }

    fn admission<'a>(
        binding: &'a mut HostBinding,
        record: TrustRecord<'a>,
        fingerprint: Option<&'a str>,
    ) -> ControllerAdmission<'a> {
        ControllerAdmission {
            binding,
            record,
            purpose: AdmissionPurpose::Session,
            fingerprint,
            sealer: None,
            local_revision: REV,
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        }
    }

    #[test]
    fn transcript_length_is_fixed_and_covers_the_channel_binding() -> Result<()> {
        let node = HostIdentity::generate_ephemeral()?;
        let build = |channel_binding: &[u8; 32]| {
            transcript(&TranscriptInput {
                nonce: &[1; 32],
                controller: node.iroh_id(),
                node: node.iroh_id(),
                challenge: &[2; 32],
                kem_pub: &[3; ML_KEM_768_EK_BYTES],
                kem_ct: &[4; ML_KEM_768_CT_BYTES],
                node_pqc_pub: node.pqc_public_bytes(),
                channel_binding,
            })
        };
        let one = build(&[5; 32]);
        let two = build(&[6; 32]);
        assert_eq!(one.len(), 4_439);
        assert_eq!(two.len(), 4_439);
        assert_ne!(one, two);
        assert_eq!(one[..4_407], two[..4_407]);
        Ok(())
    }

    #[tokio::test]
    async fn node_refuses_every_opening_but_a_challenge() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let path = tmp.path().join("binding.json");
        let mut binding = paired_bindings(&ctrl_id, &node_id)?;
        identity::save_host_binding(&binding, &path)?;
        let before = std::fs::read(&path)?;

        let mut park = Vec::new();
        write_frame(&mut park, &CoreFrame::Park).await?;
        let openings: [&[u8]; 3] = [&[0xFF], &[0xFF, 0x4B, 0x55, 0x01], &park];
        for opening in openings {
            let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
            let controller = async {
                let mut ch = CoreControl::accept(&ctrl_conn).await?;
                revision::receive(&mut ch.rx).await?;
                revision::send(&mut ch.tx, REV).await?;
                assert!(matches!(ch.receive().await?, CoreFrame::Hello { .. }));
                tokio::io::AsyncWriteExt::write_all(&mut ch.tx, opening).await?;
                Ok::<_, Error>(ch)
            };
            let node = node_handshake(
                &node_conn,
                &node_id,
                &mut binding,
                records.at(&path),
                "boot-1",
                REV,
                None,
            );
            let (sent, answered) = tokio::join!(controller, node);
            assert!(sent.is_ok());
            assert!(answered.is_err(), "accepted {opening:?}");
            assert_eq!(std::fs::read(&path)?, before);
        }
        Ok(())
    }

    /// Copy the control stream the Node opens on `node_side` to `controller_side`, both ways,
    /// until either connection ends. The caller holds both transport identities.
    async fn pass_between(node_side: Connection, controller_side: Connection) {
        let copied = async {
            let (mut n_tx, mut n_rx) = node_side.accept_bi().await.map_err(|_| protocol())?;
            let (mut c_tx, mut c_rx) = controller_side.open_bi().await.map_err(|_| protocol())?;
            tokio::select! {
                r = tokio::io::copy(&mut n_rx, &mut c_tx) => r?,
                r = tokio::io::copy(&mut c_rx, &mut n_tx) => r?,
            };
            Ok::<_, Error>(())
        };
        let _ = copied.await;
        node_side.close(0u32.into(), b"done");
        controller_side.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn handshake_passed_between_two_connections_fails_on_both_ends() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let paired = paired_bindings(&ctrl_id, &node_id)?;
        let fingerprint = node_id.fingerprint().to_string();
        for (name, start) in [("paired", paired.clone()), ("pending", pending(&paired))] {
            let ctrl_path = tmp.path().join(format!("{name}-ctrl.json"));
            let node_path = tmp.path().join(format!("{name}-node.json"));
            let (mut cb, mut nb) = (start.clone(), start.clone());

            // The party in the middle holds both transport identities, so each leg ends at a
            // connection that names the expected peer.
            let (_s1, _c1, middle_node, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
            let (_s2, _c2, ctrl_conn, middle_ctrl) = loopback_pair(&ctrl_id, &node_id).await?;
            let middle = tokio::spawn(pass_between(middle_node, middle_ctrl));
            let mut adm = admission(&mut cb, records.at(&ctrl_path), Some(&fingerprint));
            let controller = async {
                let result = controller_handshake(&ctrl_conn, &mut adm).await;
                ctrl_conn.close(0u32.into(), b"over");
                result
            };
            let node = node_handshake(
                &node_conn,
                &node_id,
                &mut nb,
                records.at(&node_path),
                "b",
                REV,
                None,
            );
            let (c_res, n_res) = tokio::join!(controller, node);
            assert!(matches!(c_res, Err(HandshakeFailure::Refused(_))), "{name}");
            assert!(n_res.is_err(), "{name}");
            assert_eq!((&cb, &nb), (&start, &start));
            assert!(!ctrl_path.exists() && !node_path.exists());
            let _ = middle.await;

            // The same records complete the handshake on one connection.
            let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
            let mut adm = admission(&mut cb, records.at(&ctrl_path), Some(&fingerprint));
            let (c_ok, _) = tokio::try_join!(
                admit(&ctrl_conn, &mut adm),
                node_handshake(
                    &node_conn,
                    &node_id,
                    &mut nb,
                    records.at(&node_path),
                    "b",
                    REV,
                    None
                ),
            )?;
            assert_eq!(c_ok.map(|s| s.node_revision).as_deref(), Some(REV));
            assert_eq!(cb.pairing_key, nb.pairing_key);
        }
        Ok(())
    }

    #[tokio::test]
    async fn another_revision_is_refused_by_name_and_admitted_on_request() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let path = tmp.path().join("binding.json");
        for allow in [false, true] {
            let mut cb = paired_bindings(&ctrl_id, &node_id)?;
            let mut nb = cb.clone();
            let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
            let mut adm = admission(&mut cb, records.at(&path), None);
            adm.allow_revision_mismatch = allow;
            let (c_res, n_res) = tokio::join!(
                controller_handshake(&ctrl_conn, &mut adm),
                node_handshake(
                    &node_conn,
                    &node_id,
                    &mut nb,
                    records.at(&path),
                    "b",
                    "rev0",
                    None
                ),
            );
            assert_eq!(n_res.is_ok(), allow);
            match c_res {
                Ok(Some(session)) if allow => assert_eq!(session.node_revision, "rev0"),
                Err(e @ HandshakeFailure::RevisionMismatch { .. }) if !allow => {
                    let text = e.to_string();
                    assert!(text.contains("rev0") && text.contains(REV), "{text}");
                    assert!(text.contains("kleya node update box-1"), "{text}");
                }
                other => panic!("unexpected result with allow={allow}: {:?}", other.err()),
            }
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn silence_is_a_lost_connection_and_a_wrong_proof_is_refused() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let path = tmp.path().join("binding.json");
        let mut binding = paired_bindings(&ctrl_id, &node_id)?;

        for answer in [
            None,
            Some(CoreFrame::Park),
            Some(CoreFrame::Proof {
                kem_ct: STANDARD.encode([7; ML_KEM_768_CT_BYTES]),
                pqc_pub: STANDARD.encode(node_id.pqc_public_bytes()),
                pqc_sig: STANDARD.encode([8; ML_DSA_65_SIG_BYTES]),
                mode: CoreProofMode::Paired,
                tag: Blake3Digest::from_bytes(&[9; 32]),
            }),
        ] {
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            let (rx, tx) = tokio::io::split(ours);
            let mut ch = CoreControl { tx, rx };
            let (rx, tx) = tokio::io::split(theirs);
            let mut peer = CoreControl { tx, rx };
            let silent = answer.is_none();
            let started = tokio::time::Instant::now();
            let node = async {
                let opening = peer.receive().await?;
                assert!(matches!(opening, CoreFrame::Challenge { .. }));
                if let Some(frame) = &answer {
                    peer.send(frame).await?;
                }
                Ok::<_, Error>(peer)
            };
            let mut adm = admission(&mut binding, records.at(&path), None);
            let controller =
                controller_verify_channel(node_id.iroh_id(), &[5; 32], &mut ch, &mut adm);
            let (result, _peer) = tokio::join!(controller, node);
            if silent {
                assert!(matches!(result, Err(HandshakeFailure::Lost(_))));
                assert_eq!(started.elapsed(), HANDSHAKE_WINDOW);
            } else {
                assert!(matches!(result, Err(HandshakeFailure::Refused(_))));
            }
            assert!(!path.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn closed_stream_after_the_challenge_is_a_lost_connection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let path = tmp.path().join("binding.json");
        let mut binding = paired_bindings(&ctrl_id, &node_id)?;
        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let hello = CoreFrame::Hello {
            host_id: binding.host_id.clone(),
            nonce: binding.nonce.clone(),
            boot: "b".into(),
        };
        let node = async {
            let mut ch = CoreControl::open(&node_conn).await?;
            revision::send(&mut ch.tx, REV).await?;
            ch.send(&hello).await?;
            revision::receive(&mut ch.rx).await?;
            assert!(matches!(ch.receive().await?, CoreFrame::Challenge { .. }));
            node_conn.close(0u32.into(), b"cut");
            Ok::<_, Error>(())
        };
        let mut adm = admission(&mut binding, records.at(&path), None);
        let (result, sent) = tokio::join!(controller_handshake(&ctrl_conn, &mut adm), node);
        sent?;
        assert!(matches!(result, Err(HandshakeFailure::Lost(_))));
        Ok(())
    }

    struct FailingOpener;

    #[async_trait]
    impl EnrollOpener for FailingOpener {
        async fn open(&self, _req: &EnrollOpenRequest) -> Result<Zeroizing<[u8; 32]>> {
            Err(failure("no key"))
        }
    }

    #[tokio::test]
    async fn refused_enrollment_secret_reaches_the_controller_as_a_refusal() -> Result<()> {
        const RUNS: usize = 20;
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let path = tmp.path().join("binding.json");
        let mut binding = pending(&paired_bindings(&ctrl_id, &node_id)?);
        binding.enrollment = Enrollment::Secret;
        binding.delivery_key = Some("test-key".into());
        for _ in 0..RUNS {
            let (mut cb, mut nb) = (binding.clone(), binding.clone());
            let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
            let sealer = MockSealerOpener { xor_mask: 1 };
            let mut adm = admission(&mut cb, records.at(&path), None);
            adm.sealer = Some(&sealer);
            let controller = async {
                let result = controller_handshake(&ctrl_conn, &mut adm).await;
                ctrl_conn.close(0u32.into(), b"over");
                result
            };
            let opener: Option<&dyn EnrollOpener> = Some(&FailingOpener);
            let node = async {
                let result = node_handshake(
                    &node_conn,
                    &node_id,
                    &mut nb,
                    records.at(&path),
                    "b",
                    REV,
                    opener,
                )
                .await;
                node_conn.close(0u32.into(), b"rejected");
                result
            };
            let (c_res, n_res) = tokio::join!(controller, node);
            assert!(matches!(c_res, Err(HandshakeFailure::Refused(_))));
            assert!(n_res.is_err());
        }
        Ok(())
    }

    struct FailingSealer;

    #[async_trait]
    impl ControllerSealer for FailingSealer {
        async fn seal(&self, _ctx: &SealContext<'_>, _secret: &[u8; 32]) -> Result<Vec<u8>> {
            Err(Error::PluginFailed {
                plugin: "aws".into(),
                code: "enrollment-seal".into(),
                message: "no credentials".into(),
            })
        }
    }

    /// The Node has refused nothing: this host could not ask it.
    #[tokio::test]
    async fn a_provider_that_seals_no_secret_is_not_called_a_refusal_of_the_node() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let mut cb = pending(&paired_bindings(&ctrl_id, &node_id)?);
        cb.enrollment = Enrollment::Secret;
        cb.delivery_key = Some("test-key".into());
        let mut nb = cb.clone();
        let host_id = cb.host_id.clone();
        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let ctrl_path = tmp.path().join("ctrl.json");
        let mut adm = admission(&mut cb, records.at(&ctrl_path), None);
        adm.sealer = Some(&FailingSealer);
        let controller = async {
            let result = controller_handshake(&ctrl_conn, &mut adm).await;
            ctrl_conn.close(0u32.into(), b"over");
            result
        };
        let node_path = tmp.path().join("node.json");
        let record = records.at(&node_path);
        let node = node_handshake(&node_conn, &node_id, &mut nb, record, "b", REV, None);
        let (c_res, n_res) = tokio::join!(controller, node);
        let Err(failure @ HandshakeFailure::Unsealed { .. }) = c_res else {
            return Err(failure("the controller does not name the provider"));
        };
        assert_eq!(
            failure.to_string(),
            format!(
                "this host could not prepare the pairing with Node '{host_id}': \
                 plugin aws failed (enrollment-seal): no credentials"
            )
        );
        assert!(n_res.is_err() && !ctrl_path.exists() && !node_path.exists());
        Ok(())
    }

    /// Greet a Node that holds `node` with the controller's record `ctrl` for a notice, and
    /// return whether the Node was admitted, with the state of the record afterwards.
    async fn give_notice(
        ctrl: &HostBinding,
        node: &HostBinding,
        node_revision: &str,
        ids: (&HostIdentity, &HostIdentity),
    ) -> Result<(bool, HostBindingState)> {
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let (ctrl_path, node_path) = (tmp.path().join("ctrl"), tmp.path().join("node"));
        let (mut ctrl, mut node) = (ctrl.clone(), node.clone());
        let fingerprint = ids.1.fingerprint();
        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(ids.0, ids.1).await?;
        let mut admission = admission(
            &mut ctrl,
            records.at(&ctrl_path),
            Some(fingerprint.as_str()),
        );
        admission.purpose = AdmissionPurpose::RevocationNotice;
        let record = records.at(&node_path);
        let greeting = async {
            let greeted = admit(&ctrl_conn, &mut admission).await;
            if !matches!(greeted, Ok(Some(_))) {
                ctrl_conn.close(1u32.into(), b"rejected");
            }
            greeted
        };
        let proof = node_handshake(
            &node_conn,
            ids.1,
            &mut node,
            record,
            "b",
            node_revision,
            None,
        );
        let (greeted, _) = tokio::join!(greeting, proof);
        assert!(!ctrl_path.exists(), "a notice must not write the record");
        Ok((matches!(greeted, Ok(Some(_))), ctrl.state))
    }

    #[tokio::test]
    async fn notice_needs_a_revoked_record_and_the_pairing_that_was_revoked() -> Result<()> {
        let ctrl_id = HostIdentity::generate_ephemeral()?;
        let node_id = HostIdentity::generate_ephemeral()?;
        let ids = (&ctrl_id, &node_id);
        let paired = paired_bindings(&ctrl_id, &node_id)?;
        let mut revoked = paired.clone();
        revoked.state = HostBindingState::Revoked;
        let mut other_key = paired.clone();
        other_key.pairing_key = Some(Blake3Digest::from_bytes(&[9; 32]));

        for (ctrl, node, revision, admitted) in [
            (&revoked, &paired, REV, true),
            // A revoked Node cannot be updated, so its revision does not matter.
            (&revoked, &paired, "rev-other", true),
            (&revoked, &pending(&paired), REV, false),
            (&revoked, &other_key, REV, false),
            (&paired, &paired, REV, false),
        ] {
            let outcome = give_notice(ctrl, node, revision, ids).await?;
            assert_eq!(
                outcome,
                (admitted, ctrl.state),
                "{:?} {revision}",
                node.state
            );
        }

        // A session is never opened with a revoked record, whatever the Node proves.
        let tmp = tempfile::tempdir()?;
        let records = TrustRecords::default();
        let path = tmp.path().join("ctrl");
        let (_s, _c, ctrl_conn, _node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let mut session = admission(&mut revoked, records.at(&path), None);
        assert!(admit(&ctrl_conn, &mut session).await.is_err());
        Ok(())
    }
}

//! Post-quantum `kleya/core/1` enrollment and reconnect handshake (`Challenge` -> `Proof`
//! -> `Commit` -> `Paired`) using ephemeral `ML-KEM-768`, durable `ML-DSA-65`, and
//! two-tier `BLAKE3-XOF` key schedules.

use crate::{
    enroll_helper::{ControllerSealer, EnrollOpener, SealContext},
    identity::{
        self, commit_binding_pqc, host_fingerprint, pairing_key_bytes, pqc_digest, pqc_sign,
        pqc_verify, random_32, switch_binding_to_manual, HostIdentity, ML_DSA_65_PUB_BYTES,
        ML_DSA_65_SIG_BYTES, ML_KEM_768_CT_BYTES, ML_KEM_768_EK_BYTES, ML_KEM_768_SS_BYTES,
    },
    revision::{self, Verdict},
    storage::failure,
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
use std::{path::Path, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use zeroize::Zeroizing;

/// Frozen 4-byte self-update magic prefix (`FF 4B 55 01`).
pub const UPDATE_MAGIC: [u8; 4] = [0xFF, b'K', b'U', 1];

/// Domain prefix for the canonical `kleya/core/1` enrollment transcript.
pub const TRANSCRIPT_DOMAIN: &[u8] = b"kleya/core-enroll/1";

/// Exact byte length of the length-prefixed canonical transcript:
/// 8 length prefixes (4 bytes each) + domain (19) + 4x32B fields + EK + CT + ML-DSA-65 pub.
pub const TRANSCRIPT_BYTES: usize = 8 * 4
    + TRANSCRIPT_DOMAIN.len()
    + 32 * 4
    + ML_KEM_768_EK_BYTES
    + ML_KEM_768_CT_BYTES
    + ML_DSA_65_PUB_BYTES;

const _: () = assert!(TRANSCRIPT_DOMAIN.len() == 19);
const _: () = assert!(TRANSCRIPT_BYTES == 4403);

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
}

/// Build the 4-byte BE length-prefixed canonical transcript over all 8 fields.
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

/// Controller-side admission parameters for a `kleya/core/1` handshake.
pub struct ControllerAdmission<'a> {
    /// Mutable binding persisted atomically on enrollment or lost-commit recovery.
    pub binding: &'a mut HostBinding,
    /// On-disk path for atomic persistence of [`Self::binding`].
    pub binding_path: &'a Path,
    /// Expected composite host fingerprint (required for pending `fingerprint` enrollment).
    pub fingerprint: Option<&'a str>,
    /// Optional compute provider sealer (required for pending `secret` enrollment).
    pub sealer: Option<&'a dyn ControllerSealer>,
    /// Local build revision announced on `kleya/core/1`.
    pub local_revision: &'a str,
    /// Whether mismatched remote revisions are explicitly allowed.
    pub allow_revision_mismatch: bool,
}

/// Result of a Node greeting its controller over `kleya/core/1`.
pub enum Greeted<W = SendStream, R = RecvStream> {
    /// Mutually authenticated `kleya/core/1` control session.
    Session(CoreControl<W, R>),
    /// Controller sent the frozen `FF 4B 55 01` self-update prefix; nothing was committed.
    Update(CoreControl<W, R>),
}

/// Execute the controller side of the `kleya/core/1` handshake on an already-accepted
/// QUIC connection (`Ok(None)` if the dialer does not match this binding).
pub async fn controller_handshake(
    conn: &Connection,
    admission: &mut ControllerAdmission<'_>,
) -> Result<Option<(CoreControl, String)>> {
    let peer = conn.remote_id();
    let peer_id = IrohEndpointId::from_bytes(peer.as_bytes());
    if admission.binding.state == HostBindingState::Revoked {
        return Err(rejected());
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

    let boot = match &greeting {
        Ok(
            frame @ CoreFrame::Hello {
                host_id,
                nonce,
                boot,
            },
        ) if frame.validate().is_ok()
            && *host_id == admission.binding.host_id
            && *nonce == admission.binding.nonce =>
        {
            Some(boot.clone())
        }
        _ => None,
    };
    let matched = boot.is_some();
    match revision::verdict(
        theirs.as_deref(),
        admission.local_revision,
        known,
        matched,
        admission.allow_revision_mismatch,
    ) {
        Verdict::Proceed | Verdict::Allowed => (),
        Verdict::Ignore => return Ok(None),
        Verdict::Refuse => {
            conn.close(
                revision::REFUSED.into(),
                admission.local_revision.as_bytes(),
            );
            return Err(failure("remote kleyad revision mismatch"));
        }
    }

    controller_verify_channel(peer, &mut ch, admission).await?;
    Ok(Some((ch, boot.unwrap_or_default())))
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
) -> Result<(Option<Zeroizing<[u8; 32]>>, ReceivedProof)> {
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
        let ciphertext = sealer.seal(&ctx, &secret).await?;
        (Some(secret), Some(STANDARD.encode(ciphertext)))
    } else {
        (None, None)
    };

    let proof = tokio::time::timeout(HANDSHAKE_WINDOW, async {
        ch.send(&CoreFrame::Challenge {
            kem_pub: STANDARD.encode(ek_raw),
            envelope,
            challenge,
        })
        .await?;
        ch.receive().await
    })
    .await
    .map_err(|_| expired())??;

    let CoreFrame::Proof {
        kem_ct,
        pqc_pub,
        pqc_sig,
        mode,
        tag,
    } = proof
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

fn verify_and_commit_controller_proof(
    peer: EndpointId,
    dk: &DecapsulationKey,
    ek_raw: &[u8],
    challenge_raw: &[u8; 32],
    kms_secret: Option<&[u8; 32]>,
    proof: &ReceivedProof,
    admission: &mut ControllerAdmission<'_>,
) -> Result<Blake3Digest> {
    let (ct_raw, kem_ss) = decapsulate_kem(dk, &proof.kem_ct)?;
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
        challenge: challenge_raw,
        kem_pub: ek_raw,
        kem_ct: &ct_raw,
        node_pqc_pub: &pqc_pub_raw,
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
        (HostBindingState::Paired, Some(pk), CoreProofMode::Paired) => {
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
        commit_binding_pqc(
            admission.binding,
            admission.binding_path,
            peer,
            &pqc_hash,
            &keys.pairing,
        )?;
    }
    assert_eq!(admission.binding.state, HostBindingState::Paired);
    Ok(proof_tag(&keys.controller_ack, &data))
}

/// Run `Challenge` -> `Proof` -> `Commit` -> `Paired` on an already-greeted `CoreControl`.
pub async fn controller_verify_channel<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    peer: EndpointId,
    ch: &mut CoreControl<W, R>,
    admission: &mut ControllerAdmission<'_>,
) -> Result<()> {
    let peer_id = IrohEndpointId::from_bytes(peer.as_bytes());
    if admission.binding.state == HostBindingState::Revoked
        || admission
            .binding
            .node_endpoint
            .as_ref()
            .is_some_and(|pinned| pinned != &peer_id)
    {
        return Err(rejected());
    }
    if admission.binding.state == HostBindingState::Pending
        && admission.binding.enrollment == Enrollment::Fingerprint
        && admission.fingerprint.is_none()
    {
        return Err(failure("fingerprint required to enroll pending host"));
    }

    let (dk, ek_raw) = generate_kem()?;
    let challenge_raw = random_32()?;
    let challenge = Blake3Digest::from_bytes(&challenge_raw);
    let (kms_secret, proof) =
        send_challenge_and_recv_proof(&peer_id, ch, admission, &ek_raw, challenge).await?;
    let ack_tag = verify_and_commit_controller_proof(
        peer,
        &dk,
        &ek_raw,
        &challenge_raw,
        kms_secret.as_deref(),
        &proof,
        admission,
    )?;

    let finish = tokio::time::timeout(HANDSHAKE_WINDOW, async {
        ch.send(&CoreFrame::Commit {
            method: admission.binding.enrollment,
            tag: ack_tag,
        })
        .await?;
        ch.receive().await
    })
    .await
    .map_err(|_| expired())??;
    if !matches!(finish, CoreFrame::Paired) {
        return Err(rejected());
    }
    Ok(())
}

/// Execute the Node side of the `kleya/core/1` handshake on a connection with its controller
/// (outbound dial from Node or inbound dial from Controller). Detects the frozen `FF 4B 55 01`
/// self-update prefix before frame parsing.
pub async fn node_handshake(
    conn: &Connection,
    local: &HostIdentity,
    binding: &mut HostBinding,
    binding_path: &Path,
    boot: &str,
    local_revision: &str,
    opener: Option<&dyn EnrollOpener>,
) -> Result<Greeted> {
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

    if first == UPDATE_MAGIC[0] {
        let rest = tokio::time::timeout(HELLO_TIMEOUT, async {
            let mut buf = [0u8; 3];
            ch.rx.read_exact(&mut buf).await.map_err(|_| protocol())?;
            Ok::<_, Error>(buf)
        })
        .await
        .map_err(|_| expired())??;
        if rest != UPDATE_MAGIC[1..] {
            return Err(protocol());
        }
        return Ok(Greeted::Update(ch));
    }

    let frame: CoreFrame =
        tokio::time::timeout(HANDSHAKE_WINDOW, read_frame_after(first, &mut ch.rx))
            .await
            .map_err(|_| expired())??;
    node_finish_handshake(ch, frame, local, binding, binding_path, opener).await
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
    first_frame: CoreFrame,
    local: &HostIdentity,
    binding: &mut HostBinding,
    binding_path: &Path,
    opener: Option<&dyn EnrollOpener>,
) -> Result<Greeted<W, R>> {
    let CoreFrame::Challenge {
        kem_pub,
        envelope,
        challenge,
    } = first_frame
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
        switch_binding_to_manual(binding, binding_path)?;
    }
    if mode == CoreProofMode::Pending {
        commit_binding_pqc(
            binding,
            binding_path,
            local.iroh_id(),
            &local.pqc_digest(),
            &keys.pairing,
        )?;
    }
    assert_eq!(binding.state, HostBindingState::Paired);
    tokio::time::timeout(HANDSHAKE_WINDOW, ch.send(&CoreFrame::Paired))
        .await
        .map_err(|_| expired())??;
    Ok(Greeted::Session(ch))
}

/// Re-export identity helper used by handshake tests and callers.
#[must_use]
pub fn pqc_public_digest(pqc_pub: &[u8]) -> Blake3Digest {
    identity::pqc_digest(pqc_pub)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        };
        let mut node_binding = ctrl_binding.clone();
        let ctrl_path = tmp.path().join("ctrl-binding.json");
        let node_path = tmp.path().join("node-binding.json");
        let mock = MockSealerOpener { xor_mask: 0xA5 };

        // 1. Initial secret enrollment
        let (_s1, _c1, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let mut admission = ControllerAdmission {
            binding: &mut ctrl_binding,
            binding_path: &ctrl_path,
            fingerprint: None,
            sealer: Some(&mock),
            local_revision: "rev123456789",
            allow_revision_mismatch: false,
        };
        let (ctrl_res, node_res) = tokio::try_join!(
            controller_handshake(&ctrl_conn, &mut admission),
            node_handshake(
                &node_conn,
                &node_id,
                &mut node_binding,
                &node_path,
                "boot-1",
                "rev123456789",
                Some(&mock),
            ),
        )?;
        assert!(ctrl_res.is_some());
        assert!(matches!(node_res, Greeted::Session(_)));
        assert_eq!(ctrl_binding.state, HostBindingState::Paired);
        assert_eq!(node_binding.state, HostBindingState::Paired);
        assert_eq!(ctrl_binding.pairing_key, node_binding.pairing_key);
        assert_eq!(ctrl_binding.node_pqc, Some(node_id.pqc_digest()));

        // 2. Paired reconnect (no sealer/opener needed!)
        let (_s2, _c2, ctrl_conn2, node_conn2) = loopback_pair(&ctrl_id, &node_id).await?;
        let mut admission2 = ControllerAdmission {
            binding: &mut ctrl_binding,
            binding_path: &ctrl_path,
            fingerprint: None,
            sealer: None,
            local_revision: "rev123456789",
            allow_revision_mismatch: false,
        };
        let (ctrl_res2, node_res2) = tokio::try_join!(
            controller_handshake(&ctrl_conn2, &mut admission2),
            node_handshake(
                &node_conn2,
                &node_id,
                &mut node_binding,
                &node_path,
                "boot-2",
                "rev123456789",
                None,
            ),
        )?;
        assert!(ctrl_res2.is_some());
        assert!(matches!(node_res2, Greeted::Session(_)));
        Ok(())
    }

    #[tokio::test]
    async fn fingerprint_enrollment_rejects_wrong_fingerprint_and_accepts_right_one() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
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
            binding_path: &bad_c_path,
            fingerprint: Some(&wrong_fp),
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
        };
        let (c_res, _) = tokio::join!(
            controller_handshake(&ctrl_conn, &mut bad_adm),
            node_handshake(
                &node_conn,
                &node_id,
                &mut nb,
                &bad_n_path,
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
            binding_path: &good_c_path,
            fingerprint: Some(right_fp.as_str()),
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
        };
        let (c_ok, n_ok) = tokio::try_join!(
            controller_handshake(&ctrl_conn2, &mut good_adm),
            node_handshake(
                &node_conn2,
                &node_id,
                &mut nb2,
                &good_n_path,
                "boot-1",
                "rev1",
                None,
            )
        )?;
        assert!(c_ok.is_some());
        assert!(matches!(n_ok, Greeted::Session(_)));
        assert_eq!(cb2.state, HostBindingState::Paired);
        Ok(())
    }

    #[tokio::test]
    async fn lost_commit_recovery_rotates_pairing_key_only_for_matching_pqc_pin() -> Result<()> {
        let tmp = tempfile::tempdir()?;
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
        };

        let (_s, _c, ctrl_conn, node_conn) = loopback_pair(&ctrl_id, &node_id).await?;
        let ctrl_rec_path = tmp.path().join("ctrl-recover.json");
        let node_rec_path = tmp.path().join("node-recover.json");
        let mut admission = ControllerAdmission {
            binding: &mut ctrl_binding,
            binding_path: &ctrl_rec_path,
            fingerprint: None,
            sealer: None,
            local_revision: "rev1",
            allow_revision_mismatch: false,
        };
        let (c_res, n_res) = tokio::try_join!(
            controller_handshake(&ctrl_conn, &mut admission),
            node_handshake(
                &node_conn,
                &node_id,
                &mut node_binding,
                &node_rec_path,
                "boot-rec",
                "rev1",
                None,
            )
        )?;
        assert!(c_res.is_some());
        assert!(matches!(n_res, Greeted::Session(_)));
        assert_eq!(node_binding.state, HostBindingState::Paired);
        assert_eq!(ctrl_binding.pairing_key, node_binding.pairing_key);
        assert_ne!(ctrl_binding.pairing_key, Some(old_pk));
        Ok(())
    }
}

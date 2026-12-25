//! `kleya/space/1` end-to-end post-quantum inner peer tunnel.
//!
//! `kleyad` bridges each QUIC stream 1:1 onto `kleyad-streams.sock`; everything this
//! module writes is opaque ciphertext to `kleyad`.
//!
//! Handshake (on the first bidirectional stream, `stream_id = 0`):
//! 1. Dialer → listener: [`WireHello`]
//!    `(revision, nonce_a, mlkem768_encaps_key_a, SpaceGrant_a, key_id_a)`.
//! 2. Listener verifies `SpaceGrant_a` against the root key, `SpaceId`, revocations, expiry, and
//!    the `kleyad`-reported peer `EndpointId`, encapsulates `(ct_b, ss_pq)`, and replies with
//!    [`WireHelloReply`] `(revision, nonce_b, ct_b, SpaceGrant_b, key_id_b)`. Both sides stop here
//!    and read the access record if they hold different key generations.
//! 3. Both sides hash a length-prefixed transcript that includes the 32-byte TLS exporter
//!    `channel_binding` and expand 128 bytes of `BLAKE3-XOF` keyed by `k_wire_psk`
//!    over `(ss_pq, transcript)` into `(k_a2b, k_b2a, k_confirm_a, k_confirm_b)`.
//! 4. Dialer sends [`WireConfirm`] (keyed `BLAKE3` MAC + hybrid `mldsa65-ed25519`
//!    signature by its grant's member key); the listener verifies and replies with its own.
//!
//! After the handshake every stream carries `ChaCha20-Poly1305` frames under per-stream keys
//! `blake3::keyed_hash(k_dir, stream_id_le)` with 12-byte big-endian counter nonces and a
//! trailing authenticated empty frame, so truncated streams fail closed.

use crate::{
    access::CurrentAccess,
    limits::{
        HANDSHAKE_FRAME_BYTES_MAX, SNAPSHOT_STREAM_FRAME_BYTES, STREAM_REPLAY_WINDOW_MAX,
        WIRE_FRAME_BYTES_MAX, WIRE_REVISION,
    },
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use space_core::{
    crypto::{
        canonical_cbor, derive_stream_key, frame_nonce, mlkem768_encapsulate, open_aead,
        random_bytes, seal_aead, verify_hybrid_signature, verify_space_grant, HybridSigningKeyPair,
        MlKem768KeyPair, SpaceDomainKeys,
    },
    limits::{
        AEAD_KEY_BYTES, AEAD_TAG_BYTES, BLAKE3_DIGEST_BYTES, CHUNK_MAX_BYTES,
        CONTROL_FRAME_BYTES_MAX, FETCH_CHUNKS_MAX_BATCH, SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    },
    model::{
        Blake3Digest, ControlFrame, HybridSignature, HybridSigningPublicKey, IrohEndpointId, KeyId,
        SpaceGrant, SpaceId,
    },
    progress::Progress,
    Result, SpaceError,
};
use std::{
    borrow::Borrow,
    collections::BTreeSet,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf};
use zeroize::Zeroizing;

/// Stream role tag reserved for the bidirectional control stream (`stream_id = 0`).
pub const ROLE_CONTROL: u8 = 0x00;
/// Stream role tag: requester asks for up to 1,024 chunks by `BLAKE3` digest.
pub const ROLE_FETCH_CHUNKS: u8 = 0x01;
/// Response frame tag: one length-framed zstd-compressed chunk (or a miss marker).
pub const ROLE_CHUNK_DATA: u8 = 0x02;
/// Stream role tag: requester asks for one sealed `.snap` object by digest.
pub const ROLE_FETCH_SNAPSHOT: u8 = 0x03;

const WIRE_AAD_PREFIX: &[u8; 14] = b"kleya/space/1\0";
const STREAM_AAD_BYTES: usize = 14 + 1 + 8;
const TRANSCRIPT_DOMAIN: &[u8] = b"kleya/space/1";
const CONFIRM_TAG_DIALER: &str = "space-wire-confirm-a";
const CONFIRM_TAG_LISTENER: &str = "space-wire-confirm-b";
const STREAM_HEADER_BYTES: usize = 9;
const CHUNK_FOUND: u8 = 1;
const CHUNK_MISSING: u8 = 0;
const REVISION_BYTES_MAX: usize = 64;
const ZSTD_LEVEL: i32 = 1;

/// Dialer greeting carried in plaintext CBOR on the first bridged stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireHello {
    /// Dialer daemon wire revision.
    pub revision: String,
    /// Fresh 32-byte dialer nonce.
    pub nonce: Blake3Digest,
    /// Base64 of the dialer's ephemeral 1,184-byte `ML-KEM-768` encapsulation key.
    pub encaps_key_b64: String,
    /// Root-signed grant naming the dialer's endpoint and member key.
    pub grant: SpaceGrant,
    /// Key generation that the dialer holds.
    pub key_id: KeyId,
}

/// Listener reply carried in plaintext CBOR on the first bridged stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireHelloReply {
    /// Listener daemon wire revision.
    pub revision: String,
    /// Fresh 32-byte listener nonce.
    pub nonce: Blake3Digest,
    /// Base64 of the 1,088-byte `ML-KEM-768` ciphertext.
    pub ciphertext_b64: String,
    /// Root-signed grant naming the listener's endpoint and member key.
    pub grant: SpaceGrant,
    /// Key generation that the listener holds.
    pub key_id: KeyId,
}

/// Key-confirmation message proving possession of the derived keys and the member key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireConfirm {
    /// `blake3::keyed_hash(k_confirm_*, transcript)`.
    pub mac: Blake3Digest,
    /// Hybrid signature over the transcript digest by the grant's member key.
    pub signature: HybridSignature,
}

/// Local authority required to run the handshake for one Space.
pub struct PeerAuth {
    /// Space identity both peers must share.
    pub space_id: SpaceId,
    /// Root verifying key (`BLAKE3` digest equals `space_id`).
    pub root_public_key: HybridSigningPublicKey,
    /// This daemon's root-signed grant.
    pub grant: SpaceGrant,
    /// This daemon's ephemeral member signing key (matches `grant.member_public_key`).
    pub signer: Arc<HybridSigningKeyPair>,
    /// Derived domain subkeys (supplies `k_wire_psk`).
    pub keys: Arc<SpaceDomainKeys>,
    /// Revocations and generation as they are now, also after this authority was made.
    pub access: Arc<CurrentAccess>,
}

/// Directional session keys and the authenticated peer grant after a successful handshake.
pub struct SessionCrypto {
    send_root: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    recv_root: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    /// Verified peer grant.
    pub peer_grant: SpaceGrant,
    /// Key generation that both sides held when the session was opened.
    key_id: KeyId,
    access: Arc<CurrentAccess>,
}

impl SessionCrypto {
    /// Wrap `writer` with this side's sealing key and authenticated `(role, stream_id)` AAD.
    pub fn sealer<W: AsyncWrite + Unpin>(
        &self,
        writer: W,
        role: u8,
        stream_id: u64,
    ) -> SealedWriter<W> {
        SealedWriter::new(
            writer,
            derive_stream_key(&self.send_root, stream_id),
            role,
            stream_id,
        )
    }

    /// Wrap `reader` with the peer's sealing key and authenticated `(role, stream_id)` AAD.
    pub fn opener<R: AsyncRead + Unpin>(
        &self,
        reader: R,
        role: u8,
        stream_id: u64,
    ) -> SealedReader<R> {
        SealedReader::new(
            reader,
            derive_stream_key(&self.recv_root, stream_id),
            role,
            stream_id,
        )
    }

    /// Fail unless both grants are unexpired at `now_unix`, no revocation ends the peer's, and
    /// this host still holds the generation with which the session was opened.
    pub fn check_valid_at(&self, local_grant_expires_at: u64, now_unix: u64) -> Result<()> {
        let expires_at = local_grant_expires_at.min(self.peer_grant.expires_at);
        if now_unix >= expires_at {
            return Err(SpaceError::GrantExpired {
                expires_at,
                now: now_unix,
            });
        }
        self.access.check_peer(&self.peer_grant, &self.key_id)
    }

    /// Whether [`SessionCrypto::check_valid_at`] passes.
    #[must_use]
    pub fn is_valid_at(&self, local_grant_expires_at: u64, now_unix: u64) -> bool {
        self.check_valid_at(local_grant_expires_at, now_unix)
            .is_ok()
    }

    /// Authenticated peer endpoint (`peer_grant.member`).
    #[must_use]
    pub const fn peer(&self) -> &IrohEndpointId {
        &self.peer_grant.member
    }
}

fn stream_aad(role: u8, stream_id: u64) -> [u8; STREAM_AAD_BYTES] {
    let mut aad = [0u8; STREAM_AAD_BYTES];
    aad[..14].copy_from_slice(WIRE_AAD_PREFIX);
    aad[14] = role;
    aad[15..23].copy_from_slice(&stream_id.to_le_bytes());
    aad
}

fn wire_err(reason: impl Into<String>) -> SpaceError {
    SpaceError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        reason.into(),
    ))
}

/// Write one 4-byte big-endian length-prefixed frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > WIRE_FRAME_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "wire frame",
            bytes: payload.len(),
            max: WIRE_FRAME_BYTES_MAX,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| wire_err("wire frame length overflow"))?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one length-prefixed frame bounded by `max`, returning `Ok(None)` on clean EOF
/// at a frame boundary.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    debug_assert!(max <= WIRE_FRAME_BYTES_MAX);
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(SpaceError::Io(e)),
    }
    let len = usize::try_from(u32::from_be_bytes(len_buf))
        .map_err(|_| wire_err("wire frame length overflow"))?;
    if len > max {
        return Err(SpaceError::PayloadTooLarge {
            kind: "wire frame",
            bytes: len,
            max,
        });
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

async fn write_cbor<W: AsyncWrite + Unpin, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let bytes = canonical_cbor(value)?;
    if bytes.len() > HANDSHAKE_FRAME_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "handshake frame",
            bytes: bytes.len(),
            max: HANDSHAKE_FRAME_BYTES_MAX,
        });
    }
    write_frame(writer, &bytes).await
}

async fn read_cbor<R: AsyncRead + Unpin, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    let bytes = read_frame(reader, HANDSHAKE_FRAME_BYTES_MAX)
        .await?
        .ok_or_else(|| wire_err("peer closed stream during handshake"))?;
    ciborium::from_reader(bytes.as_slice()).map_err(|e| SpaceError::Serialization {
        reason: format!("invalid handshake frame: {e}"),
    })
}

/// `ChaCha20-Poly1305` frame writer with sequential counter nonces and authenticated EOF.
pub struct SealedWriter<W> {
    inner: W,
    key: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    aad: [u8; STREAM_AAD_BYTES],
    counter: u64,
    finished: bool,
    /// Whether a frame was perhaps written only in part. Nothing can follow it.
    is_cut: bool,
}

impl<W: AsyncWrite + Unpin> SealedWriter<W> {
    fn new(inner: W, key: Zeroizing<[u8; AEAD_KEY_BYTES]>, role: u8, stream_id: u64) -> Self {
        Self {
            inner,
            key,
            aad: stream_aad(role, stream_id),
            counter: 0,
            finished: false,
            is_cut: false,
        }
    }

    async fn seal_and_write(&mut self, plaintext: &[u8]) -> Result<()> {
        if self.finished {
            return Err(wire_err("sealed stream already finished"));
        }
        if self.is_cut {
            return Err(wire_err("an earlier frame was not written to its end"));
        }
        let nonce = frame_nonce(self.counter);
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| wire_err("frame counter exhausted"))?;
        let sealed = seal_aead(&self.key, &nonce, &self.aad, plaintext)?;
        // It stays so if this fails, or if the caller does not wait for its end.
        self.is_cut = true;
        write_frame(&mut self.inner, &sealed).await?;
        self.is_cut = false;
        Ok(())
    }

    /// Seal and send one non-empty plaintext frame.
    pub async fn send(&mut self, plaintext: &[u8]) -> Result<()> {
        if plaintext.is_empty() {
            return Err(wire_err(
                "empty plaintext is reserved for authenticated EOF",
            ));
        }
        self.seal_and_write(plaintext).await
    }

    /// Send the authenticated empty EOF frame and shut down the write direction.
    pub async fn finish(&mut self) -> Result<()> {
        self.seal_and_write(&[]).await?;
        self.finished = true;
        self.inner.shutdown().await?;
        Ok(())
    }
}

/// `ChaCha20-Poly1305` frame reader enforcing counter order and authenticated EOF.
pub struct SealedReader<R> {
    inner: R,
    key: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    aad: [u8; STREAM_AAD_BYTES],
    counter: u64,
    done: bool,
}

impl<R: AsyncRead + Unpin> SealedReader<R> {
    fn new(inner: R, key: Zeroizing<[u8; AEAD_KEY_BYTES]>, role: u8, stream_id: u64) -> Self {
        Self {
            inner,
            key,
            aad: stream_aad(role, stream_id),
            counter: 0,
            done: false,
        }
    }

    /// Receive the next plaintext frame (`<= max_plain` bytes), returning `Ok(None)` after the
    /// authenticated EOF frame. A transport EOF before that frame is a truncation error.
    pub async fn recv(&mut self, max_plain: usize) -> Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        let sealed_max = max_plain
            .saturating_add(AEAD_TAG_BYTES)
            .min(WIRE_FRAME_BYTES_MAX);
        let sealed = read_frame(&mut self.inner, sealed_max)
            .await?
            .ok_or_else(|| wire_err("sealed stream truncated before authenticated EOF"))?;
        let nonce = frame_nonce(self.counter);
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| wire_err("frame counter exhausted"))?;
        let plaintext = open_aead(&self.key, &nonce, &self.aad, &sealed)?;
        if plaintext.is_empty() {
            self.done = true;
            return Ok(None);
        }
        Ok(Some(plaintext))
    }
}

fn push_field(out: &mut Vec<u8>, field: &[u8]) -> Result<()> {
    let len = u32::try_from(field.len()).map_err(|_| wire_err("transcript field too long"))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(field);
    Ok(())
}

fn transcript(
    space_id: &SpaceId,
    hello: &WireHello,
    reply: &WireHelloReply,
    mlkem768_encaps_key_a: &[u8],
    mlkem768_ct_b: &[u8],
    channel_binding: &[u8; 32],
) -> Result<Blake3Digest> {
    let grant_a = canonical_cbor(&hello.grant)?;
    let grant_b = canonical_cbor(&reply.grant)?;
    let space_id_hex = space_id.to_hex();
    let mut bytes = Vec::with_capacity(grant_a.len() + grant_b.len() + 4096);
    for field in [
        TRANSCRIPT_DOMAIN,
        space_id_hex.as_bytes(),
        hello.revision.as_bytes(),
        reply.revision.as_bytes(),
        hello.nonce.as_bytes(),
        reply.nonce.as_bytes(),
        mlkem768_encaps_key_a,
        mlkem768_ct_b,
        &grant_a,
        &grant_b,
        channel_binding,
        hello.key_id.as_bytes(),
        reply.key_id.as_bytes(),
    ] {
        push_field(&mut bytes, field)?;
    }
    Ok(Blake3Digest::hash(&bytes))
}

fn check_channel_binding(channel_binding: &[u8; 32]) -> Result<()> {
    if channel_binding == &[0u8; 32] {
        return Err(SpaceError::Unauthorized {
            reason: "kleya/space/1 channel_binding must not be all-zero".into(),
        });
    }
    Ok(())
}

fn check_revision(revision: &str) -> Result<()> {
    if revision.is_empty()
        || revision.len() > REVISION_BYTES_MAX
        || !revision.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(wire_err("invalid peer wire revision"));
    }
    Ok(())
}

/// Verify a peer grant: root signature, `SpaceId`, revocations, expiry, and the
/// `kleyad`-reported endpoint.
pub fn check_peer_grant(
    auth: &PeerAuth,
    grant: &SpaceGrant,
    expected_peer: &IrohEndpointId,
    now_unix: u64,
) -> Result<()> {
    let (id, root) = (&auth.space_id, &auth.root_public_key);
    verify_space_grant(grant, id, root, &auth.access.revocations()?, now_unix)?;
    if grant.member != *expected_peer {
        return Err(SpaceError::Unauthorized {
            reason: "peer SpaceGrant.member does not match the authenticated transport endpoint"
                .into(),
        });
    }
    Ok(())
}

/// Fail unless the peer holds the same key generation. If it does not, either side may have
/// missed an access record, so this one reads it at once.
fn check_generation(auth: &PeerAuth, theirs: &KeyId) -> Result<()> {
    if auth.keys.key_id != *theirs {
        auth.access.suggest_read();
    }
    auth.access.check_peer(&auth.grant, theirs)
}

fn confirm(
    key: &[u8; AEAD_KEY_BYTES],
    signer: &HybridSigningKeyPair,
    tag: &str,
    transcript: &Blake3Digest,
) -> Result<WireConfirm> {
    let mac = Blake3Digest::from_bytes(*blake3::keyed_hash(key, transcript.as_bytes()).as_bytes());
    let signature = signer.sign_record(tag, transcript.as_bytes())?;
    Ok(WireConfirm { mac, signature })
}

fn verify_confirm(
    msg: &WireConfirm,
    key: &[u8; AEAD_KEY_BYTES],
    peer_key: &HybridSigningPublicKey,
    tag: &str,
    transcript: &Blake3Digest,
) -> Result<()> {
    let expected = blake3::keyed_hash(key, transcript.as_bytes());
    // `blake3::Hash` equality is constant-time.
    if expected != blake3::Hash::from(*msg.mac.as_bytes()) {
        return Err(SpaceError::Unauthorized {
            reason: "kleya/space/1 key confirmation MAC mismatch".into(),
        });
    }
    verify_hybrid_signature(peer_key, tag, transcript.as_bytes(), &msg.signature)
}

/// Run the dialer side of the handshake on the first bridged bidirectional stream.
pub async fn dialer_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    auth: &PeerAuth,
    expected_peer: &IrohEndpointId,
    channel_binding: &[u8; 32],
    now_unix: u64,
) -> Result<SessionCrypto> {
    check_channel_binding(channel_binding)?;
    check_peer_grant(auth, &auth.grant, &auth.grant.member, now_unix)?;
    let kem = MlKem768KeyPair::generate()?;
    let hello = WireHello {
        revision: WIRE_REVISION.to_owned(),
        nonce: Blake3Digest::from_bytes(random_bytes()?),
        encaps_key_b64: kem.encapsulation_key_b64(),
        grant: auth.grant.clone(),
        key_id: auth.keys.key_id,
    };
    write_cbor(stream, &hello).await?;
    let reply: WireHelloReply = read_cbor(stream).await?;
    check_revision(&reply.revision)?;
    check_peer_grant(auth, &reply.grant, expected_peer, now_unix)?;
    check_generation(auth, &reply.key_id)?;
    let ct = B64
        .decode(&reply.ciphertext_b64)
        .map_err(|_| wire_err("invalid ML-KEM-768 ciphertext encoding"))?;
    let ss = kem.decapsulate(&ct)?;
    let th = transcript(
        &auth.space_id,
        &hello,
        &reply,
        kem.encapsulation_key_bytes(),
        &ct,
        channel_binding,
    )?;
    let keys = auth.keys.derive_wire_session_keys(&ss, &th);

    write_cbor(
        stream,
        &confirm(&keys.k_confirm_a, &auth.signer, CONFIRM_TAG_DIALER, &th)?,
    )
    .await?;
    let theirs: WireConfirm = read_cbor(stream).await?;
    verify_confirm(
        &theirs,
        &keys.k_confirm_b,
        &reply.grant.member_public_key,
        CONFIRM_TAG_LISTENER,
        &th,
    )?;
    Ok(SessionCrypto {
        send_root: Zeroizing::new(*keys.k_a2b_aead),
        recv_root: Zeroizing::new(*keys.k_b2a_aead),
        peer_grant: reply.grant,
        key_id: auth.keys.key_id,
        access: Arc::clone(&auth.access),
    })
}

/// Run the listener side of the handshake on the first bridged bidirectional stream.
pub async fn listener_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    auth: &PeerAuth,
    expected_peer: &IrohEndpointId,
    channel_binding: &[u8; 32],
    now_unix: u64,
) -> Result<SessionCrypto> {
    check_channel_binding(channel_binding)?;
    check_peer_grant(auth, &auth.grant, &auth.grant.member, now_unix)?;
    let hello: WireHello = read_cbor(stream).await?;
    check_revision(&hello.revision)?;
    check_peer_grant(auth, &hello.grant, expected_peer, now_unix)?;
    let ek = B64
        .decode(&hello.encaps_key_b64)
        .map_err(|_| wire_err("invalid ML-KEM-768 encapsulation key encoding"))?;
    let (ct, ss) = mlkem768_encapsulate(&ek)?;
    let reply = WireHelloReply {
        revision: WIRE_REVISION.to_owned(),
        nonce: Blake3Digest::from_bytes(random_bytes()?),
        ciphertext_b64: B64.encode(&ct),
        grant: auth.grant.clone(),
        key_id: auth.keys.key_id,
    };
    // Sent before the generations are compared, so that the dialer learns of a difference too.
    write_cbor(stream, &reply).await?;
    check_generation(auth, &hello.key_id)?;
    let th = transcript(&auth.space_id, &hello, &reply, &ek, &ct, channel_binding)?;
    let keys = auth.keys.derive_wire_session_keys(&ss, &th);

    let theirs: WireConfirm = read_cbor(stream).await?;
    verify_confirm(
        &theirs,
        &keys.k_confirm_a,
        &hello.grant.member_public_key,
        CONFIRM_TAG_DIALER,
        &th,
    )?;
    write_cbor(
        stream,
        &confirm(&keys.k_confirm_b, &auth.signer, CONFIRM_TAG_LISTENER, &th)?,
    )
    .await?;
    Ok(SessionCrypto {
        send_root: Zeroizing::new(*keys.k_b2a_aead),
        recv_root: Zeroizing::new(*keys.k_a2b_aead),
        peer_grant: hello.grant,
        key_id: auth.keys.key_id,
        access: Arc::clone(&auth.access),
    })
}

/// Encode a [`ControlFrame`] for the sealed control stream (`<= 64 KiB`).
pub fn encode_control(frame: &ControlFrame) -> Result<Vec<u8>> {
    frame.validate()?;
    let bytes = canonical_cbor(frame)?;
    if bytes.len() > CONTROL_FRAME_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "control frame",
            bytes: bytes.len(),
            max: CONTROL_FRAME_BYTES_MAX,
        });
    }
    Ok(bytes)
}

/// Decode and validate a [`ControlFrame`] from the sealed control stream.
pub fn decode_control(bytes: &[u8]) -> Result<ControlFrame> {
    let frame: ControlFrame =
        ciborium::from_reader(bytes).map_err(|e| SpaceError::Serialization {
            reason: format!("invalid control frame: {e}"),
        })?;
    frame.validate()?;
    Ok(frame)
}

/// Plaintext stream header: `role (1 B) || stream_id (u64 little-endian)`.
fn stream_header(role: u8, stream_id: u64) -> [u8; STREAM_HEADER_BYTES] {
    let mut out = [0u8; STREAM_HEADER_BYTES];
    out[0] = role;
    out[1..].copy_from_slice(&stream_id.to_le_bytes());
    out
}

/// Reader that reports the arrival of bytes.
struct Watched<R, P> {
    inner: R,
    progress: P,
}

impl<R: AsyncRead + Unpin, P: Borrow<Progress> + Unpin> AsyncRead for Watched<R, P> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.progress.borrow().advanced();
        }
        read
    }
}

/// The replies of a peer to a request for chunks, one for each of them.
pub struct ChunkReplies<S, P> {
    opener: SealedReader<Watched<ReadHalf<S>, P>>,
    /// Chunks that the peer has not said anything about.
    open: BTreeSet<Blake3Digest>,
}

impl<S: AsyncRead + AsyncWrite + Unpin, P: Borrow<Progress> + Unpin> ChunkReplies<S, P> {
    /// Ask for `digests` over a freshly opened bridged stream. Every arrival of bytes is reported
    /// to `progress`.
    pub async fn request(
        stream: S,
        crypto: &SessionCrypto,
        stream_id: u64,
        digests: &[Blake3Digest],
        progress: P,
    ) -> Result<Self> {
        if digests.is_empty() || digests.len() > FETCH_CHUNKS_MAX_BATCH || stream_id == 0 {
            return Err(SpaceError::Validation {
                reason: format!("FETCH_CHUNKS requires 1..={FETCH_CHUNKS_MAX_BATCH} digests"),
            });
        }
        let (rd, mut wr) = tokio::io::split(stream);
        wr.write_all(&stream_header(ROLE_FETCH_CHUNKS, stream_id))
            .await?;
        let mut sealer = crypto.sealer(wr, ROLE_FETCH_CHUNKS, stream_id);
        let mut request = Vec::with_capacity(digests.len() * BLAKE3_DIGEST_BYTES);
        for d in digests {
            request.extend_from_slice(d.as_bytes());
        }
        sealer.send(&request).await?;
        sealer.finish().await?;
        let watched = Watched {
            inner: rd,
            progress,
        };
        Ok(Self {
            opener: crypto.opener(watched, ROLE_FETCH_CHUNKS, stream_id),
            open: digests.iter().copied().collect(),
        })
    }

    /// Wait for the next reply: a chunk, verified, or that the peer does not have it. Returns
    /// `None` when the peer has said something about every chunk.
    pub async fn next(&mut self) -> Result<Option<(Blake3Digest, Option<Vec<u8>>)>> {
        let Some(frame) = self.opener.recv(CHUNK_MAX_BYTES + 1024).await? else {
            if self.open.is_empty() {
                return Ok(None);
            }
            return Err(wire_err(
                "peer left out a chunk without saying that it lacks it",
            ));
        };
        let (digest, data) = parse_chunk_frame(&frame)?;
        if !self.open.remove(&digest) {
            return Err(wire_err("peer returned an unrequested or duplicate chunk"));
        }
        let actual = data.as_ref().map(|plain| Blake3Digest::hash(plain));
        if let Some(actual) = actual.filter(|actual| *actual != digest) {
            return Err(SpaceError::IntegrityMismatch {
                expected: digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(Some((digest, data)))
    }
}

/// Request chunks over a freshly opened bridged stream and verify every returned chunk.
///
/// Returns verified `(digest, plaintext)` pairs for chunks the peer held; misses are omitted.
/// Every arrival of bytes is reported to `progress`.
pub async fn request_chunks<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    crypto: &SessionCrypto,
    stream_id: u64,
    digests: &[Blake3Digest],
    progress: &Progress,
) -> Result<Vec<(Blake3Digest, Vec<u8>)>> {
    let mut replies = ChunkReplies::request(stream, crypto, stream_id, digests, progress).await?;
    let mut out = Vec::new();
    while let Some((digest, data)) = replies.next().await? {
        out.extend(data.map(|plain| (digest, plain)));
    }
    Ok(out)
}

fn parse_chunk_frame(frame: &[u8]) -> Result<(Blake3Digest, Option<Vec<u8>>)> {
    if frame.len() < 2 + BLAKE3_DIGEST_BYTES || frame[0] != ROLE_CHUNK_DATA {
        return Err(wire_err("malformed CHUNK_DATA frame"));
    }
    let mut raw = [0u8; BLAKE3_DIGEST_BYTES];
    raw.copy_from_slice(&frame[1..=BLAKE3_DIGEST_BYTES]);
    let digest = Blake3Digest::from_bytes(raw);
    match frame[1 + BLAKE3_DIGEST_BYTES] {
        CHUNK_MISSING => Ok((digest, None)),
        CHUNK_FOUND => {
            let plain = zstd::bulk::decompress(&frame[2 + BLAKE3_DIGEST_BYTES..], CHUNK_MAX_BYTES)
                .map_err(|e| SpaceError::Compression {
                    reason: format!("CHUNK_DATA decompression failed: {e}"),
                })?;
            Ok((digest, Some(plain)))
        }
        _ => Err(wire_err("unknown CHUNK_DATA status")),
    }
}

/// Request one sealed `.snap` object by digest and verify `BLAKE3(bytes) == digest`.
pub async fn request_snapshot<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    crypto: &SessionCrypto,
    stream_id: u64,
    digest: &Blake3Digest,
) -> Result<Option<Vec<u8>>> {
    if stream_id == 0 {
        return Err(wire_err("stream_id 0 is reserved for the control stream"));
    }
    let (rd, mut wr) = tokio::io::split(stream);
    wr.write_all(&stream_header(ROLE_FETCH_SNAPSHOT, stream_id))
        .await?;
    let mut sealer = crypto.sealer(wr, ROLE_FETCH_SNAPSHOT, stream_id);
    sealer.send(digest.as_bytes()).await?;
    sealer.finish().await?;

    let mut opener = crypto.opener(rd, ROLE_FETCH_SNAPSHOT, stream_id);
    let status = opener
        .recv(1)
        .await?
        .ok_or_else(|| wire_err("FETCH_SNAPSHOT reply missing status"))?;
    if status.as_slice() == [CHUNK_MISSING] {
        if opener.recv(1).await?.is_some() {
            return Err(wire_err("unexpected data after snapshot miss"));
        }
        return Ok(None);
    }
    if status.as_slice() != [CHUNK_FOUND] {
        return Err(wire_err("unknown FETCH_SNAPSHOT status"));
    }
    let mut bytes = Vec::new();
    while let Some(part) = opener.recv(SNAPSHOT_STREAM_FRAME_BYTES).await? {
        if bytes.len() + part.len() > SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "snapshot stream",
                bytes: bytes.len() + part.len(),
                max: SNAPSHOT_DECOMPRESSED_BYTES_MAX,
            });
        }
        bytes.extend_from_slice(&part);
    }
    let actual = Blake3Digest::hash(&bytes);
    if actual != *digest {
        return Err(SpaceError::IntegrityMismatch {
            expected: digest.to_hex(),
            actual: actual.to_hex(),
        });
    }
    Ok(Some(bytes))
}

/// Content served to authenticated peers on `FETCH_CHUNKS` / `FETCH_SNAPSHOT` streams.
#[async_trait::async_trait]
pub trait ContentSource: Send + Sync {
    /// Return the verified plaintext of `digest` if held locally.
    async fn chunk(&self, digest: &Blake3Digest) -> Option<Vec<u8>>;
    /// Return the sealed `.snap` bytes whose `BLAKE3` digest equals `digest`, if held.
    async fn snapshot(&self, digest: &Blake3Digest) -> Option<Vec<u8>>;
}

/// Bounded sliding window tracking accepted non-zero `stream_id`s per session.
#[derive(Debug, Default)]
pub struct StreamReplayWindow {
    max_seen: u64,
    seen: BTreeSet<u64>,
}

impl StreamReplayWindow {
    /// Create an empty stream replay window.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `stream_id`, returning `true` iff non-zero, within the active window, and unseen.
    pub fn insert(&mut self, stream_id: u64) -> bool {
        if stream_id == 0 {
            return false;
        }
        let window = u64::try_from(STREAM_REPLAY_WINDOW_MAX).unwrap_or(4_096);
        if self.max_seen >= window && stream_id <= self.max_seen - window {
            return false;
        }
        if !self.seen.insert(stream_id) {
            return false;
        }
        if stream_id > self.max_seen {
            self.max_seen = stream_id;
            let floor = self.max_seen.saturating_sub(window);
            if floor > 0 {
                self.seen = self.seen.split_off(&(floor + 1));
            }
        }
        debug_assert!(self.seen.len() <= STREAM_REPLAY_WINDOW_MAX);
        true
    }
}

/// Read a role-tagged stream header, enforcing a unique non-zero `stream_id` per session.
pub async fn read_stream_header<R: AsyncRead + Unpin>(
    reader: &mut R,
    seen: &std::sync::Mutex<StreamReplayWindow>,
) -> Result<(u8, u64)> {
    let mut header = [0u8; STREAM_HEADER_BYTES];
    reader.read_exact(&mut header).await?;
    let role = header[0];
    if !matches!(role, ROLE_FETCH_CHUNKS | ROLE_FETCH_SNAPSHOT) {
        return Err(wire_err("unknown stream role"));
    }
    let mut id_bytes = [0u8; 8];
    id_bytes.copy_from_slice(&header[1..]);
    let stream_id = u64::from_le_bytes(id_bytes);
    let fresh = seen.lock().is_ok_and(|mut s| s.insert(stream_id));
    if !fresh {
        return Err(wire_err("reused, stale, or reserved stream_id"));
    }
    Ok((role, stream_id))
}

/// Serve one peer-opened fetch stream (`FETCH_CHUNKS` or `FETCH_SNAPSHOT`).
pub async fn serve_fetch_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    crypto: &SessionCrypto,
    seen: &std::sync::Mutex<StreamReplayWindow>,
    content: &dyn ContentSource,
) -> Result<()> {
    let (mut rd, wr) = tokio::io::split(stream);
    let (role, stream_id) = read_stream_header(&mut rd, seen).await?;
    let mut opener = crypto.opener(rd, role, stream_id);
    let request = opener
        .recv(FETCH_CHUNKS_MAX_BATCH * BLAKE3_DIGEST_BYTES)
        .await?
        .ok_or_else(|| wire_err("fetch stream missing request frame"))?;
    if opener.recv(1).await?.is_some() {
        return Err(wire_err("fetch stream carried more than one request frame"));
    }
    let mut sealer = crypto.sealer(wr, role, stream_id);
    match role {
        ROLE_FETCH_CHUNKS => serve_chunks(&request, &mut sealer, content).await?,
        ROLE_FETCH_SNAPSHOT => serve_snapshot(&request, &mut sealer, content).await?,
        _ => return Err(wire_err("unknown stream role")),
    }
    sealer.finish().await
}

async fn serve_chunks<W: AsyncWrite + Unpin>(
    request: &[u8],
    sealer: &mut SealedWriter<W>,
    content: &dyn ContentSource,
) -> Result<()> {
    if request.is_empty()
        || !request.len().is_multiple_of(BLAKE3_DIGEST_BYTES)
        || request.len() / BLAKE3_DIGEST_BYTES > FETCH_CHUNKS_MAX_BATCH
    {
        return Err(wire_err(
            "FETCH_CHUNKS request must be 1..=1024 BLAKE3 digests",
        ));
    }
    let mut unique = BTreeSet::new();
    for raw in request.as_chunks::<BLAKE3_DIGEST_BYTES>().0 {
        let digest = Blake3Digest::from_bytes(*raw);
        if !unique.insert(digest) {
            continue;
        }
        let mut frame = Vec::with_capacity(2 + BLAKE3_DIGEST_BYTES);
        frame.push(ROLE_CHUNK_DATA);
        frame.extend_from_slice(digest.as_bytes());
        match content.chunk(&digest).await {
            Some(plain)
                if Blake3Digest::hash(&plain) == digest && plain.len() <= CHUNK_MAX_BYTES =>
            {
                let compressed = zstd::bulk::compress(&plain, ZSTD_LEVEL).map_err(|e| {
                    SpaceError::Compression {
                        reason: format!("CHUNK_DATA compression failed: {e}"),
                    }
                })?;
                frame.push(CHUNK_FOUND);
                frame.extend_from_slice(&compressed);
            }
            _ => frame.push(CHUNK_MISSING),
        }
        sealer.send(&frame).await?;
    }
    Ok(())
}

async fn serve_snapshot<W: AsyncWrite + Unpin>(
    request: &[u8],
    sealer: &mut SealedWriter<W>,
    content: &dyn ContentSource,
) -> Result<()> {
    let raw: [u8; BLAKE3_DIGEST_BYTES] = request
        .try_into()
        .map_err(|_| wire_err("FETCH_SNAPSHOT request must be one digest"))?;
    let digest = Blake3Digest::from_bytes(raw);
    match content.snapshot(&digest).await {
        Some(bytes) if Blake3Digest::hash(&bytes) == digest => {
            sealer.send(&[CHUNK_FOUND]).await?;
            for part in bytes.chunks(SNAPSHOT_STREAM_FRAME_BYTES) {
                sealer.send(part).await?;
            }
        }
        _ => sealer.send(&[CHUNK_MISSING]).await?,
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use space_core::{
        crypto::sign_space_grant, fakes::first_access, limits::KEY_GENERATIONS_MAX,
        model::GrantRole,
    };
    use std::{collections::BTreeMap, time::Duration};
    use tokio::time::timeout;

    struct Peer {
        endpoint: IrohEndpointId,
        auth: PeerAuth,
    }

    fn peer(
        root: &HybridSigningKeyPair,
        keys: &Arc<SpaceDomainKeys>,
        ep: u8,
        expires: u64,
    ) -> Peer {
        let signer = Arc::new(HybridSigningKeyPair::generate().unwrap());
        let endpoint = IrohEndpointId::from_bytes([ep; 32]);
        let grant = sign_space_grant(
            root,
            &first_access(keys),
            endpoint,
            signer.public_key().clone(),
            GrantRole::Writer,
            vec![],
            1_000,
            expires,
        )
        .unwrap();
        Peer {
            endpoint,
            auth: PeerAuth {
                space_id: root.space_id(),
                root_public_key: root.public_key().clone(),
                grant,
                signer,
                keys: Arc::clone(keys),
                access: current_access(keys),
            },
        }
    }

    /// What a host judges peers by that has seen no access record.
    fn current_access(keys: &SpaceDomainKeys) -> Arc<CurrentAccess> {
        let access = Arc::new(CurrentAccess::default());
        access.set(keys.key_id, || first_access(keys).revocations().clone());
        access
    }

    struct MapContent(BTreeMap<Blake3Digest, Vec<u8>>);

    #[async_trait::async_trait]
    impl ContentSource for MapContent {
        async fn chunk(&self, d: &Blake3Digest) -> Option<Vec<u8>> {
            self.0.get(d).cloned()
        }
        async fn snapshot(&self, d: &Blake3Digest) -> Option<Vec<u8>> {
            self.0.get(d).cloned()
        }
    }

    async fn handshake_pair(
        a: &Peer,
        b: &Peer,
        cb_a: [u8; 32],
        cb_b: [u8; 32],
        now: u64,
    ) -> (Result<SessionCrypto>, Result<SessionCrypto>) {
        let (mut sa, mut sb) = tokio::io::duplex(256 * 1024);
        tokio::join!(
            async move { dialer_handshake(&mut sa, &a.auth, &b.endpoint, &cb_a, now).await },
            async move { listener_handshake(&mut sb, &b.auth, &a.endpoint, &cb_b, now).await },
        )
    }

    /// What both ends of a session have after the handshake. Their grants end at `expires`.
    pub(crate) async fn session_pair(now: u64, expires: u64) -> (SessionCrypto, SessionCrypto) {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST));
        let (a, b) = (
            peer(&root, &keys, 0xA1, expires),
            peer(&root, &keys, 0xB2, expires),
        );
        let (dialer, listener) = handshake_pair(&a, &b, [5; 32], [5; 32], now).await;
        (dialer.unwrap(), listener.unwrap())
    }

    #[tokio::test]
    async fn nothing_follows_a_frame_that_was_written_in_part() {
        let (crypto, _) = session_pair(2_000, 2_060).await;
        let (near, mut far) = tokio::io::duplex(64);
        let mut writer = crypto.sealer(near, ROLE_CONTROL, 0);
        writer.send(b"one").await.unwrap();
        let long = [7; 1_024];
        let cut = timeout(Duration::from_millis(50), writer.send(&long)).await;
        assert!(cut.is_err());
        let sent = timeout(Duration::from_secs(5), writer.send(b"two")).await;
        assert!(sent
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("to its end"));
        drop(writer);
        let mut received = Vec::new();
        far.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.len(), 64);
    }

    #[tokio::test]
    async fn a_greeting_has_room_for_a_grant_that_lists_every_revocation() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST));
        let mut grant = peer(&root, &keys, 0xA1, u64::MAX).auth.grant;
        grant.revocations = vec![KeyId::from_bytes([0xEE; 16]); KEY_GENERATIONS_MAX - 1];
        let hello = WireHello {
            revision: WIRE_REVISION.to_owned(),
            nonce: Blake3Digest::hash(b"nonce"),
            encaps_key_b64: "k".repeat(1_580),
            grant: grant.clone(),
            key_id: keys.key_id,
        };
        let reply = WireHelloReply {
            revision: WIRE_REVISION.to_owned(),
            nonce: Blake3Digest::hash(b"nonce"),
            ciphertext_b64: "c".repeat(1_452),
            grant,
            key_id: keys.key_id,
        };
        let (mut sent, mut answered) = (Vec::new(), Vec::new());
        write_cbor(&mut sent, &hello).await.unwrap();
        write_cbor(&mut answered, &reply).await.unwrap();
        assert!(sent.len() > 9_000 && answered.len() > 9_000);
    }

    #[tokio::test]
    async fn handshake_derives_matching_keys_and_transfers_chunks_and_snapshots() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST));
        let a = peer(&root, &keys, 0xA1, 9_999);
        let b = peer(&root, &keys, 0xB2, 9_999);
        let (ra, rb) = handshake_pair(&a, &b, [5; 32], [5; 32], 2_000).await;
        let (ca, cb) = (ra.unwrap(), rb.unwrap());
        assert_eq!(ca.peer(), &b.endpoint);
        assert_eq!(cb.peer(), &a.endpoint);

        let chunk = b"chunk bytes over the inner tunnel".repeat(500);
        let snap = b"sealed snapshot bytes".repeat(9_000);
        let mut map = BTreeMap::new();
        map.insert(Blake3Digest::hash(&chunk), chunk.clone());
        map.insert(Blake3Digest::hash(&snap), snap.clone());
        let content = MapContent(map);
        let seen = std::sync::Mutex::new(StreamReplayWindow::new());
        let missing = Blake3Digest::hash(b"absent");

        let wanted = [Blake3Digest::hash(&chunk), missing];
        let snap_digest = Blake3Digest::hash(&snap);
        let only_missing = [missing];
        let (s1a, s1b) = tokio::io::duplex(1024 * 1024);
        let progress = Progress::default();
        let (got, served) = tokio::join!(
            request_chunks(s1a, &ca, 1, &wanted, &progress),
            serve_fetch_stream(s1b, &cb, &seen, &content),
        );
        served.unwrap();
        assert_eq!(got.unwrap(), vec![(Blake3Digest::hash(&chunk), chunk)]);

        let (s2a, s2b) = tokio::io::duplex(1024 * 1024);
        let (got_snap, served) = tokio::join!(
            request_snapshot(s2a, &ca, 2, &snap_digest),
            serve_fetch_stream(s2b, &cb, &seen, &content),
        );
        served.unwrap();
        assert_eq!(got_snap.unwrap(), Some(snap));

        // A peer that ends its reply early has not said that it lacks the rest.
        let (s4a, s4b) = tokio::io::duplex(64 * 1024);
        let silent = async {
            let (mut rd, wr) = tokio::io::split(s4b);
            let (role, id) = read_stream_header(&mut rd, &seen).await.unwrap();
            let mut opener = cb.opener(rd, role, id);
            while opener.recv(1_024).await.unwrap().is_some() {}
            cb.sealer(wr, role, id).finish().await.unwrap();
        };
        let (got, ()) = tokio::join!(
            request_chunks(s4a, &ca, 4, &only_missing, &progress),
            silent
        );
        assert!(got.unwrap_err().to_string().contains("left out a chunk"));

        // Replayed stream_id is rejected by the listener.
        let (s3a, s3b) = tokio::io::duplex(64 * 1024);
        let (_, served) = tokio::join!(
            request_chunks(s3a, &ca, 1, &only_missing, &progress),
            serve_fetch_stream(s3b, &cb, &seen, &content),
        );
        assert!(served.is_err());
    }

    /// Pass bytes on, 1 KiB per second in each direction.
    async fn trickle(a: tokio::io::DuplexStream, b: tokio::io::DuplexStream) {
        async fn copy(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin) {
            let mut buf = [0; 1_024];
            while let Ok(len @ 1..) = from.read(&mut buf).await {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                to.write_all(&buf[..len]).await.unwrap();
            }
            let _ = to.shutdown().await;
        }
        let ((a_read, a_write), (b_read, b_write)) = (tokio::io::split(a), tokio::io::split(b));
        tokio::join!(copy(a_read, b_write), copy(b_read, a_write));
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_reports_every_arrival_of_a_part_of_a_chunk() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST));
        let a = peer(&root, &keys, 0xA1, 9_999);
        let b = peer(&root, &keys, 0xB2, 9_999);
        let (ca, cb) = handshake_pair(&a, &b, [5; 32], [5; 32], 2_000).await;
        let (ca, cb) = (ca.unwrap(), cb.unwrap());
        // Compression does not make it smaller.
        let chunk: Vec<u8> = (0..640_u32)
            .flat_map(|n| *Blake3Digest::hash(&n.to_be_bytes()).as_bytes())
            .collect();
        let digest = Blake3Digest::hash(&chunk);
        let content = MapContent([(digest, chunk.clone())].into());
        let seen = std::sync::Mutex::new(StreamReplayWindow::new());
        let (near, near_link) = tokio::io::duplex(256);
        let (far, far_link) = tokio::io::duplex(256);
        let (progress, digests) = (Progress::default(), [digest]);
        let ask = request_chunks(near, &ca, 1, &digests, &progress);
        let second = std::time::Duration::from_secs(1);
        let limited = progress.limit(5 * second, 1_000 * second, ask);
        let started = tokio::time::Instant::now();
        let (got, served, ()) = tokio::join!(
            limited,
            serve_fetch_stream(far, &cb, &seen, &content),
            trickle(near_link, far_link),
        );
        served.unwrap();
        assert_eq!(got.unwrap().unwrap(), [(digest, chunk)]);
        assert!(started.elapsed() > 20 * second);
    }

    #[tokio::test]
    async fn handshake_rejects_wrong_endpoint_expired_grant_psk_and_channel_binding() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[3; 32], KeyId::FIRST));
        let a = peer(&root, &keys, 0xA1, 9_999);
        let b = peer(&root, &keys, 0xB2, 9_999);

        // Listener expects a different dialer endpoint than the grant names.
        let c = peer(&root, &keys, 0xC3, 9_999);
        let (a_ref, b_ref, c_ref) = (&a, &b, &c);
        let (mut sa, mut sb) = tokio::io::duplex(256 * 1024);
        let (ra, rb) = tokio::join!(
            async move {
                dialer_handshake(&mut sa, &a_ref.auth, &b_ref.endpoint, &[5; 32], 2_000).await
            },
            async move {
                listener_handshake(&mut sb, &b_ref.auth, &c_ref.endpoint, &[5; 32], 2_000).await
            },
        );
        drop(ra);
        assert!(rb.is_err());

        // Expired dialer grant.
        let expired = peer(&root, &keys, 0xA1, 1_500);
        let (_, rb) = handshake_pair(&expired, &b, [5; 32], [5; 32], 2_000).await;
        assert!(rb.is_err());

        // Mismatched k_wire_psk (different master key) fails key confirmation.
        let other_keys = Arc::new(SpaceDomainKeys::derive_from_master(&[4; 32], KeyId::FIRST));
        let b_other = peer(&root, &other_keys, 0xB2, 9_999);
        let (ra, rb) = handshake_pair(&a, &b_other, [5; 32], [5; 32], 2_000).await;
        assert!(ra.is_err() || rb.is_err());
        assert!(rb.is_err());

        // Differing channel bindings (outer QUIC session spliced) fail key confirmation.
        let (_, rb) = handshake_pair(&a, &b, [5; 32], [6; 32], 2_000).await;
        assert!(rb.is_err());

        // All-zero channel binding is rejected fail-closed.
        let (ra, rb) = handshake_pair(&a, &b, [0; 32], [0; 32], 2_000).await;
        assert!(ra.is_err() && rb.is_err());

        // Grant from a foreign root is rejected.
        let foreign_root = HybridSigningKeyPair::generate().unwrap();
        let foreign = peer(&foreign_root, &keys, 0xA1, 9_999);
        let (_, rb) = handshake_pair(&foreign, &b, [5; 32], [5; 32], 2_000).await;
        assert!(rb.is_err());
    }

    #[tokio::test]
    async fn sealed_stream_detects_truncation_and_tampering() {
        let key = Zeroizing::new([9u8; 32]);
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut w = SealedWriter::new(a, Zeroizing::new(*key), ROLE_CONTROL, 0);
        w.send(b"one").await.unwrap();
        drop(w); // no authenticated EOF
        let mut r = SealedReader::new(b, Zeroizing::new(*key), ROLE_CONTROL, 0);
        assert_eq!(r.recv(16).await.unwrap(), Some(b"one".to_vec()));
        assert!(r.recv(16).await.is_err());

        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let mut w = SealedWriter::new(a, Zeroizing::new(*key), ROLE_CONTROL, 0);
        w.send(b"payload").await.unwrap();
        w.finish().await.unwrap();
        let mut raw = Vec::new();
        b.read_to_end(&mut raw).await.unwrap();
        // Mismatched stream role or stream_id fails AEAD authentication.
        let mut wrong_role =
            SealedReader::new(raw.as_slice(), Zeroizing::new(*key), ROLE_FETCH_CHUNKS, 0);
        assert!(wrong_role.recv(64).await.is_err());
        raw[6] ^= 0x40;
        let mut r = SealedReader::new(raw.as_slice(), Zeroizing::new(*key), ROLE_CONTROL, 0);
        assert!(r.recv(64).await.is_err());

        // Sliding stream_id replay window bounds memory while rejecting stale/duplicate IDs.
        let mut win = StreamReplayWindow::new();
        assert!(!win.insert(0));
        for id in 1..=(STREAM_REPLAY_WINDOW_MAX as u64 + 10) {
            assert!(win.insert(id));
        }
        assert!(!win.insert(1));
        assert!(!win.insert(10));
        assert!(!win.insert(STREAM_REPLAY_WINDOW_MAX as u64 + 10));

        let frame = ControlFrame::RevokeCredentials { generation: 7 };
        assert_eq!(
            decode_control(&encode_control(&frame).unwrap()).unwrap(),
            frame
        );
    }
}

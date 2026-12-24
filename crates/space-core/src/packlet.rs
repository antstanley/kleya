//! `.spack` independent-frame AEAD packlet codec enabling single-chunk HTTP `Range` decryption.
//!
//! Layout:
//! - Bytes `0..4`: magic/version `b"SPK\x01"`
//! - Bytes `4..8`: big-endian `u32` `header_frame_len`
//! - Bytes `8..40`: 32-byte random `object_salt`
//! - Bytes `40..56`: 16-byte `key_id` of the generation whose `k_obj_root` sealed the object
//! - Bytes `56..(56 + header_frame_len)`: AEAD-sealed zstd-compressed CBOR [`PackletHeader`]
//!   (nonce = 12-byte BE counter `0`)
//! - Subsequent frames: independently AEAD-sealed zstd-compressed chunk frames (`entries[i]`
//!   at `frame_offset..(frame_offset + frame_len)` using nonce = 12-byte BE counter `i + 1`).

use crate::{
    crypto::{
        aead::{open_aead, random_bytes, seal_aead},
        hybrid::canonical_cbor,
        kdf::{frame_nonce, SpaceDomainKeys},
    },
    error::{Result, SpaceError},
    limits::{
        AEAD_SALT_BYTES, AEAD_TAG_BYTES, CHUNK_MAX_BYTES, KEY_ID_BYTES,
        PACKLET_HEADER_DECOMPRESSED_BYTES_MAX, PACKLET_MAGIC, PACKLET_MAX_BYTES,
        PACKLET_PREFIX_BYTES,
    },
    merkle::decompress_zstd_bounded,
    model::{Blake3Digest, KeyId, PackletHeader, PackletIndexEntry},
};
use std::collections::BTreeMap;

const SPACK_ZSTD_LEVEL: i32 = 3;

fn header_aad(object_salt: &[u8; AEAD_SALT_BYTES]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(24 + AEAD_SALT_BYTES);
    aad.extend_from_slice(b"kleya-space-spack-hdr-v1\0");
    aad.extend_from_slice(object_salt);
    aad
}

fn chunk_aad(object_salt: &[u8; AEAD_SALT_BYTES], chunk: &Blake3Digest) -> Vec<u8> {
    let mut aad = Vec::with_capacity(26 + AEAD_SALT_BYTES + 32);
    aad.extend_from_slice(b"kleya-space-spack-chunk-v1\0");
    aad.extend_from_slice(object_salt);
    aad.extend_from_slice(chunk.as_bytes());
    aad
}

/// Compute `packlet_blake3 = blake3::hash(b"kleya-space-packlet-v1\0" || object_salt || chunks...)`.
#[must_use]
pub fn compute_packlet_blake3(
    object_salt: &[u8; AEAD_SALT_BYTES],
    chunk_digests: &[Blake3Digest],
) -> Blake3Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"kleya-space-packlet-v1\0");
    hasher.update(object_salt);
    for digest in chunk_digests {
        hasher.update(digest.as_bytes());
    }
    Blake3Digest::from_bytes(*hasher.finalize().as_bytes())
}

/// What selects the key of one packlet: its random salt and its key generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealedUnder {
    /// Random salt of the object, which is also part of the associated data.
    pub salt: [u8; AEAD_SALT_BYTES],
    /// Key generation. It is not part of any associated data: a changed one selects another key.
    pub key_id: KeyId,
}

/// Encoded `.spack` artifact ready for S3 upload at `packlets/<packlet_blake3>.spack`.
#[derive(Debug, Clone)]
pub struct EncodedPacklet {
    /// Deterministic packlet identity.
    pub packlet_blake3: Blake3Digest,
    /// Salt and key generation stored in bytes `8..56`.
    pub sealed_under: SealedUnder,
    /// Decrypted header table suitable for caching in local `redb`.
    pub header: PackletHeader,
    /// Complete `.spack` object bytes.
    pub bytes: Vec<u8>,
}

/// Builder accumulating deduplicated chunks into an independently framed `.spack` object.
#[derive(Debug, Default)]
pub struct PackletBuilder {
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
    approx_bytes: usize,
}

impl PackletBuilder {
    /// Create an empty packlet builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the number of distinct chunks currently queued.
    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Return `true` when no chunks have been added yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Approximate accumulated plaintext size in bytes.
    #[must_use]
    pub const fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    /// Add a chunk to the packlet, verifying its length and `BLAKE3` digest.
    pub fn push_chunk(&mut self, expected_digest: Blake3Digest, plaintext: Vec<u8>) -> Result<()> {
        if plaintext.is_empty() || plaintext.len() > CHUNK_MAX_BYTES {
            return Err(SpaceError::Validation {
                reason: format!("chunk length must be in 1..={CHUNK_MAX_BYTES}"),
            });
        }
        let actual = Blake3Digest::hash(&plaintext);
        if actual != expected_digest {
            return Err(SpaceError::IntegrityMismatch {
                expected: expected_digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        if !self.chunks.contains_key(&expected_digest) {
            let next_approx = self.approx_bytes.saturating_add(plaintext.len());
            if next_approx > PACKLET_MAX_BYTES {
                return Err(SpaceError::PayloadTooLarge {
                    kind: "packlet",
                    bytes: next_approx,
                    max: PACKLET_MAX_BYTES,
                });
            }
            self.approx_bytes = next_approx;
            self.chunks.insert(expected_digest, plaintext);
        }
        Ok(())
    }

    /// Compress, independently AEAD-seal every chunk frame and the [`PackletHeader`],
    /// and emit the final `.spack` byte payload.
    pub fn finish(self, keys: &SpaceDomainKeys) -> Result<EncodedPacklet> {
        if self.chunks.is_empty() {
            return Err(SpaceError::Validation {
                reason: "cannot build empty packlet".into(),
            });
        }
        let object_salt: [u8; AEAD_SALT_BYTES] = random_bytes()?;
        let k_obj = keys.derive_object_key(&keys.key_id, &object_salt)?;
        let digests: Vec<Blake3Digest> = self.chunks.keys().copied().collect();
        let packlet_blake3 = compute_packlet_blake3(&object_salt, &digests);

        let sealed_frames = seal_chunk_frames(self.chunks, &k_obj, &object_salt)?;
        let (header, sealed_header) =
            solve_packlet_header(&sealed_frames, &k_obj, &object_salt, packlet_blake3)?;

        let header_frame_len =
            u32::try_from(sealed_header.len()).map_err(|_| SpaceError::PayloadTooLarge {
                kind: "packlet header",
                bytes: sealed_header.len(),
                max: u32::MAX as usize,
            })?;
        let total_frames_len: usize = sealed_frames.iter().map(|(_, _, f)| f.len()).sum();
        let total_len = PACKLET_PREFIX_BYTES + sealed_header.len() + total_frames_len;
        if total_len > PACKLET_MAX_BYTES {
            return Err(SpaceError::PayloadTooLarge {
                kind: "packlet",
                bytes: total_len,
                max: PACKLET_MAX_BYTES,
            });
        }

        let mut bytes = Vec::with_capacity(total_len);
        bytes.extend_from_slice(&PACKLET_MAGIC);
        bytes.extend_from_slice(&header_frame_len.to_be_bytes());
        bytes.extend_from_slice(&object_salt);
        bytes.extend_from_slice(keys.key_id.as_bytes());
        assert_eq!(bytes.len(), PACKLET_PREFIX_BYTES);
        bytes.extend_from_slice(&sealed_header);
        for (idx, (_, _, frame)) in sealed_frames.into_iter().enumerate() {
            assert_eq!(bytes.len() as u64, header.entries[idx].frame_offset);
            bytes.extend_from_slice(&frame);
        }
        assert_eq!(bytes.len(), total_len);
        Ok(EncodedPacklet {
            packlet_blake3,
            sealed_under: SealedUnder {
                salt: object_salt,
                key_id: keys.key_id,
            },
            header,
            bytes,
        })
    }
}

type SealedChunkFrame = (Blake3Digest, u32, Vec<u8>);

fn seal_chunk_frames(
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
    k_obj: &[u8; 32],
    object_salt: &[u8; AEAD_SALT_BYTES],
) -> Result<Vec<SealedChunkFrame>> {
    let mut sealed_frames = Vec::with_capacity(chunks.len());
    for (idx, (digest, plain)) in chunks.into_iter().enumerate() {
        let uncompressed_len = u32::try_from(plain.len()).map_err(|_| SpaceError::Validation {
            reason: "chunk length overflows u32".into(),
        })?;
        let compressed = zstd::bulk::compress(&plain, SPACK_ZSTD_LEVEL).map_err(|e| {
            SpaceError::Compression {
                reason: format!("chunk zstd compression failed: {e}"),
            }
        })?;
        let nonce = frame_nonce((idx as u64) + 1);
        let aad = chunk_aad(object_salt, &digest);
        let sealed = seal_aead(k_obj, &nonce, &aad, &compressed)?;
        sealed_frames.push((digest, uncompressed_len, sealed));
    }
    Ok(sealed_frames)
}

const ZSTD_SKIPPABLE_MAGIC_LE: [u8; 4] = [0x50, 0x2A, 0x4D, 0x18];
const SOLVE_HEADER_ATTEMPTS_MAX: usize = 8;

fn solve_packlet_header(
    sealed_frames: &[SealedChunkFrame],
    k_obj: &[u8; 32],
    object_salt: &[u8; AEAD_SALT_BYTES],
    packlet_blake3: Blake3Digest,
) -> Result<(PackletHeader, Vec<u8>)> {
    let mut header_len_guess: u64 = 0;
    for attempt in 0..SOLVE_HEADER_ATTEMPTS_MAX {
        let mut cursor = (PACKLET_PREFIX_BYTES as u64) + header_len_guess;
        let mut entries = Vec::with_capacity(sealed_frames.len());
        for (digest, uncompressed_len, frame) in sealed_frames {
            let frame_len =
                u32::try_from(frame.len()).map_err(|_| SpaceError::PayloadTooLarge {
                    kind: "chunk frame",
                    bytes: frame.len(),
                    max: u32::MAX as usize,
                })?;
            entries.push(PackletIndexEntry {
                chunk: *digest,
                frame_offset: cursor,
                frame_len,
                uncompressed_len: *uncompressed_len,
            });
            cursor = cursor.saturating_add(u64::from(frame_len));
        }
        let hdr = PackletHeader {
            version: 1,
            packlet_blake3,
            entries,
        };
        let hdr_cbor = canonical_cbor(&hdr)?;
        let mut hdr_compressed =
            zstd::bulk::compress(&hdr_cbor, SPACK_ZSTD_LEVEL).map_err(|e| {
                SpaceError::Compression {
                    reason: format!("packlet header zstd compression failed: {e}"),
                }
            })?;
        let unpadded_sealed_len = (hdr_compressed.len() + AEAD_TAG_BYTES) as u64;
        if unpadded_sealed_len < header_len_guess && header_len_guess - unpadded_sealed_len >= 8 {
            // Append an RFC 8878 zstd skippable frame so non-monotonic LZ77 shrinkage
            // terminates deterministically without shifting chunk offsets.
            let pad_total = usize::try_from(header_len_guess - unpadded_sealed_len).unwrap_or(8);
            let payload_len = u32::try_from(pad_total - 8).unwrap_or(0);
            hdr_compressed.extend_from_slice(&ZSTD_SKIPPABLE_MAGIC_LE);
            hdr_compressed.extend_from_slice(&payload_len.to_le_bytes());
            hdr_compressed.resize(hdr_compressed.len() + (payload_len as usize), 0);
        }
        let hdr_sealed = seal_aead(
            k_obj,
            &frame_nonce(0),
            &header_aad(object_salt),
            &hdr_compressed,
        )?;
        let actual_len = hdr_sealed.len() as u64;
        if actual_len == header_len_guess {
            return Ok((hdr, hdr_sealed));
        }
        header_len_guess = if attempt >= 3 {
            // Add 8 bytes of skippable-frame headroom to break any 1-7 byte compression cycle.
            actual_len.max(header_len_guess).saturating_add(8)
        } else {
            actual_len
        };
    }
    Err(SpaceError::Compression {
        reason: "packlet header offset solver failed to converge within 8 attempts".into(),
    })
}

/// Parse the 56-byte unencrypted `.spack` prefix (`magic`, `header_frame_len`, `object_salt`,
/// `key_id`).
pub fn parse_prefix(prefix: &[u8]) -> Result<(u32, SealedUnder)> {
    if prefix.len() < PACKLET_PREFIX_BYTES {
        return Err(SpaceError::Crypto {
            reason: format!("packlet prefix shorter than {PACKLET_PREFIX_BYTES} bytes"),
        });
    }
    if prefix[0..4] != PACKLET_MAGIC {
        return Err(SpaceError::Crypto {
            reason: "invalid .spack magic header".into(),
        });
    }
    let header_frame_len = u32::from_be_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    if header_frame_len < 17 {
        return Err(SpaceError::Crypto {
            reason: "invalid .spack header_frame_len".into(),
        });
    }
    let mut salt = [0u8; AEAD_SALT_BYTES];
    let mut key_id = [0u8; KEY_ID_BYTES];
    let (salt_bytes, id_bytes) = prefix[8..PACKLET_PREFIX_BYTES].split_at(AEAD_SALT_BYTES);
    salt.copy_from_slice(salt_bytes);
    key_id.copy_from_slice(id_bytes);
    let key_id = KeyId::from_bytes(key_id);
    Ok((header_frame_len, SealedUnder { salt, key_id }))
}

/// Decrypt, decompress, and validate the [`PackletHeader`] from bytes `56..(56 + header_frame_len)`.
pub fn decode_header(
    keys: &SpaceDomainKeys,
    sealed_under: &SealedUnder,
    header_frame_bytes: &[u8],
) -> Result<PackletHeader> {
    let k_obj = keys.derive_object_key(&sealed_under.key_id, &sealed_under.salt)?;
    let compressed = open_aead(
        &k_obj,
        &frame_nonce(0),
        &header_aad(&sealed_under.salt),
        header_frame_bytes,
    )?;
    let cbor = decompress_zstd_bounded(
        &compressed,
        PACKLET_HEADER_DECOMPRESSED_BYTES_MAX,
        "packlet header",
    )?;
    let header: PackletHeader =
        ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
            reason: format!("packlet header CBOR decoding failed: {e}"),
        })?;
    if header.version != 1 || header.entries.is_empty() {
        return Err(SpaceError::Validation {
            reason: "invalid PackletHeader version or empty entries".into(),
        });
    }
    let mut expected_cursor = (PACKLET_PREFIX_BYTES as u64)
        .checked_add(header_frame_bytes.len() as u64)
        .ok_or_else(|| SpaceError::Validation {
            reason: "packlet header length overflow".into(),
        })?;
    let mut digests = Vec::with_capacity(header.entries.len());
    for (i, entry) in header.entries.iter().enumerate() {
        entry.validate()?;
        if i > 0 && header.entries[i - 1].chunk >= entry.chunk {
            return Err(SpaceError::Validation {
                reason: "PackletHeader entries must be strictly sorted by chunk digest".into(),
            });
        }
        if entry.frame_offset != expected_cursor {
            return Err(SpaceError::Validation {
                reason: format!(
                    "PackletHeader entry {i} non-contiguous frame_offset {} != {expected_cursor}",
                    entry.frame_offset
                ),
            });
        }
        expected_cursor = expected_cursor
            .checked_add(u64::from(entry.frame_len))
            .ok_or_else(|| SpaceError::Validation {
                reason: "packlet frame offset overflow".into(),
            })?;
        digests.push(entry.chunk);
    }
    if expected_cursor > PACKLET_MAX_BYTES as u64 {
        return Err(SpaceError::PayloadTooLarge {
            kind: "packlet",
            bytes: usize::try_from(expected_cursor).unwrap_or(usize::MAX),
            max: PACKLET_MAX_BYTES,
        });
    }
    let expected_packlet_b3 = compute_packlet_blake3(&sealed_under.salt, &digests);
    if expected_packlet_b3 != header.packlet_blake3 {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected_packlet_b3.to_hex(),
            actual: header.packlet_blake3.to_hex(),
        });
    }
    Ok(header)
}

/// Decrypt and verify a single chunk frame fetched via HTTP `Range: bytes=offset-(offset+len-1)`.
///
/// Verifies both the `ChaCha20-Poly1305` authentication tag (with frame counter nonce `entry_index + 1`)
/// and that `blake3(plaintext) == expected_entry.chunk`.
pub fn decode_chunk_frame(
    keys: &SpaceDomainKeys,
    sealed_under: &SealedUnder,
    entry_index: usize,
    expected_entry: &PackletIndexEntry,
    frame_bytes: &[u8],
) -> Result<Vec<u8>> {
    expected_entry.validate()?;
    if frame_bytes.len() != expected_entry.frame_len as usize {
        return Err(SpaceError::Crypto {
            reason: format!(
                "packlet chunk frame length mismatch: expected {}, got {}",
                expected_entry.frame_len,
                frame_bytes.len()
            ),
        });
    }
    let k_obj = keys.derive_object_key(&sealed_under.key_id, &sealed_under.salt)?;
    let nonce = frame_nonce((entry_index as u64) + 1);
    let aad = chunk_aad(&sealed_under.salt, &expected_entry.chunk);
    let compressed = open_aead(&k_obj, &nonce, &aad, frame_bytes)?;
    let plaintext = zstd::bulk::decompress(&compressed, expected_entry.uncompressed_len as usize)
        .map_err(|e| SpaceError::Compression {
        reason: format!("chunk zstd decompression failed: {e}"),
    })?;
    if plaintext.len() != expected_entry.uncompressed_len as usize {
        return Err(SpaceError::Crypto {
            reason: "decompressed chunk length differs from PackletIndexEntry.uncompressed_len"
                .into(),
        });
    }
    let actual_digest = Blake3Digest::hash(&plaintext);
    if actual_digest != expected_entry.chunk {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected_entry.chunk.to_hex(),
            actual: actual_digest.to_hex(),
        });
    }
    Ok(plaintext)
}

/// Fully decoded `.spack` packlet containing its verified header and chunk plaintexts.
#[derive(Debug, Clone)]
pub struct DecodedPacklet {
    /// Decrypted and verified packlet header.
    pub header: PackletHeader,
    /// Verified `(chunk_digest, plaintext)` pairs in index order.
    pub chunks: Vec<(Blake3Digest, Vec<u8>)>,
}

/// Decode an entire `.spack` object into its header and verified `(digest, plaintext)` pairs.
pub fn decode_full_packlet(keys: &SpaceDomainKeys, bytes: &[u8]) -> Result<DecodedPacklet> {
    let (header_frame_len, sealed_under) = parse_prefix(bytes)?;
    let hdr_end = PACKLET_PREFIX_BYTES + (header_frame_len as usize);
    if bytes.len() < hdr_end {
        return Err(SpaceError::Crypto {
            reason: "packlet truncated inside header frame".into(),
        });
    }
    let header = decode_header(keys, &sealed_under, &bytes[PACKLET_PREFIX_BYTES..hdr_end])?;
    let mut chunks = Vec::with_capacity(header.entries.len());
    for (idx, entry) in header.entries.iter().enumerate() {
        let start = usize::try_from(entry.frame_offset).map_err(|_| SpaceError::Validation {
            reason: "frame_offset overflows usize".into(),
        })?;
        let end =
            start
                .checked_add(entry.frame_len as usize)
                .ok_or_else(|| SpaceError::Validation {
                    reason: "frame end overflows usize".into(),
                })?;
        if end > bytes.len() {
            return Err(SpaceError::Crypto {
                reason: "packlet truncated inside chunk frame".into(),
            });
        }
        let plain = decode_chunk_frame(keys, &sealed_under, idx, entry, &bytes[start..end])?;
        chunks.push((entry.chunk, plain));
    }
    Ok(DecodedPacklet { header, chunks })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{INLINE_FILE_BYTES_MAX, PACKLET_TARGET_BYTES};

    #[test]
    fn packlet_supports_single_chunk_range_decryption_and_rejects_tampering() {
        let keys = SpaceDomainKeys::derive_from_master(&[0x5A; 32], KeyId::FIRST);
        let c1 = b"first chunk payload for range test".repeat(200);
        let c2 = b"second chunk payload with distinct bytes".repeat(300);
        let c3 = b"third chunk payload".repeat(150);
        let d1 = Blake3Digest::hash(&c1);
        let d2 = Blake3Digest::hash(&c2);
        let d3 = Blake3Digest::hash(&c3);

        let mut builder = PackletBuilder::new();
        builder.push_chunk(d1, c1.clone()).unwrap();
        builder.push_chunk(d2, c2.clone()).unwrap();
        builder.push_chunk(d3, c3.clone()).unwrap();
        let encoded = builder.finish(&keys).unwrap();

        // Simulate single-chunk HTTP Range GET of only the middle chunk.
        let (idx, entry) = encoded
            .header
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.chunk == d2)
            .expect("d2 entry exists");
        let start = usize::try_from(entry.frame_offset).unwrap();
        let end = start + (entry.frame_len as usize);
        let range_bytes = &encoded.bytes[start..end];
        let hydrated =
            decode_chunk_frame(&keys, &encoded.sealed_under, idx, entry, range_bytes).unwrap();
        assert_eq!(hydrated, c2);

        // Wrong frame counter nonce must fail AEAD authentication.
        assert!(
            decode_chunk_frame(&keys, &encoded.sealed_under, idx + 1, entry, range_bytes).is_err()
        );

        // Bit-flip tampering must fail AEAD authentication.
        let mut tampered = range_bytes.to_vec();
        tampered[0] ^= 0x01;
        assert!(decode_chunk_frame(&keys, &encoded.sealed_under, idx, entry, &tampered).is_err());

        // Full decode also succeeds.
        let decoded = decode_full_packlet(&keys, &encoded.bytes).unwrap();
        assert_eq!(decoded.header.packlet_blake3, encoded.packlet_blake3);
        assert_eq!(decoded.chunks.len(), 3);
    }

    /// The smallest files that are not in the listing itself make the longest header.
    #[test]
    fn a_packlet_full_of_the_smallest_chunks_can_be_read() {
        const LEN: usize = INLINE_FILE_BYTES_MAX + 1;
        let keys = SpaceDomainKeys::derive_from_master(&[0x5A; 32], KeyId::FIRST);
        let mut content = blake3::Hasher::new_keyed(&[0x5B; 32]).finalize_xof();
        let mut builder = PackletBuilder::new();
        while builder.approx_bytes() + LEN <= PACKLET_TARGET_BYTES {
            let mut chunk = vec![0; LEN];
            content.fill(&mut chunk);
            builder
                .push_chunk(Blake3Digest::hash(&chunk), chunk)
                .unwrap();
        }
        let count = builder.len();
        assert!(count > 16_000);
        let encoded = builder.finish(&keys).unwrap();
        let header = canonical_cbor(&encoded.header).unwrap().len();
        assert!(
            header * 5 / 4 < PACKLET_HEADER_DECOMPRESSED_BYTES_MAX,
            "{header}"
        );
        let decoded = decode_full_packlet(&keys, &encoded.bytes).unwrap();
        assert_eq!(decoded.chunks.len(), count);
    }
}

//! `BLAKE3` Merkle directory/file builders, byte-range chunk slicing, and `.snap` codec.

use crate::{
    chunker::chunk_into_refs,
    crypto::{
        aead::{open_aead, random_bytes, seal_aead},
        hybrid::canonical_cbor,
        kdf::{frame_nonce, SpaceDomainKeys},
    },
    error::{Result, SpaceError},
    limits::{
        AEAD_SALT_BYTES, INLINE_FILE_BYTES_MAX, KEY_ID_BYTES, SINGLE_CHUNK_BYTES_MAX,
        SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    },
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, KeyId, SnapshotHeader},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read as _,
};

const SNAP_AAD: &[u8] = b"kleya-space-snap-v1";
/// Unencrypted prefix of a `.snap` object: `object_salt || key_id`.
pub const SNAP_PREFIX_BYTES: usize = AEAD_SALT_BYTES + KEY_ID_BYTES;
const SNAP_ZSTD_LEVEL: i32 = 3;

/// Sentinel seed hashed for newly created workspaces before their first snapshot flush.
pub const EMPTY_WORKSPACE_SEED: &[u8] = b"kleya-space-empty-workspace-v1";

/// Sentinel digest of an empty workspace. It names no object.
#[must_use]
pub fn empty_workspace_digest() -> Blake3Digest {
    Blake3Digest::hash(EMPTY_WORKSPACE_SEED)
}

/// Complete serializable `.snap` bundle combining header, directory tables, and chunk manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotBundle {
    /// Signed snapshot descriptor.
    pub header: SnapshotHeader,
    /// Map from `children_blake3` to sorted directory entries.
    pub directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    /// Map from `manifest_blake3` to file chunk lists.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

impl SnapshotBundle {
    /// Digests of every chunk that this object names, in `SingleChunk` files and in manifests. Its
    /// parts name others.
    #[must_use]
    pub fn chunk_digests(&self) -> BTreeSet<Blake3Digest> {
        let entries = self.directories.values().flatten();
        let single = entries.filter_map(|entry| match &entry.payload {
            InodePayload::SingleChunk { blake3 } => Some(*blake3),
            _ => None,
        });
        let chunked = self.manifests.values().flatten().map(|chunk| chunk.blake3);
        single.chain(chunked).collect()
    }

    /// Verify full Merkle integrity of header, directory tables, and chunk manifests.
    pub fn validate_merkle(&self) -> Result<()> {
        self.header.validate_shape()?;
        for root in self.header.own_trees() {
            if !self.directories.contains_key(root) {
                return Err(SpaceError::Validation {
                    reason: format!("SnapshotBundle.directories lacks the root directory {root}"),
                });
            }
        }
        for (expected_dir_b3, entries) in &self.directories {
            for pair in entries.windows(2) {
                if pair[0].name >= pair[1].name {
                    return Err(SpaceError::Validation {
                        reason:
                            "SnapshotBundle directory entries must be strictly sorted and unique"
                                .into(),
                    });
                }
            }
            for entry in entries {
                entry.validate()?;
                match &entry.payload {
                    InodePayload::Dir { children_blake3 } => {
                        if !self.directories.contains_key(children_blake3) {
                            return Err(SpaceError::Validation {
                                reason: format!(
                                    "SnapshotBundle missing child directory {children_blake3}"
                                ),
                            });
                        }
                    }
                    InodePayload::Chunked { manifest_blake3 } => {
                        let Some(chunks) = self.manifests.get(manifest_blake3) else {
                            return Err(SpaceError::Validation {
                                reason: format!(
                                    "SnapshotBundle missing chunk manifest {manifest_blake3}"
                                ),
                            });
                        };
                        let total_len: u64 = chunks.iter().map(|c| u64::from(c.len)).sum();
                        if total_len != entry.size {
                            return Err(SpaceError::Validation {
                                reason:
                                    "InodeEntry.size does not match chunk manifest total length"
                                        .into(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            let actual_dir_b3 = hash_directory(entries)?;
            if actual_dir_b3 != *expected_dir_b3 {
                return Err(SpaceError::IntegrityMismatch {
                    expected: expected_dir_b3.to_hex(),
                    actual: actual_dir_b3.to_hex(),
                });
            }
        }
        for (expected_man_b3, chunks) in &self.manifests {
            if chunks.is_empty() {
                return Err(SpaceError::Validation {
                    reason: "SnapshotBundle chunk manifest must not be empty".into(),
                });
            }
            let mut expected_offset = 0u64;
            for c in chunks {
                c.validate()?;
                if c.offset != expected_offset {
                    return Err(SpaceError::Validation {
                        reason: "ChunkRef offsets in manifest must be contiguous from 0".into(),
                    });
                }
                expected_offset =
                    expected_offset
                        .checked_add(u64::from(c.len))
                        .ok_or_else(|| SpaceError::Validation {
                            reason: "ChunkRef offset overflow".into(),
                        })?;
            }
            let actual_man_b3 = hash_manifest(chunks)?;
            if actual_man_b3 != *expected_man_b3 {
                return Err(SpaceError::IntegrityMismatch {
                    expected: expected_man_b3.to_hex(),
                    actual: actual_man_b3.to_hex(),
                });
            }
        }
        Ok(())
    }
}

pub(crate) fn decompress_zstd_bounded(
    compressed: &[u8],
    max_bytes: usize,
    kind: &'static str,
) -> Result<Vec<u8>> {
    let decoder =
        zstd::stream::read::Decoder::new(compressed).map_err(|e| SpaceError::Compression {
            reason: format!("{kind} zstd decoder init failed: {e}"),
        })?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|e| SpaceError::Compression {
            reason: format!("{kind} zstd decompression failed: {e}"),
        })?;
    if out.len() > max_bytes {
        return Err(SpaceError::PayloadTooLarge {
            kind,
            bytes: out.len(),
            max: max_bytes,
        });
    }
    Ok(out)
}

/// Output of indexing a regular file's bytes according to the 3-tier size thresholds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    /// Resulting [`InodeEntry`] (`Inline`, `SingleChunk`, or `Chunked`).
    pub entry: InodeEntry,
    /// External chunks that must be persisted to `.spack` (empty for `Inline`).
    pub chunks: Vec<(Blake3Digest, Vec<u8>)>,
    /// File chunk manifest if the file exceeded `SINGLE_CHUNK_BYTES_MAX` (`64 KiB`).
    pub manifest: Option<(Blake3Digest, Vec<ChunkRef>)>,
}

/// Slice within one chunk needed to satisfy a byte-range file read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkReadSlice {
    /// Content digest of the chunk to hydrate.
    pub blake3: Blake3Digest,
    /// Starting byte offset inside the chunk plaintext.
    pub in_chunk_offset: usize,
    /// Number of bytes to copy from this chunk.
    pub copy_len: usize,
    /// Expected total uncompressed length of this chunk.
    pub chunk_len: u32,
}

/// Deterministically hash a directory's sorted entries (`Vec<InodeEntry>` -> canonical CBOR -> BLAKE3).
pub fn hash_directory(entries: &[InodeEntry]) -> Result<Blake3Digest> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for pair in sorted.windows(2) {
        if pair[0].name == pair[1].name {
            return Err(SpaceError::Validation {
                reason: format!("duplicate directory entry name '{}'", pair[0].name),
            });
        }
    }
    for entry in &sorted {
        entry.validate()?;
    }
    let bytes = canonical_cbor(&sorted)?;
    Ok(Blake3Digest::hash(&bytes))
}

/// Deterministically hash a file's chunk manifest (`Vec<ChunkRef>` -> canonical CBOR -> BLAKE3).
pub fn hash_manifest(chunks: &[ChunkRef]) -> Result<Blake3Digest> {
    for c in chunks {
        c.validate()?;
    }
    let bytes = canonical_cbor(&chunks)?;
    Ok(Blake3Digest::hash(&bytes))
}

/// Construct an [`InodeEntry`] for a regular file following the 3-tier threshold rules:
/// - `<= 512` bytes -> `Inline`
/// - `513..=65_536` bytes -> `SingleChunk`
/// - `> 65_536` bytes -> `FastCDC` `Chunked`
pub fn build_file_entry(
    name: impl Into<String>,
    mode: u32,
    mtime_ns: u64,
    bytes: &[u8],
) -> Result<IndexedFile> {
    let name = name.into();
    let size = bytes.len() as u64;
    if bytes.len() <= INLINE_FILE_BYTES_MAX {
        let entry = InodeEntry {
            name,
            mode,
            size,
            mtime_ns,
            payload: InodePayload::Inline {
                data_b64: B64.encode(bytes),
            },
        };
        entry.validate()?;
        return Ok(IndexedFile {
            entry,
            chunks: Vec::new(),
            manifest: None,
        });
    }
    if bytes.len() <= SINGLE_CHUNK_BYTES_MAX {
        let digest = Blake3Digest::hash(bytes);
        let entry = InodeEntry {
            name,
            mode,
            size,
            mtime_ns,
            payload: InodePayload::SingleChunk { blake3: digest },
        };
        entry.validate()?;
        return Ok(IndexedFile {
            entry,
            chunks: vec![(digest, bytes.to_vec())],
            manifest: None,
        });
    }
    let chunked = chunk_into_refs(bytes);
    let mut refs = Vec::with_capacity(chunked.len());
    let mut chunks = Vec::with_capacity(chunked.len());
    for (cref, slice) in chunked {
        chunks.push((cref.blake3, slice.to_vec()));
        refs.push(cref);
    }
    let manifest_blake3 = hash_manifest(&refs)?;
    let entry = InodeEntry {
        name,
        mode,
        size,
        mtime_ns,
        payload: InodePayload::Chunked { manifest_blake3 },
    };
    entry.validate()?;
    Ok(IndexedFile {
        entry,
        chunks,
        manifest: Some((manifest_blake3, refs)),
    })
}

/// Binary-search `chunks` to compute the minimal sequence of [`ChunkReadSlice`] reads
/// covering `[offset, offset + count)`.
#[must_use]
pub fn chunks_for_range(chunks: &[ChunkRef], offset: u64, count: u64) -> Vec<ChunkReadSlice> {
    if chunks.is_empty() || count == 0 {
        return Vec::new();
    }
    let end = offset.saturating_add(count);
    let first_idx = chunks.partition_point(|c| c.offset.saturating_add(u64::from(c.len)) <= offset);
    let mut out = Vec::new();
    for cref in chunks.get(first_idx..).unwrap_or_default() {
        if cref.offset >= end {
            break;
        }
        let chunk_end = cref.offset.saturating_add(u64::from(cref.len));
        let slice_start = offset.max(cref.offset);
        let slice_end = end.min(chunk_end);
        if slice_end > slice_start {
            let in_chunk_offset = usize::try_from(slice_start - cref.offset).unwrap_or(0);
            let copy_len = usize::try_from(slice_end - slice_start).unwrap_or(0);
            out.push(ChunkReadSlice {
                blake3: cref.blake3,
                in_chunk_offset,
                copy_len,
                chunk_len: cref.len,
            });
        }
    }
    out
}

/// Encode a [`SnapshotBundle`] into an encrypted `.snap` object:
/// `object_salt (32 B) || key_id (16 B) || ChaCha20-Poly1305(k_obj, nonce=0, aad, zstd(cbor))`,
/// where `aad` is `"kleya-space-snap-v1"`.
pub fn encode_snapshot(keys: &SpaceDomainKeys, bundle: &SnapshotBundle) -> Result<Vec<u8>> {
    bundle.validate_merkle()?;
    let cbor = canonical_cbor(bundle)?;
    if cbor.len() > SNAPSHOT_DECOMPRESSED_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "snapshot CBOR",
            bytes: cbor.len(),
            max: SNAPSHOT_DECOMPRESSED_BYTES_MAX,
        });
    }
    let compressed =
        zstd::bulk::compress(&cbor, SNAP_ZSTD_LEVEL).map_err(|e| SpaceError::Compression {
            reason: format!("snapshot zstd compression failed: {e}"),
        })?;
    let salt: [u8; AEAD_SALT_BYTES] = random_bytes()?;
    let k_obj = keys.derive_object_key(&keys.key_id, &salt)?;
    let nonce = frame_nonce(0);
    let ciphertext = seal_aead(&k_obj, &nonce, SNAP_AAD, &compressed)?;

    let mut out = Vec::with_capacity(SNAP_PREFIX_BYTES + ciphertext.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(keys.key_id.as_bytes());
    assert_eq!(out.len(), SNAP_PREFIX_BYTES);
    out.extend_from_slice(&ciphertext);
    assert_eq!(out.len(), SNAP_PREFIX_BYTES + ciphertext.len());
    Ok(out)
}

/// Key generation that the first `SNAP_PREFIX_BYTES` bytes of a `.snap` object name.
pub fn snapshot_key_id(prefix: &[u8]) -> Result<KeyId> {
    let named = prefix
        .get(AEAD_SALT_BYTES..SNAP_PREFIX_BYTES)
        .and_then(|bytes| <[u8; KEY_ID_BYTES]>::try_from(bytes).ok());
    named
        .map(KeyId::from_bytes)
        .ok_or_else(|| SpaceError::Crypto {
            reason: format!("snapshot payload is shorter than its {SNAP_PREFIX_BYTES}-byte prefix"),
        })
}

/// Decrypt, decompress, and verify a `.snap` object into a [`SnapshotBundle`].
pub fn decode_snapshot(keys: &SpaceDomainKeys, bytes: &[u8]) -> Result<SnapshotBundle> {
    let too_short = || SpaceError::Crypto {
        reason: format!("snapshot payload is not longer than its {SNAP_PREFIX_BYTES}-byte prefix"),
    };
    let (salt, rest) = bytes
        .split_first_chunk::<AEAD_SALT_BYTES>()
        .ok_or_else(too_short)?;
    let (key_id, ciphertext) = rest
        .split_first_chunk::<KEY_ID_BYTES>()
        .ok_or_else(too_short)?;
    if ciphertext.is_empty() {
        return Err(too_short());
    }
    let k_obj = keys.derive_object_key(&KeyId::from_bytes(*key_id), salt)?;
    let nonce = frame_nonce(0);
    let compressed = open_aead(&k_obj, &nonce, SNAP_AAD, ciphertext)?;
    let cbor = decompress_zstd_bounded(&compressed, SNAPSHOT_DECOMPRESSED_BYTES_MAX, "snapshot")?;
    let bundle: SnapshotBundle =
        ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
            reason: format!("snapshot CBOR decoding failed: {e}"),
        })?;
    bundle.validate_merkle()?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::{sign_snapshot_header, HybridSigningKeyPair, SnapshotContent, SnapshotRoots},
        model::{IrohEndpointId, SliceKind, WorkspaceName},
        snapshot_parts::files_content,
    };

    #[test]
    fn three_tier_file_indexing_and_range_lookup() {
        let small = build_file_entry("a.txt", 0o644, 10, b"hello").unwrap();
        assert!(matches!(small.entry.payload, InodePayload::Inline { .. }));
        assert_eq!(small.chunks.len(), 0);

        let medium_bytes = vec![0x42; INLINE_FILE_BYTES_MAX + 1];
        let medium = build_file_entry("b.bin", 0o644, 20, &medium_bytes).unwrap();
        assert!(matches!(
            medium.entry.payload,
            InodePayload::SingleChunk { .. }
        ));
        assert_eq!(medium.chunks.len(), 1);

        let mut large_bytes = vec![0u8; 250_000];
        blake3::Hasher::new_derive_key("merkle-large")
            .finalize_xof()
            .fill(&mut large_bytes);
        let large = build_file_entry("c.bin", 0o644, 30, &large_bytes).unwrap();
        assert!(matches!(large.entry.payload, InodePayload::Chunked { .. }));
        let (_, manifest) = large.manifest.expect("chunked file has manifest");
        let chunk_map: BTreeMap<Blake3Digest, Vec<u8>> = large.chunks.into_iter().collect();

        // Read a 50 KiB slice crossing chunk boundaries.
        let slices = chunks_for_range(&manifest, 50_000, 50_000);
        assert_ne!(slices.len(), 0);
        let mut read_back = Vec::new();
        for s in slices {
            let chunk = chunk_map.get(&s.blake3).expect("chunk exists");
            read_back.extend_from_slice(&chunk[s.in_chunk_offset..s.in_chunk_offset + s.copy_len]);
        }
        assert_eq!(read_back, large_bytes[50_000..100_000]);
    }

    /// A tree of 1,000 directories with `per_dir` files each, of which one in ten is inline.
    fn large_tree(per_dir: usize) -> SnapshotBundle {
        let mut directories = BTreeMap::new();
        let mut top = Vec::new();
        for dir in 0..1_000 {
            let file = |n: usize| {
                let blake3 = Blake3Digest::hash(format!("{dir}/{n}").as_bytes());
                let payload = if n.is_multiple_of(10) {
                    let data_b64 = B64.encode([7; INLINE_FILE_BYTES_MAX]);
                    InodePayload::Inline { data_b64 }
                } else {
                    InodePayload::SingleChunk { blake3 }
                };
                InodeEntry {
                    name: format!("source-file-number-{n:06}.rs"),
                    mode: 0o644,
                    size: INLINE_FILE_BYTES_MAX as u64 + u64::from(!n.is_multiple_of(10)),
                    mtime_ns: 1_760_000_000_000_000_000 + n as u64,
                    payload,
                }
            };
            let entries: Vec<InodeEntry> = (0..per_dir).map(file).collect();
            let children_blake3 = hash_directory(&entries).unwrap();
            directories.insert(children_blake3, entries);
            top.push(InodeEntry {
                name: format!("directory-{dir:04}"),
                mode: 0o755,
                size: 0,
                mtime_ns: 1,
                payload: InodePayload::Dir { children_blake3 },
            });
        }
        let root_tree = hash_directory(&top).unwrap();
        directories.insert(root_tree, top);
        let signer = HybridSigningKeyPair::from_seeds([1; 32], [2; 32]).unwrap();
        let author = IrohEndpointId::from_bytes([3; 32]);
        let (space, slice) = (signer.space_id(), SliceKind::LeasedWorkspace);
        let workspace = Some(WorkspaceName::new("large").unwrap());
        let files = files_content(root_tree.into());
        let header = sign_snapshot_header(
            &signer, space, slice, workspace, 1, 1, None, files, 1, author, None,
        );
        SnapshotBundle {
            header: header.unwrap(),
            directories,
            manifests: BTreeMap::new(),
        }
    }

    #[test]
    fn a_snapshot_lists_a_hundred_thousand_files_and_refuses_what_is_too_much() {
        let keys = SpaceDomainKeys::derive_from_master(&[4; 32], KeyId::FIRST);
        let bundle = large_tree(100);
        let bytes = encode_snapshot(&keys, &bundle).unwrap();
        let decoded = decode_snapshot(&keys, &bytes).unwrap();
        assert_eq!(decoded.directories, bundle.directories);
        let refused = encode_snapshot(&keys, &large_tree(400));
        assert!(matches!(refused, Err(SpaceError::PayloadTooLarge { .. })));
    }

    #[test]
    fn a_linked_tree_is_signed_and_belongs_to_a_workspace() {
        let keys = SpaceDomainKeys::derive_from_master(&[4; 32], KeyId::FIRST);
        let signer = HybridSigningKeyPair::from_seeds([1; 32], [2; 32]).unwrap();
        let author = IrohEndpointId::from_bytes([3; 32]);
        let empty = hash_directory(&[]).unwrap();
        let sign = |slice, linked_tree| {
            let is_workspace = slice == SliceKind::LeasedWorkspace;
            let workspace = is_workspace.then(|| WorkspaceName::new("main").unwrap());
            let content = SnapshotContent {
                roots: SnapshotRoots {
                    root_tree: empty,
                    linked_tree,
                    worktree_tree: None,
                },
                listed_tree: linked_tree,
                files_part: is_workspace.then_some(empty),
                parts: Vec::new(),
                is_part: false,
            };
            let (space, epoch) = (signer.space_id(), u64::from(is_workspace));
            sign_snapshot_header(
                &signer, space, slice, workspace, epoch, 1, None, content, 1, author, None,
            )
        };
        assert!(sign(SliceKind::Coord, Some(empty)).is_err());
        assert!(sign(SliceKind::Coord, None).is_ok());
        let mut bundle = SnapshotBundle {
            header: sign(SliceKind::LeasedWorkspace, Some(empty)).unwrap(),
            directories: BTreeMap::from([(empty, Vec::new())]),
            manifests: BTreeMap::new(),
        };
        let bytes = encode_snapshot(&keys, &bundle).unwrap();
        assert_eq!(decode_snapshot(&keys, &bytes).unwrap(), bundle);
        let without = sign(SliceKind::LeasedWorkspace, None).unwrap();
        assert_ne!(without.signature, bundle.header.signature);
        bundle.header = sign(SliceKind::LeasedWorkspace, Some(Blake3Digest::hash(b"x"))).unwrap();
        assert!(bundle.validate_merkle().is_err(), "the tree is missing");
    }
}

# 03 — Sparse Storage Engine and S3 Protocol

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces

`kleya-spaced` separates eager, lightweight metadata replication from lazy, sub-file data hydration for the Merkle entities defined in [`01-domain-model.md`](01-domain-model.md). Every participating host caches the full namespace metadata tree in an embedded `redb` database while fetching file payload chunks on demand from online peers via `kleyad` or encrypted `.spack` packlets directly from S3-compatible object storage.

---

## Responsibilities

1. Maintain local transactional tables for slice roots, inodes, chunk manifests, packlet offset directories, and LRU cache accounting.
2. Split files larger than `65_536` bytes with FastCDC and address every chunk by its 32-byte `BLAKE3` digest.
3. Bundle dirty chunks into encrypted `4–16 MiB` `.spack` objects so small-file trees never incur per-file S3 request amplification.
4. Enforce causal upload ordering: all `.spack` objects referenced by a snapshot or VCS pointer reach S3 (or peer memory for peer-only announcements) before the pointer object is written.

---

## Chunking, Packlets and at-rest encryption

| File size | Representation in `InodeEntry` | Hydration cost |
|---|---|---|
| `0..=4_096` bytes | `Inline { data_b64 }` inside `.snap` | 0 additional fetches after snapshot load |
| `4_097..=65_536` bytes | `SingleChunk { blake3 }` | 1 chunk lookup |
| `> 65_536` bytes | `Chunked { manifest_blake3 }` (`InodeEntry.size` holds total bytes) | Byte-range binary search over `ChunkRef` `(offset, len, blake3)` entries; hydrates only touched chunks |

`kleya-spaced` encrypts data and metadata at rest across both S3-compatible object storage and local host NVMe disks using RFC 8439 `aws_lc_rs::aead::CHACHA20_POLY1305` (12-byte nonces) and a two-tier `BLAKE3` key hierarchy (`blake3::derive_key` with static compile-time context strings followed by `blake3::keyed_hash` / `BLAKE3-XOF`), eliminating `SHA-256`, `HMAC-SHA256`, and `HKDF-SHA256` from all Space protocols:

1. **Domain root derivation (`blake3::derive_key`).** From the 256-bit Space Master Key, `space-core` derives disjoint 256-bit domain keys using hardcoded ASCII context constants:
   - `k_obj_root = blake3::derive_key("kleya-space 2026-12 v1 s3-object-prf", &master_key)`
   - `k_name = blake3::derive_key("kleya-space 2026-12 v1 s3-name-mac", &master_key)`
   - `k_local_root = blake3::derive_key("kleya-space 2026-12 v1 local-disk-prf", &master_key)`
   - `k_wire_psk = blake3::derive_key("kleya-space 2026-12 v1 wire-psk", &master_key)`
2. **Remote S3 payload encryption (`k_obj`).** Every remote object generates a fresh 32-byte random `object_salt` (`aws_lc_rs::rand::SystemRandom`), computes `k_obj = blake3::keyed_hash(&k_obj_root, &object_salt)`, and seals payloads with `ChaCha20-Poly1305`:
   - **Control records** (`manifest.sealed`, `roots/*.sealed`, `peers/*.sealed`, `leases/*.sealed`, `commits/certs/*.sealed`, `commits/sigs/*.sealed`, `refs/op_heads/*.sealed`, `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize as `SealedEnvelope` JSON/CBOR documents (32-byte `salt_b64` + 12-byte `nonce_b64`) so workspace names, slice pointers, peer addresses, lease holders, commit certificates, and `jj` operation IDs remain ciphertext in S3.
   - **`SealedCredentials` packets** (`grants/current.sealed` and peer credential broadcasts) derive `k_creds = blake3::keyed_hash(&k_obj_root, &salt_32b)`, seal the serialized `SessionPacket` under a 12-byte `nonce_b64` with AAD `b"kleya-space-creds-v1\0" || space_id || b"\0" || generation || expires_be8`, and carry a root `HybridSignature`.
   - **`.snap` objects** (`snapshots/<blake3>.snap`, `refs/git_refs.snap`) prefix a 32-byte `object_salt` and compress a serialized CBOR bundle (`SnapshotHeader`, `children_blake3 -> Vec<InodeEntry>` directory tables, and `manifest_blake3 -> Vec<ChunkRef>` file chunk manifests) with zstd (level 3) before AEAD sealing at frame counter `0`.
   - **`.spack` objects** carry a 40-byte unencrypted framing prefix (`4-byte magic/version b"SPK\x01" || 4-byte big-endian u32 header_frame_len || 32-byte object_salt`), an AEAD-sealed zstd-compressed `PackletHeader` at bytes `40..(40 + header_frame_len)` (12-byte big-endian frame counter nonce `0`) listing `PackletIndexEntry` records, and sequential independently AEAD-sealed zstd-compressed chunk frames (`entries[i]` sealed under 12-byte big-endian frame counter nonce `i + 1`). `packlet_blake3` (and the `<blake3>` key in `packlets/<blake3>.spack`) equals `blake3::hash(b"kleya-space-packlet-v1\0" || object_salt || entries[0].chunk || ... || entries[N-1].chunk)`. Caching the decrypted header `(frame_offset, frame_len, frame_index)` locally lets any host fetch one 64 KiB chunk out of a 16 MiB packlet with a single HTTP `Range: bytes=<start>-<end>` request and verify `blake3(plaintext)` against the expected `Blake3Digest`.
3. **Remote S3 object-key anonymization (`k_name`).** `blake3::keyed_hash(&k_name, token.as_bytes())` maps `<workspace>`, `<endpoint_id>`, `<op_id>`, `<cert_id>`, `<payload_blake3>`, and `<workspace>:<fenced_epoch>:<holder>` to 64-char lowercase hex tokens in S3 paths (`leases/ws-<ws_mac>.sealed`, `peers/<endpoint_mac>.sealed`, `refs/op_heads/<op_mac>.sealed`, `commits/certs/<cert_mac>.sealed`, `commits/sigs/<payload_mac>.sealed`, `quarantine/<quarantine_mac>.sealed`), preventing bucket listings from leaking project structure, epoch numbers, certificate digests, or topology.
4. **Local host disk at-rest encryption (`k_local`).** On mount, `kleya-spaced` computes `k_local = blake3::keyed_hash(&k_local_root, &local_disk_salt_32b)` held only in `Zeroizing` RAM (on remote Nodes `local_disk_salt_32b` is ephemeral per daemon run; on operator workstations `local_disk_salt_32b` lives inside `KeyEnvelope` in the native credential store so encrypted warm caches survive restarts without placing keys on the filesystem):
   - **Local chunk LRU cache (`cache/`):** Stores cached chunks AEAD-sealed on NVMe and decrypts into memory during `NFSPROC3_READ`.
   - **Local `redb` database:** Seals all table value blobs (inodes, directory maps, inline `<= 4 KiB` file contents, cached `PackletHeader` directories, `createverf3` tokens, and offline ref/op journals) under `k_local` before `redb` transaction commit.
   - **Local workspace upper store (`upper/`):** Persists dirty Slice 3 workspace writes and in-place Slice 4 scratch files as `LOCAL_EXTENT_BYTES` (`65_536`-byte) AEAD-sealed extent blocks rather than plaintext host files. Stopping `kleya-spaced` or rebooting a remote Node leaves all local cache, metadata, and upper blocks cryptographically unreadable on disk.

---

## S3 prefix layout

```text
s3://<bucket>/<prefix>/
├── manifest.sealed                           # SealedEnvelope<SpaceManifest> (If-None-Match "*")
├── roots/
│   ├── union_cas.sealed                      # SealedEnvelope<SliceRoot> (If-Match ETag)
│   └── coord.sealed                          # SealedEnvelope<SliceRoot> (If-Match ETag)
├── peers/<endpoint_mac>.sealed               # SealedEnvelope<PeerPresence>
├── leases/ws-<ws_mac>.sealed                 # SealedEnvelope<WorkspaceLease> (If-Match ETag)
├── refs/
│   ├── op_heads/<op_mac>.sealed              # SealedEnvelope<OpHeadRecord> active jj head marker
│   ├── git_lock.sealed                       # SealedEnvelope<GitRefLock> (If-None-Match "*")
│   └── git_refs.snap                         # Encrypted snapshot of repo/.git/refs + packed-refs
├── grants/current.sealed                     # Optional expiring SealedCredentials packet
├── commits/
│   ├── certs/<cert_mac>.sealed               # SealedEnvelope<CommitSigningCert>
│   └── sigs/<payload_mac>.sealed             # SealedEnvelope<CommitAttestation>
├── quarantine/<quarantine_mac>.sealed        # SealedEnvelope<QuarantineRecord>
├── snapshots/<blake3>.snap                   # Immutable encrypted Merkle trees
└── packlets/<blake3>.spack                   # Immutable encrypted 4–16 MiB chunk bundles
```

---

## Hydration and locality prefetch flow

```text
NFSPROC3_READ(inode, offset, count)
  ├─▶ Lease-holder local upper extent exists? ──yes──▶ pread() + AEAD-open local 64 KiB extent (0 ms WAN)
  └─▶ Map [offset, offset+count) to ChunkRef slice
        ├─▶ Hit in local encrypted NVMe LRU cache? ──yes──▶ AEAD-open + return verified bytes
        └─▶ Miss:
              1. Query connected peers via kleyad-bridged kleya/space/1 stream (64 MiB window)
              2. If no direct peer path (or peer only reachable via throttled public relay
                 while S3 is reachable), issue S3 HTTP Range GET directly from kleya-spaced
              3. Decrypt frame, verify blake3(plaintext) == expected digest, seal into local LRU
              4. On first cold read in a directory, queue background batch prefetch of
                 sibling SingleChunk files (<= 64 KiB, max 32 files / 1 MiB per trigger)
```

---

## Assumptions and open questions

**Assumptions**

- S3 `Range` requests return HTTP `206 Partial Content` with deterministic byte offsets across AWS S3, Cloudflare R2, Tigris, and MinIO.

**Decisions**

- *Direct S3 access from `kleya-spaced`.* **Let `kleya-spaced` talk directly to S3 without proxying object bytes through `kleyad`.** Keeps `aws-sdk-s3` out of `kleyad` and `kleya` while letting cold reads continue transparently even if `kleyad` restarts.
- *Independent AEAD sealing per chunk frame inside `.spack`.* **Authenticate each chunk frame individually with `BLAKE3`-derived per-object subkeys and counter nonces rather than encrypting the 16 MiB packlet as one stream.** Enables random-access `Range` decryption of a single 64 KiB chunk without downloading the enclosing 16 MiB object while eliminating `HKDF-SHA256` and `HMAC-SHA256`.
- *Encrypt local cache, `redb` values, and upper extents under `k_local`.* **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers.

**Open questions**

- (None at this stage.)

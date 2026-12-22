# 03 — Sparse Storage Engine and S3 Protocol

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** spaces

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

## Authority of stored records

The domain keys that seal control records are shared by every grantee, so decrypting a record proves nothing about who may write it. Authority comes from the signature, the grant, and the time at which the store received the object (`Last-Modified`).

**Reading.** For each signed record, `kleya-spaced` takes `stored_at` from the same `GET` response that carried the bytes and accepts the record only if all of these hold:

1. The object was written with a single `PUT`. A multipart object is refused, because its `Last-Modified` is the time the upload was started. The reader asks for `partNumber=1` and refuses the object if the response has a parts count or its ETag ends in `-<number>`. Only signed records are read this way; `.snap` objects under `snapshots/` and `.spack` objects are checked by digest and may be multipart.
2. `|stored_at - record_time| <= RECORD_TIME_SKEW_SECONDS`, where `record_time` is the timestamp in the table below. This also applies to records signed by the root key, so that old bytes cannot be stored again as new.
3. For a record with a grant, `issued_at <= record_time < expires_at`, and the grant's role and `workspaces` permit the record.
4. The object is at the key derived from the record's own fields.

| Record | `record_time` | Grant required, and further rules |
|---|---|---|
| `WorkspaceLease` | `updated_at` | Writer for `workspace`. Must also pass the host's mark (see [**Lease marks**](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing)) |
| `QuarantineRecord` | `created_at` | Writer for `workspace` |
| `OpHeadRecord` | `created_at` | Writer for `workspace` |
| `SliceRoot` | `updated_at` | Writer with empty `workspaces` |
| `refs/git_refs.snap` header | `created_at` | Writer with empty `workspaces`; `slice = "coord"`, `workspace = null` |
| `CommitSigningCert` | `issued_at` | Writer for `workspace`; `expires_at` no later than the grant's |
| `PeerPresence` | `updated_at` | Any role. To connect to the peer, the grant must also be live now |
| `CommitAttestation` | `created_at` | Signed by the certificate's key. `created_at` lies within the certificate's validity. In place of rule 2: `created_at - RECORD_TIME_SKEW_SECONDS <= stored_at <= expires_at + RECORD_TIME_SKEW_SECONDS`, because an attestation may wait in the offline journal |

Three objects are not judged by storage time. `SpaceManifest` is signed by the root key and does not expire. `SealedCredentials` is signed by the root key and checked against the present. `GitRefLock` blocks other writers by its age alone (see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#git-git-worktree-mechanics)).

**Snapshots.** An object under `snapshots/` is named by its digest and gets its authority from the accepted record that names it, not from its own storage time. After the digest matches, the `SnapshotHeader` must have a valid signature, a grant that was live at `created_at`, and the same Space, slice and workspace as the naming record. Its `epoch` must not exceed the lease's `epoch`, or the `fenced_epoch` of a `QuarantineRecord`. It may be lower, because attaching or releasing a workspace raises the epoch and keeps the snapshot. The empty-workspace digest names no object and needs no header.

**Peers.** Nothing received over `kleya/space/1` carries authority. A host accepts a snapshot or chunk from a peer only by a digest reached from a record it accepted from the store. `AnnounceSnapshot` is a hint to read the store.

**Writing.** Immediately before signing a record, after all uploads it depends on, the writer asks the store for its time (the `Date` header of a `HEAD` for `manifest.sealed`; a `404` response also has one). `record_time` is the latest of the store's time, the grant's `issued_at`, and the timestamp of the record being replaced, if that record passed rules 1 to 4. The timestamp of a refused record is ignored, so no stored object can prevent its own replacement. A `WorkspaceLease` is dated at least one second after the lease it replaces, so that two leases of one epoch never have the same `updated_at`. The `created_at` of a `SnapshotHeader` is set in the same way, from the lease that the flush is about to replace. The writer refuses to sign if `record_time` is more than `RECORD_TIME_SKEW_SECONDS` ahead of the store's time, or if the grant has expired by the store's time. The `PUT`, with its retries, is limited to `RECORD_PUT_TIMEOUT_SECONDS`. After a timeout the writer reads the record back and treats the write as done only if the stored signature is the one it sent. A store response without a usable `Date` or `Last-Modified` is a storage error; the host's wall clock is never used instead.

**Signing commits offline.** `git` and `jj` need a signature at once, so a `CommitAttestation` is the only record that may be signed while the store cannot be reached. Its `created_at` is then the last time this daemon sampled from the store plus the monotonic time elapsed since. A sample always exists, because the daemon took one to sign the certificate. Time the host spent asleep may be missing from the estimate, which only makes `created_at` earlier. Signing is refused once the estimate reaches the certificate's `expires_at`. The attestation waits in the encrypted journal, which holds up to 4,096 of them, and is stored unchanged when the store can be reached again: before the next flush, when the workspace is attached again, or on unmount. The journal belongs to one run of the daemon, like edits that have not been flushed. If the daemon stops without reaching the store, the waiting attestations are lost, with a warning on `unmount --offline`, and those commits must be signed again. A store that does not answer within 5 seconds counts as one that cannot be reached, so that `git` and `jj` do not wait longer. If the store's time is then more than `RECORD_TIME_SKEW_SECONDS` past the certificate's `expires_at`, it is discarded with a warning instead, because it could never verify.

**Garbage collection.** A record that fails these rules stops `kleya space gc` before anything is deleted, and the command exits `74`. It is never treated as absent. `gc` checks lease marks where the host has them, and checks the header of every snapshot it follows.

**Copied buckets.** Copying objects gives them a new storage time. A reader verifies `manifest.sealed` before any other record. If `stored_at` lies within a `StoreCopyWindow` of that manifest, rule 2 becomes `record_time <= stored_at + RECORD_TIME_SKEW_SECONDS`, and the upper bound for an attestation is not applied. All other rules stay. See ["Recovery"](06-ipc-and-daemon.md#recovery).

**What this does not prevent.**

- For up to `RECORD_TIME_SKEW_SECONDS` after a grant expires, its holder can still write a record dated just before expiry.
- Someone with write access to the bucket can delete or overwrite objects. They cannot make other hosts accept new content, but they can make a workspace unavailable or stop `gc`.
- Someone who can delete object versions, or the provider itself, can bring back an older valid lease. Hosts with a mark refuse it; new hosts accept it. Once a new host has gone on from it and written a lease that is newer than a mark, the hosts with that mark accept that lease too.

Ending someone's access therefore means removing their bucket access as well as letting the grant expire.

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
- The store sets `Last-Modified` itself on an ordinary `PUT`, returns it in whole seconds on `GET` and `LIST`, returns `Date` on every response, and uses closely matching clocks for both. AWS documents that only S3 can set `Last-Modified`. S3 directory buckets are refused at configuration (names ending in `--x-s3` or `--xa-s3`), because `RenameObject` moves an object to a new key and keeps its old modification time.
- A store or bucket that lets a client supply the modification time, or receive replicas with their original time, gives that client the power to backdate records. Space members must not have that permission.
- Stores have not all been measured. Cloudflare documents part numbers, conditional writes and the multipart ETag suffix for R2, but not `Last-Modified` for multipart uploads, and no Tigris documentation of `Last-Modified` was found. The ETag check does not depend on either. MinIO's published source shows that an ordinary `PUT` can take a modification time from a request header, and that in its non-strict compatibility mode single `PUT` ETags end in `-1`, so that every record would be refused. The ignored contract tests in `crates/space-s3/tests/store_contract.rs` check these properties against a real bucket and should be run for each store before a release.

**Decisions**

- *Direct S3 access from `kleya-spaced`.* **Let `kleya-spaced` talk directly to S3 without proxying object bytes through `kleyad`.** Keeps `aws-sdk-s3` out of `kleyad` and `kleya` while letting cold reads continue transparently even if `kleyad` restarts.
- *Independent AEAD sealing per chunk frame inside `.spack`.* **Authenticate each chunk frame individually with `BLAKE3`-derived per-object subkeys and counter nonces rather than encrypting the 16 MiB packlet as one stream.** Enables random-access `Range` decryption of a single 64 KiB chunk without downloading the enclosing 16 MiB object while eliminating `HKDF-SHA256` and `HMAC-SHA256`.
- *Encrypt local cache, `redb` values, and upper extents under `k_local`.* **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers.
- *Store time instead of present time.* **Require the grant to have been live when the store received the record.** Checking against the present would make a workspace unreadable when its last writer's grant lapses. Checking the record's own timestamp lets the writer choose the answer.
- *Writers use the store's clock.* **Sample it for each signed record.** A host with a wrong clock would otherwise write a lease that nobody accepts, and find out only when the workspace is next opened.
- *A 300-second tolerance after expiry.* **Compare the grant with the record's timestamp, not with the storage time.** Checking the storage time directly would close the last five minutes, but an honest record signed seconds before expiry and stored just after it would make the workspace unreadable.
- *Offline commit signing.* **Estimate the store's time from the last sample instead of refusing.** An agent in `optimistic` mode must be able to commit while cut off. The certificate and the upload deadline still bound what the estimate can claim.
- *Copy windows are signed by the root key and kept in the manifest.* **Do not offer a local option to skip the check.** Every host then applies the same exception, limited to one period.
- *A failing record stops `gc`.* **Do not skip it.** Ignoring a record would delete the data it names.
- *S3 directory buckets are refused.* **Reject them at configuration.** Renaming keeps the old time, so a record prepared while a grant was live could be put in place after it expired.

**Open questions**

- Does any supported store other than S3 directory buckets offer a rename that keeps the modification time? The contract tests check it with the store's own rename request where one is given.

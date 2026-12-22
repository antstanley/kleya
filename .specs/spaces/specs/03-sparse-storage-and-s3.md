# 03 — Sparse Storage Engine and S3 Protocol

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** spaces

`kleya-spaced` separates eager, lightweight metadata replication from lazy, sub-file data hydration for the Merkle entities defined in [`01-domain-model.md`](01-domain-model.md). Every participating host caches the full namespace metadata tree in an embedded `redb` database while fetching file payload chunks on demand from online peers via `kleyad` or encrypted `.spack` packlets directly from S3-compatible object storage.

---

## Responsibilities

1. Maintain local transactional tables for slice roots, inodes, chunk manifests, packlet offset directories, and LRU cache accounting.
2. Split files larger than `65_536` bytes with FastCDC and address every chunk by its 32-byte `BLAKE3` digest.
3. Bundle dirty chunks into encrypted `4–16 MiB` `.spack` objects so small-file trees never incur per-file S3 request amplification.
4. Enforce causal upload ordering: all `.spack` objects referenced by a snapshot or VCS pointer reach S3 (or peer memory for peer-only announcements) before the pointer object is written.
5. Delete stored objects only through `kleya space gc`, and never one that a committed snapshot or a flush in progress needs.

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
   - **Local `redb` database:** Seals all table value blobs (inodes, directory maps, inline `<= 4 KiB` file contents, cached `PackletHeader` directories, `createverf3` tokens, and offline ref/op journals) under `k_local` before `redb` transaction commit. The index of materialised upper extents is a table keyed by `(inode, extent index)` with empty values; like inode numbers, these keys are not encrypted.
   - **Local workspace upper store (`upper/`):** Persists dirty Slice 3 workspace writes and in-place Slice 4 scratch files as `LOCAL_EXTENT_BYTES` (`65_536`-byte) AEAD-sealed extent blocks rather than plaintext host files. Stopping `kleya-spaced` or rebooting a remote Node leaves all local cache, metadata, and upper blocks cryptographically unreadable on disk. Grant expiry has the same effect until the Space is re-attached, because `k_local` is zeroized while the Space is suspended.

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
│   ├── git_lock.sealed                       # SealedEnvelope<GitRefLock> (If-None-Match "*", then If-Match)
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

**Garbage collection.** A record that fails these rules stops `kleya space gc` before anything is deleted, and the command exits `74`. It is never treated as absent. `gc` checks lease marks where the host has them, and checks the header of every snapshot that a record names. Snapshots that it keeps for another reason are not checked; see [Garbage collection](#garbage-collection).

**Copied buckets.** Copying objects gives them a new storage time. A reader verifies `manifest.sealed` before any other record. If `stored_at` lies within a `StoreCopyWindow` of that manifest, rule 2 becomes `record_time <= stored_at + RECORD_TIME_SKEW_SECONDS`, and the upper bound for an attestation is not applied. All other rules stay. See ["Recovery"](06-ipc-and-daemon.md#recovery).

**What this does not prevent.**

- For up to `RECORD_TIME_SKEW_SECONDS` after a grant expires, its holder can still write a record dated just before expiry.
- Someone with write access to the bucket can delete or overwrite objects. They cannot make other hosts accept new content, but they can make a workspace unavailable or stop `gc`.
- Someone who can delete object versions, or the provider itself, can bring back an older valid lease. Hosts with a mark refuse it; new hosts accept it. Once a new host has gone on from it and written a lease that is newer than a mark, the hosts with that mark accept that lease too.

Ending someone's access therefore means removing their bucket access as well as letting the grant expire.

---

## Snapshot commit and garbage collection

A snapshot is **complete** when its `.snap` object exists and every chunk it names is in at least one stored packlet. The empty-workspace digest, which the lease of a new workspace names, stands for no object and always counts as stored and complete. Every snapshot named by a `WorkspaceLease`, `SliceRoot` or `QuarantineRecord` is complete when it is committed and stays complete while it is named, except that a quarantine record published late can name unmodified files that are gone (see [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix)). The two sections below give the rules, and [Ordering argument](#ordering-argument) shows why they suffice.

`.snap` and `.spack` keys are never reused. Each object is sealed under a new random `object_salt`, so uploading the same content again produces a new key. An object's `Last-Modified` therefore dates its only upload, and deleting a key cannot affect a later flush.

### Flush

For each leased workspace the daemon keeps a **carry set**: the chunk digests that a flush may name without uploading. Attaching sets it to the chunks of the lease's `root_snapshot`, or to the empty set if that is the empty workspace.

1. Take the store's time as the start time, then build the tree. Modified files are chunked and uploaded in full. An unmodified hydrated file keeps its digests, but each digest outside the carry set is read from the local cache, a peer or S3, verified, and uploaded again in a new packlet. If a chunk cannot be read, the flush fails with `FlushIncomplete` naming the path, and commits nothing.
2. Upload the packlets, then the `.snap`. Its `parent_snapshot` is the last snapshot whose commit was confirmed.
3. Take the store's time again to date the lease, as [Authority of stored records](#authority-of-stored-records) requires. If it is more than `FLUSH_COMMIT_SECONDS_MAX` after the start time, fail with `FlushIncomplete` and commit nothing.
4. Reduce the carry set to the digests that are also in the new snapshot, then update the lease with `If-Match`. The reduced set is safe whether or not the update takes effect.
5. Confirm the commit. The store's time must still be within `FLUSH_COMMIT_SECONDS_MAX` of the start time and within `RECORD_TIME_SKEW_SECONDS` of the lease's timestamp, and every packlet and the `.snap` uploaded by this flush must exist. Only then does the carry set become the chunks of the new snapshot, and only then is the lease mark saved.
6. If confirmation fails, repeat from step 1 with new objects. After `FLUSH_COMMIT_ATTEMPTS_MAX` attempts the flush returns `FlushIncomplete`. Local data stays in place and the next flush uploads it again.

If the result of a lease update or release is unknown and reading the record back does not settle it, the operation fails and a later flush finds out. On an HTTP `412`, the flush reads the current lease:

- **An earlier update by this daemon took effect:** the lease has the daemon's epoch, endpoint and signing key. The daemon adopts its ETag, `updated_at` and snapshot. If it names the snapshot just uploaded, the flush continues at step 5, otherwise it repeats from step 1 as a further attempt.
- **An earlier release by this daemon took effect:** the lease has no holder, the next epoch and the daemon's signing key. The daemon attaches the workspace again without hydrating it, keeps the carry set, because a release keeps the snapshot, and repeats from step 1 as a further attempt.
- **Any other lease with a higher epoch** fences the workspace. The `QuarantineRecord` is published in place of the lease update and confirmed by steps 5 and 6.

Any future writer of `roots/*.sealed` or `refs/git_refs.snap` follows the same steps.

### Garbage collection

1. Acquire `refs/git_lock.sealed`, then take the store's time as the **GC start time**. Object ages compare two times from the same store and do not depend on the operator's clock. A dry run takes no lock.
2. Read every record under `leases/`, `roots/` and `quarantine/` and verify it as [Authority of stored records](#authority-of-stored-records) requires. A lease that this host has a mark for and that is not listed counts as missing.
3. List `snapshots/`. An object is **recent** until its age at the GC start time reaches `GC_RETENTION_SECONDS`. The live snapshots are those named by a record, the recent ones, and the `parent_snapshot` of each recent one if it is still listed.
4. Read each live snapshot, check that its `BLAKE3` digest equals its key, and collect the chunks it names. The header of a snapshot that a record names is verified against that record. The header of any other is not, because such a snapshot can only cause more to be kept. Add the chunks named by `refs/git_refs.snap` when it exists.
5. List `packlets/`. Keep recent packlets without reading them. Read the header of each older packlet, `RECOVER_READS_MAX` at a time, and keep the packlet when it holds any collected chunk.
6. Delete the remaining snapshots, then the remaining packlets. A dry run only reports them.

GC stops with `GcStopped`, and deletes nothing more, when it cannot be sure what is referenced: a listed record or live snapshot is missing, unreadable, fails its digest check or fails verification, a named snapshot does not exist, an older packlet's header is unreadable, or the lock is lost. The empty-workspace digest is exempt. The error names the object key and, when an object and not the store or the lock is the problem, `kleya space recover`. A listing that ends before its last page counts as failed. A record that cannot be verified is never treated as naming nothing. A dry run stops for the same reasons and with the same error; it has no lock to lose.

GC renews the lock with `If-Match` before the first store request that follows `GIT_LOCK_RENEW_SECONDS` since the last renewal, and also while a request takes longer than that. It goes by the monotonic and the wall clock of its host, whichever has moved further, so that time spent asleep counts. The lock keeps a collection from running beside another one, a Git ref update, or a repair by `kleya space recover --ws`. Flushes take no lock and are safe without it, as the next section shows. A repair is not: it names a snapshot that no record may name while it runs, so it holds the lock and checks the snapshot again (see ["Recovery"](06-ipc-and-daemon.md#recovery)).

### Ordering argument

Take one workspace, and let `H0` be the snapshot GC finds in its lease, with `H1`, `H2` and so on committed later. GC deletes nothing that any of them needs:

- **`H0`** and its chunks are live by steps 2 to 4, so no packlet holding one of them is deleted.
- **A later `.snap` object** was uploaded no more than `FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS` before the store received the lease, because readers refuse a lease whose own time differs further from that moment. The commit came after the GC start time. It is recent.
- **A chunk of a later snapshot** either was in every snapshot from `H0` onwards, and is live, or first reappeared in some later snapshot. The snapshot before that one did not contain it, so it was outside the carry set and was uploaded in a new packlet by that flush. That packlet is recent.

The conditional lease update proves that the snapshot whose chunks were carried was still the current one at the commit. For flushes, a deletion decision stays valid however late it is carried out, because no flush can come to need an old object that nothing names: it carries chunks only from the current snapshot, and otherwise uses new keys. The argument also holds if a store returns a lease that is out of date by up to `GC_RETENTION_SECONDS - FLUSH_COMMIT_SECONDS_MAX - RECORD_TIME_SKEW_SECONDS`, which is more than 17 hours.

A fenced host carries chunks from a snapshot that is no longer current. For the same 17 hours after that snapshot was replaced, its replacement is recent and names it as `parent_snapshot`, so its chunks are live. The same rule lets a host finish hydrating a snapshot that has just been replaced. Later than that, a host that has lost the workspace may no longer be able to read files of the replaced snapshot that it has neither modified nor cached.

| Interruption | State afterwards |
|---|---|
| Flush stops before the lease update | The old snapshot is current and complete. New objects are removed by a later GC |
| Lease update sent, result unknown | Either snapshot is current, and both are complete. The next flush resolves the `412` as above |
| Flush stops between commit and confirmation | The new snapshot is complete. A commit late enough to endanger it is refused by readers, as described below |
| GC stops while reading | Nothing was deleted. The lock expires after `GIT_LOCK_TTL_SECONDS` |
| GC stops while deleting | A part of the unneeded objects is gone. The next GC decides afresh |

One case needs an operator. A host can be suspended between steps 3 and 4 for so long that GC removes the new objects before the lease update is sent. Step 5 detects this and commits a new snapshot. If the host crashes first, the stored lease is dated too far from its storage time, so readers refuse it and GC stops. [`kleya space recover <name> --ws <ws>`](06-ipc-and-daemon.md#recovery) on that host then restores the last confirmed snapshot, which is still complete.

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

When an indexed packlet no longer exists, `kleya-spaced` drops it from the packlet index, rebuilds the index from the current `packlets/` listing, and looks the chunk up once more before reporting it missing. Another packlet may still hold the same chunk. A packlet that has disappeared since the listing, or whose header is damaged, is left out of the index with a warning, so that it does not hide the intact ones.

---

## Assumptions and open questions

**Assumptions**

- S3 `Range` requests return HTTP `206 Partial Content` with deterministic byte offsets across AWS S3, Cloudflare R2, Tigris, and MinIO.
- The store sets `Last-Modified` itself on an ordinary `PUT`, returns it in whole seconds on `GET` and `LIST`, returns `Date` on every response, and uses closely matching clocks for both. AWS documents that only S3 can set `Last-Modified`. S3 directory buckets are refused at configuration (names ending in `--x-s3` or `--xa-s3`), because `RenameObject` moves an object to a new key and keeps its old modification time.
- A store or bucket that lets a client supply the modification time, or receive replicas with their original time, gives that client the power to backdate records. Space members must not have that permission.
- Stores have not all been measured. Cloudflare documents part numbers, conditional writes and the multipart ETag suffix for R2, but not `Last-Modified` for multipart uploads, and no Tigris documentation of `Last-Modified` was found. The ETag check does not depend on either. MinIO's published source shows that an ordinary `PUT` can take a modification time from a request header, and that in its non-strict compatibility mode single `PUT` ETags end in `-1`, so that every record would be refused. The ignored contract tests in `crates/space-s3/tests/store_contract.rs` check these properties against a real bucket and should be run for each store before a release.
- Nothing except `kleya space gc` deletes objects under the Space prefix. A bucket lifecycle rule that expires objects breaks this.
- `Last-Modified` of an uploaded object is not earlier than a store time sampled before the upload began. A difference of minutes between a store's own clocks does not matter for garbage collection, because the margin is more than 17 hours.
- `refs/git_refs.snap` and `roots/*.sealed` have no writer yet. The rules for a flush bind the first change that adds one.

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
- *Age and carry rules instead of a shared lock.* **Flushes and GC never wait for each other.** A flush can take hours, and a lock held that long would block other hosts and would still have to be broken after a crash.
- *New keys instead of refreshing old objects.* **A flush that needs an old unreferenced chunk uploads it again in a new packlet.** Rewriting the old object would race with a deletion already decided, and identical content can keep the same ETag, so a conditional delete would not detect it.
- *GC time from the store.* **GC and flushes measure age and elapsed time by the store's clock.** A wrong clock on the operator's machine cannot make new objects look old.
- *No second reference check before each delete.* **GC decides once and then deletes.** Keys are never reused and chunks are carried only from the current snapshot, so an old unreferenced object cannot become needed after the decision. A second check would still leave a gap before the delete.
- *Retention and flush limits.* **24 hours and 6 hours.** A grant lasts 24 hours by default, so a longer flush would outlive it. The four-to-one ratio leaves room for stale reads and for hosts that are fenced late. The cost is up to a day of extra stored objects.
- *Fixed retention.* **No flag or setting shortens it.** A shorter value would remove the guarantee for every host, not only for the operator who set it.
- *Release the lock by overwriting it.* **Use `If-Match` on a record that expires at once.** Spaces already requires conditional writes from every store. Conditional deletes would be a new requirement.
- *A grant of four hours for GC.* **Longer than other short-lived grants.** GC reads the header of every old packlet, and renewal fails once the grant expires. The grant's key exists only in the worker's memory.

**Open questions**

- Does any supported store other than S3 directory buckets offer a rename that keeps the modification time? The contract tests check it with the store's own rename request where one is given.
- *Repeated uploads.* Every flush uploads all modified files again, even those unchanged since the last flush, so 24 hours of retention can hold many copies. Should a file that was flushed and not touched since become a carried file? The carry set would make that safe, but it changes local storage.

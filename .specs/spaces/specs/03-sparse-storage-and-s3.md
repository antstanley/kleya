# 03 — Sparse Storage Engine and S3 Protocol

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** spaces

`kleya-spaced` separates eager, lightweight metadata replication from lazy, sub-file data hydration for the Merkle entities defined in [`01-domain-model.md`](01-domain-model.md). Every participating host caches the full namespace metadata tree in an embedded `redb` database while fetching file payload chunks on demand from online peers via `kleyad` or encrypted `.spack` packlets directly from S3-compatible object storage.

---

## Responsibilities

1. Maintain local transactional tables for slice roots, inodes, chunk manifests, and packlet offset directories, and account for the local chunk cache.
2. Split files larger than `65_536` bytes with FastCDC and address every chunk by its 32-byte `BLAKE3` digest.
3. Bundle dirty chunks into encrypted `4–16 MiB` `.spack` objects so small-file trees never incur per-file S3 request amplification.
4. Enforce causal upload ordering: all `.spack` objects referenced by a snapshot or VCS pointer reach S3 (or peer memory for peer-only announcements) before the pointer object is written.
5. Delete stored snapshots, packlets and claims only through `kleya space gc`, and never one that a committed snapshot or a flush in progress needs, nor a claim that counts.

---

## Chunking, Packlets and at-rest encryption

| File size | Representation in `InodeEntry` | Hydration cost |
|---|---|---|
| `0..=1_024` bytes | `Inline { data_b64 }` inside `.snap` | 0 additional fetches after snapshot load |
| `1_025..=65_536` bytes | `SingleChunk { blake3 }` | 1 chunk lookup |
| `> 65_536` bytes | `Chunked { manifest_blake3 }` (`InodeEntry.size` holds total bytes) | Byte-range binary search over `ChunkRef` `(offset, len, blake3)` entries; hydrates only touched chunks |

`kleya-spaced` encrypts data and metadata at rest across both S3-compatible object storage and local host NVMe disks using RFC 8439 `aws_lc_rs::aead::CHACHA20_POLY1305` (12-byte nonces) and a two-tier `BLAKE3` key hierarchy (`blake3::derive_key` with static compile-time context strings followed by `blake3::keyed_hash` / `BLAKE3-XOF`), eliminating `SHA-256`, `HMAC-SHA256`, and `HKDF-SHA256` from all Space protocols:

1. **Domain root derivation (`blake3::derive_key`).** From the 256-bit Space Master Key, `space-core` derives disjoint 256-bit domain keys using hardcoded ASCII context constants:
   - `k_obj_root = blake3::derive_key("kleya-space 2026-12 v1 s3-object-prf", &(master_key || key_id))`
   - `k_name = blake3::derive_key("kleya-space 2026-12 v1 s3-name-mac", &master_key)`
   - `k_local_root = blake3::derive_key("kleya-space 2026-12 v1 local-disk-prf", &master_key)`
   - `k_wire_psk = blake3::derive_key("kleya-space 2026-12 v1 wire-psk", &(master_key || key_id))`

   `k_obj_root` and `k_wire_psk` belong to a key generation. Its `key_id` is 16 bytes, written as 32 lowercase hexadecimal characters in JSON. The first generation has 16 zero bytes, and each later one has random bytes chosen for its access record, so two different access records never share keys. `k_name` and `k_local_root` never change. Holding the keys of one generation gives no help in deriving those of another, because members never receive the Master Key.
2. **Remote S3 payload encryption (`k_obj`).** Every remote object generates a fresh 32-byte random `object_salt` (`aws_lc_rs::rand::SystemRandom`), computes `k_obj = blake3::keyed_hash(&k_obj_root, &object_salt)`, and seals payloads with `ChaCha20-Poly1305`:
   - **Control records** (`manifest.sealed`, `roots/*.sealed`, `peers/*.sealed`, `leases/*.sealed`, `commits/certs/*.sealed`, `commits/sigs/*.sealed`, `refs/op_heads/*.sealed`, `refs/claims/*.sealed`, `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize as `SealedEnvelope` JSON/CBOR documents (32-byte `salt_b64` + 12-byte `nonce_b64` + `key_id`) so workspace names, slice pointers, peer addresses, lease holders, commit certificates, claims, and `jj` operation IDs remain ciphertext in S3.
   - **`SealedCredentials` packets** (`grants/current.sealed` and peer credential broadcasts) derive `k_creds = blake3::keyed_hash(&k_obj_root, &salt_32b)`, seal the serialized `SessionPacket` under a 12-byte `nonce_b64` with AAD `b"kleya-space-creds-v1\0" || space_id || b"\0" || generation || expires_be8`, and carry a root `HybridSignature`.
   - **`.snap` objects** (`snapshots/<blake3>.snap`) prefix a 32-byte `object_salt` and the 16-byte `key_id`, and compress a serialized CBOR bundle (`SnapshotHeader`, `children_blake3 -> Vec<InodeEntry>` directory tables, and `manifest_blake3 -> Vec<ChunkRef>` file chunk manifests) with zstd (level 3) before AEAD sealing at frame counter `0`.
   - **`.spack` objects** carry a 56-byte unencrypted framing prefix (`4-byte magic/version b"SPK\x01" || 4-byte big-endian u32 header_frame_len || 32-byte object_salt || 16-byte key_id`), an AEAD-sealed zstd-compressed `PackletHeader` at bytes `56..(56 + header_frame_len)` (12-byte big-endian frame counter nonce `0`) listing `PackletIndexEntry` records, and sequential independently AEAD-sealed zstd-compressed chunk frames (`entries[i]` sealed under 12-byte big-endian frame counter nonce `i + 1`). `packlet_blake3` (and the `<blake3>` key in `packlets/<blake3>.spack`) equals `blake3::hash(b"kleya-space-packlet-v1\0" || object_salt || entries[0].chunk || ... || entries[N-1].chunk)`. Caching the decrypted header `(frame_offset, frame_len, frame_index)` locally lets any host fetch one 64 KiB chunk out of a 16 MiB packlet with a single HTTP `Range: bytes=<start>-<end>` request and verify `blake3(plaintext)` against the expected `Blake3Digest`.
   - **Generation of an object.** Every object names the generation whose `k_obj_root` sealed it. New objects always use the current one. Readers accept the current one and every one that it replaces. The ID is not part of any associated data: a changed one selects another key, and decryption fails. The associated data and nonces of all these objects stay as they are.
3. **Remote S3 object-key anonymization (`k_name`).** `blake3::keyed_hash(&k_name, token.as_bytes())` maps `<workspace>`, `<endpoint_id>`, `<op_id>`, `<cert_id>`, `<payload_blake3>`, `claim\0<name>` for the `<name>` of a claim, and `<workspace>:<fenced_epoch>:<holder>` to 64-char lowercase hex tokens in S3 paths (`leases/ws-<ws_mac>.sealed`, `peers/<endpoint_mac>.sealed`, `refs/op_heads/<op_mac>.sealed`, `refs/claims/<claim_mac>.sealed`, `commits/certs/<cert_mac>.sealed`, `commits/sigs/<payload_mac>.sealed`, `quarantine/<quarantine_mac>.sealed`), preventing bucket listings from leaking project structure, epoch numbers, certificate digests, or topology.
4. **Local host disk at-rest encryption (`k_local`).** On mount, `kleya-spaced` computes `k_local = blake3::keyed_hash(&k_local_root, &local_disk_salt_32b)` held only in `Zeroizing` RAM (`local_disk_salt_32b` is random per local store and kept in its [`LocalStoreRecord`](01-domain-model.md#entities). A stopped store is unreadable without the Space's `k_local_root`, which reaches a daemon only through `AttachGrant` and is never written to disk. A new store always gets a new salt):
   - **Local chunk LRU cache (`cache/`):** Stores cached chunks AEAD-sealed on NVMe and decrypts into memory during `NFSPROC3_READ`. A chunk's file is named by a keyed `BLAKE3` hash of its digest. Size, access order and digest of each chunk are recorded in `cache/index.redb`, a database of its own, with values sealed under `k_local`. Removing `cache/` loses nothing but cached chunks.
   - **Local `redb` database:** Seals all table value blobs (inodes, directory maps, inline file contents, cached `PackletHeader` directories, `createverf3` tokens, and the [base](02-namespace-and-vcs.md#shared-slices) of each shared ref and path) under `k_local` before `redb` transaction commit. The index of materialised upper extents is a table keyed by `(inode, extent index)` whose value is the number in the name of the extent's file; like inode numbers, neither is encrypted.
   - **Local workspace upper store (`upper/`):** Persists dirty Slice 3 workspace writes and the Slice 4 files in the mount, but not [host files](09-host-files.md), as `LOCAL_EXTENT_BYTES` (`65_536`-byte) AEAD-sealed extent blocks rather than plaintext host files. Stopping `kleya-spaced` or rebooting a remote Node leaves all local cache, metadata, and upper blocks cryptographically unreadable on disk. Grant expiry has the same effect until the Space is re-attached, because `k_local` is zeroized while the Space is suspended.

---

## S3 prefix layout

```text
s3://<bucket>/<prefix>/
├── manifest.sealed                           # SealedEnvelope<SpaceManifest> (If-None-Match "*")
├── access.signed                             # SpaceAccess, signed but not sealed (If-None-Match "*", then If-Match)
├── format.signed                            # SpaceFormat, signed but not sealed (If-None-Match "*", then If-Match)
├── access-held/
│   └── <key_id>.signed                       # SpaceAccess that access.signed neither equals nor replaces
├── roots/
│   ├── union_cas.sealed                      # SealedEnvelope<SliceRoot> (If-Match ETag)
│   └── coord.sealed                          # SealedEnvelope<SliceRoot> (If-Match ETag)
├── peers/<endpoint_mac>.sealed               # SealedEnvelope<PeerPresence>
├── leases/ws-<ws_mac>.sealed                 # SealedEnvelope<WorkspaceLease> (If-Match ETag)
├── refs/
│   ├── op_heads/<op_mac>.sealed              # SealedEnvelope<OpHeadRecord> active jj head marker
│   ├── claims/<claim_mac>.sealed             # SealedEnvelope<ClaimRecord> (If-None-Match "*", then If-Match)
│   ├── git_lock.sealed                       # SealedEnvelope<GitRefLock> (If-None-Match "*", then If-Match)
├── grants/current.sealed                     # Optional expiring SealedCredentials packet
├── commits/
│   ├── certs/<cert_mac>.sealed               # SealedEnvelope<CommitSigningCert>
│   └── sigs/<payload_mac>.sealed             # SealedEnvelope<CommitAttestation>
├── quarantine/<quarantine_mac>.sealed        # SealedEnvelope<QuarantineRecord>
├── snapshots/<blake3>.snap                   # Immutable encrypted Merkle trees
└── packlets/<blake3>.spack                   # Immutable encrypted 4–16 MiB chunk bundles
```

**Empty prefix.** A prefix is empty if no object has a name of the layout above directly below it: `manifest.sealed`, `access.signed`, `format.signed`, or anything under `access-held/`, `roots/`, `peers/`, `leases/`, `refs/`, `grants/`, `commits/`, `quarantine/`, `snapshots/` or `packlets/`. These names are the constant `SPACE_LAYOUT_NAMES`. Other objects do not count, so a prefix can hold a `README`, the empty object with which the S3 console shows a folder, or other Spaces under prefixes of their own. Deleted objects and earlier versions do not count either.

`kleya-spaced` asks for each name with one `ListObjectsV2` for `<prefix>/<name>` that returns at most one key, and stops at the first name in use. A page with fewer keys than were asked for that says that there are more is followed, because a bucket with versions can answer so where many objects were deleted. It needs `s3:ListBucket` for this prefix only, and never asks for the bucket as a whole. A name that cannot be listed makes the answer unknown, not empty.

---

## Authority of stored records

The domain keys that seal control records are shared by every grantee, so decrypting a record proves nothing about who may write it. Authority comes from the signature, the grant, and the time at which the store received the object (`Last-Modified`).

**Reading.** For each signed record, `kleya-spaced` takes `stored_at` from the same `GET` response that carried the bytes and accepts the record only if all of these hold:

1. The object was written with a single `PUT`. A multipart object is refused, because its `Last-Modified` is the time the upload was started. The reader asks for `partNumber=1` and refuses the object if the response has a parts count or its ETag ends in `-<number>`. Only signed records are read this way; `.snap` objects under `snapshots/` and `.spack` objects are checked by digest and may be multipart.
2. `|stored_at - record_time| <= RECORD_TIME_SKEW_SECONDS`, where `record_time` is the timestamp in the table below. This also applies to records signed by the root key, so that old bytes cannot be stored again as new.
3. For a record with a grant, `issued_at <= record_time < expires_at`, and the grant's role and `workspaces` permit the record.
4. The object is at the key derived from the record's own fields.
5. For a record whose grant the access record ends, `stored_at <= revoked_at`. There is no tolerance: a record that arrives a second later is refused, whatever its timestamp. See [Access record and key generations](#access-record-and-key-generations).

| Record | `record_time` | Grant required, and further rules |
|---|---|---|
| `WorkspaceLease` | `updated_at` | Writer for `workspace`. Must also pass the host's mark (see [**Lease marks**](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing)) |
| `QuarantineRecord` | `created_at` | Writer for `workspace` |
| `OpHeadRecord` | `created_at` | Writer with empty `workspaces` |
| `ClaimRecord` | `claimed_at` | Writer for `workspace`, or with empty `workspaces` if it is `null`. Whether it counts is decided separately (see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#coordination-in-shared)) |
| `SliceRoot` | `updated_at` | Writer with empty `workspaces`. Must also pass the host's [root mark](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing) |
| `CommitSigningCert` | `issued_at` | Writer for `workspace`; `expires_at` no later than the grant's |
| `PeerPresence` | `updated_at` | Any role. To connect to the peer, the grant must also be live now |
| `CommitAttestation` | `created_at` | Signed by the certificate's key. `created_at` lies within the certificate's validity. In place of rule 2: `created_at - RECORD_TIME_SKEW_SECONDS <= stored_at <= expires_at + RECORD_TIME_SKEW_SECONDS`, because an attestation may wait in the offline journal |

Five objects are not judged by storage time. `SpaceAccess` is signed by the root key and ordered by its `replaces` list. `SpaceFormat` is signed by the root key, and the highest number counts. `SpaceManifest` is signed by the root key and does not expire. `SealedCredentials` is signed by the root key and checked against the present. `GitRefLock` blocks other writers by its age alone (see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#git-git-worktree-mechanics)).

**Snapshots.** An object under `snapshots/` is named by its digest and gets its authority from the accepted record that names it, not from its own storage time. After the digest matches, the `SnapshotHeader` must have a valid signature, a grant that was live at `created_at`, and the same Space, slice and workspace as the naming record. Its `epoch` must not exceed the lease's `epoch`, or the `fenced_epoch` of a `QuarantineRecord`. It may be lower, because attaching or releasing a workspace raises the epoch and keeps the snapshot. The empty-workspace digest names no object and needs no header. The access record is applied to the record that names the snapshot, not to the header. `kleya space recover` can also take a snapshot from a lease mark or find one without a record. If the access record ends the grant in the header of such a snapshot, the store must have received the snapshot itself by `revoked_at`. The mark's `epoch` counts in any case.

**Peers.** Nothing received over `kleya/space/1` carries authority. A host accepts a snapshot or chunk from a peer only by a digest reached from a record it accepted from the store. `AnnounceSnapshot` is a hint to read the store.

**Writing.** Immediately before signing a record, after all uploads it depends on, the writer asks the store for its time (the `Date` header of a conditional `GET` for `access.signed`; a `304` or `404` response also has one). The same response shows whether the access record has changed, so that no record is signed by a member that has been revoked or under keys that have been replaced. Two writes do not wait for that: the `PeerPresence` of an attach, which has to be stored before the access record is read, and the release of the Git lock, which has no content. `record_time` is the latest of the store's time, the grant's `issued_at`, and the timestamp of the record being replaced, if that record passed rules 1 to 5. The timestamp of a refused record is ignored, so no stored object can prevent its own replacement. A `WorkspaceLease` is dated at least one second after the lease it replaces, so that two leases of one epoch never have the same `updated_at`. The `created_at` of a `SnapshotHeader` is set in the same way, from the lease that the flush is about to replace. The writer refuses to sign if `record_time` is more than `RECORD_TIME_SKEW_SECONDS` ahead of the store's time, or if the grant has expired by the store's time. The `PUT`, with its retries, is limited to `RECORD_PUT_TIMEOUT_SECONDS`. After a timeout or a `412` the writer reads the record back, because the client may have repeated a request whose first attempt took effect. The write is done only if the store holds the signature that was sent. It is refused only if the store answered `412` and is seen to hold something else, or nothing, that the condition of the write rules out. In every other case, for example if the read fails too, the result is a storage error that says that the write may have taken effect. A store response without a usable `Date` or `Last-Modified` is a storage error; the host's wall clock is never used instead.

**Signing commits offline.** `git` and `jj` need a signature at once, so a `CommitAttestation` is the only record that may be signed while the store cannot be reached. Its `created_at` is then the last time this daemon sampled from the store plus the monotonic time elapsed since. A sample always exists, because the daemon took one to sign the certificate. Time the host spent asleep may be missing from the estimate, which only makes `created_at` earlier. Signing is refused once the estimate reaches the certificate's `expires_at`. The attestation waits in the encrypted journal, which holds up to 4,096 of them, and is stored unchanged when the store can be reached again: before the next flush, when the workspace is attached again, or on unmount. The journal is part of the local store, which is [retained](05-loopback-nfs-and-recovery.md#retained-local-store) if the daemon stops while attestations wait. After a long stop they may arrive too late to be accepted, and those commits must be signed again. A store that does not answer within 5 seconds counts as one that cannot be reached, so that `git` and `jj` do not wait longer. If the store's time is then more than `RECORD_TIME_SKEW_SECONDS` past the certificate's `expires_at`, it is discarded with a warning instead, because it could never verify.

**Garbage collection.** A record that fails these rules stops `kleya space gc` before anything is deleted, and the command exits `74`. It is never treated as absent. A `ClaimRecord` is the exception: one that fails does not count as a claim and stops nothing. `gc` checks lease marks where the host has them, and checks the header of every snapshot that a record names. Snapshots that it keeps for another reason are not checked; see [Garbage collection](#garbage-collection).

**Copied buckets.** Copying objects gives them a new storage time. A reader verifies `manifest.sealed` before any other record. If `stored_at` lies within a `StoreCopyWindow` of that manifest, rule 2 becomes `record_time <= stored_at + RECORD_TIME_SKEW_SECONDS`, the upper bound for an attestation is not applied, and rule 5 becomes `record_time <= revoked_at`. All other rules stay. `kleya space recover` never proposes a window for a record that only rule 5 refuses, because its own time agrees with the storage time and nothing points to a copy. See ["Recovery"](06-ipc-and-daemon.md#recovery).

**What this does not prevent.**

- For up to `RECORD_TIME_SKEW_SECONDS` after a grant expires, its holder can still write a record dated just before expiry.
- Someone with write access to the bucket can delete or overwrite objects. They cannot make other hosts accept new content, but they can make a workspace unavailable or stop `gc`.
- Someone who can delete object versions, or the provider itself, can bring back an older valid lease. Hosts with a mark refuse it; new hosts accept it. Once a new host has gone on from it and written a lease that is newer than a mark, the hosts with that mark accept that lease too.

Ending someone's access therefore means revoking the grant, or letting it expire, and removing their bucket access.

---

## Access record and key generations

`access.signed` holds one `SpaceAccess` record, signed by the root key. Every change to it is one conditional `PUT` of a record with a new random `key_id`. A Space starts with no access record, in its first generation.

**Order of records.** `replaces` lists the key ID of every record that came before, oldest first. It starts with the ID of the first generation and ends with the ID of the record that the new one was made from. A record is **newer** than another if it lists the other. If neither of two records lists the other, they are in **conflict**: both were made from the same older one. That needs an older record to have been put back, or a new one to have been withheld, because the write is conditional. A record that ends a conflict lists what each of the conflicting ones lists, and then those records themselves. Each ID appears once, after those that its own record replaces. No rule depends on the order between the conflicting branches. No number or time decides which of two records is newer. Two machines can reach the same number separately, and one of the two may lack a revocation that the other has.

**Who is revoked.** A revocation names a member by its `<endpoint_mac>`, or everybody with `member = null`, the `key_id` of the record that added it, and `revoked_at` in the store's time. It ends every grant of that member, or of everybody, that does not list it in `revocations`. If several entries end a grant, the earliest `revoked_at` applies. The owner can therefore give the same host a new grant later, which lists the revocation and is not ended by it. A grant from a machine that had not seen the revocation does not list it and is ended. Clocks play no part in telling the two apart. Entries are never removed, because without them records stored after the revocation would count again. A newer record therefore contains every revocation of the records it replaces.

Only a record that [replaces lost ones](06-ipc-and-daemon.md#replacing-a-lost-access-record) revokes everybody. It cannot know whom the lost records had revoked, so it ends every grant that was given before it, also those of members that no object names. It can revoke single members too, each with an earlier `revoked_at` that the owner remembers. A record has one entry for each pair of `key_id` and `member`, and more than one entry of the same `key_id` only if one of them is for everybody.

**What a host accepts.** A record counts if the root signature verifies and `space_id` matches. What the host does with it depends on the copy it has. A host without a copy is in the first generation, which every record replaces. The host saves an accepted record as `<state_dir>/<space>/access.signed` before it uses it, replacing the file atomically and flushing it to disk. This copy plays the part that a lease mark plays for a lease. Only a missing file means that the host has no copy. A file that is damaged, larger than `ACCESS_RECORD_BYTES_MAX` or of another Space stops the operation with `Validation`, which names the file, and the stored record is not taken in its place. Deleting the file gives up what it protected: the host is then one without a copy.

| What the store has | What the host does |
|---|---|
| The same record as its copy, or a newer one | Accepts it |
| An older one, none, or one that does not verify, and the host has a copy | Keeps to its copy, stores it again with `If-Match` or `If-None-Match` on what it found, and logs a warning. If that write fails, the host still keeps to its copy |
| None, or one that does not verify, and the host has no copy | Stays in the first generation. If an object is there, it logs a warning |
| One in conflict with its copy | Keeps to its copy, judges grants and records by the revocations of both, and stores its copy as `access-held/<key_id>.signed` unless it is there already. Refuses to write or attach until a record appears that replaces both (`AccessRecordRejected`) |
| Nothing readable, because the store cannot be reached | Goes on with its copy. It cannot store anything anyway |

An attach needs one more thing. The grant must name the generation in use after this step or one that it replaces. Otherwise the host is being shown an older record than the operator saw, and it refuses to attach (`AccessRecordRejected`). If the host's own copy ends the grant, it reads the store before it refuses. The operator may not know that copy, and the host then stores it under `access-held/` and answers with the conflict.

**Held records.** An object under `access-held/` counts for nothing by itself, and no host reads it. It shows the owner's machine that a record exists which `access.signed` does not include. Every machine with the root key looks there before it acts, as [Revoking access and rotating keys](06-ipc-and-daemon.md#revoking-access-and-rotating-keys) describes. A host checks at every poll that its own is still there while the conflict lasts. No command deletes held records. Once a record replaces them, they are ignored without being read.

**When a host looks.** On attach, before each operation that reads or writes signed records, at the start of each flush, when it meets an object of a generation that it does not know, when the operator's `kleya` tells it to, and otherwise every `ACCESS_POLL_SECONDS`. While the store can be reached, a mounted Space reacts within about a minute. A read that is not answered within `ACCESS_READ_TIMEOUT` has failed, so that it cannot hold up later ones. The same limit holds when a worker command that failed looks whether a newer record is the reason.

**How members get new keys.** A member is live while its grant has not expired and no revocation ends it. Each member publishes its grant and its daemon's ML-KEM-768 key in `PeerPresence`. A new access record carries, for each live member, `k_obj_root` and `k_wire_psk` of the new generation, encapsulated under that key. A host that was offline finds them when it next reads the record. Later records carry the keys of their own generation to every live member again, so a host may miss any number of them. `details` holds `k_obj_root` of all earlier generations, so that a member can read older content. A host that finds no delivery for its endpoint and its two current keys, for example because its operator chose to publish without it, stays mounted. It serves what it can already decrypt, keeps edits locally, and fails each write with `KeysNotDelivered` until it is attached again. A daemon that has restarted needs a new attach in any case.

**Presence before access record.** Each time a daemon receives an `AttachGrant`, it stores its `PeerPresence` with that grant first and reads `access.signed` only afterwards. If the presence cannot be stored, the attach fails. The writer of a new access record looks for live members without a delivery before it writes and again after it. A host that attaches at the same moment is therefore either seen by one of these looks, or finds the new record and refuses its grant.

A host that receives keys publishes its `PeerPresence` again with the new `key_id`. If that fails, it tries again at every poll.

**Last good leases.** Until a revoked member loses its bucket access, it can replace the leases it held. Rule 5 refuses the replacements, and the leases they replaced are gone. `details` therefore keeps the workspace and the mark of each such lease as it was just before the revocation (see [Lease marks](01-domain-model.md#lifecycle-workspace-lease-and-partition-fencing)). If such a lease does not pass when the record is made, and the machine that makes it has a mark for the workspace, that mark is kept. Such a mark counts beside those of the host wherever `kleya-spaced worker` judges a lease: in `kleya space gc`, in `kleya space recover` with and without `--ws`, and when a lease is released or kept here. A workspace whose lease is missing or does not pass the mark therefore fails, and stops a collection, on every machine. A mark in `lease-marks.json` protects only its own host. For one workspace `details` has one entry, the newest. The next record drops it once the workspace has a lease that passes the rules and the marks and has no revoked holder.

**What is signed and sealed.** `||` joins bytes, and `space_id_hex` and `endpoint_id_hex` are 64 lowercase hexadecimal characters.

- **Signature of the record.** `HybridSignature` of the root key with the record tag `space-access`, over the canonical CBOR of the record without `signature`.
- **The object `access.signed`.** The JSON encoding of the record. Readers verify the signature over the canonical CBOR of the decoded fields, and refuse a field that is not in the schema.
- **Tokens.** `member` in a revocation or delivery is `<endpoint_mac>`, that is `blake3::keyed_hash(&k_name, endpoint_id_hex)`, as in `peers/<endpoint_mac>.sealed`. `member_keys_digest` is `blake3::hash` of the canonical CBOR array of two items: the member's `HybridSigningPublicKey` and its ML-KEM-768 key as a string of 1,184 bytes. A member whose signing key or ML-KEM-768 key has changed since a record was written therefore has no delivery in it.
- **A delivery.** The plaintext is `k_obj_root || k_wire_psk` of the record's `key_id`, 64 bytes. Each delivery has its own ML-KEM-768 encapsulation, and its key is `blake3::derive_key("kleya-space 2026-12 v1 mlkem768-subkey-wrap", shared_secret)`, as for an attach bundle. The associated data is `b"kleya-space-rekey-v1\0" || space_id_hex || b"\0" || endpoint_id_hex || b"\0" || member_keys_digest || key_id`, with the digest as 32 and the ID as 16 raw bytes. Its prefix keeps a delivery apart from an attach bundle, which uses `b"kleya-space-attach-v1\0"`. `sealed_keys_b64` is the base64 of a random 12-byte nonce, the `ChaCha20-Poly1305` ciphertext and its tag, 92 bytes in all.
- **`details`.** A `SealedEnvelope` under `k_obj_root` of the record's generation, with a random salt and nonce. The plaintext is the canonical CBOR of `AccessDetails`. The associated data is `b"kleya-space-access-details-v1\0" || space_id_hex || b"\0" || key_id`.
- **New fields in other records.** `key_id` in `SpaceGrant` and `SealedCredentials`, `revocations` in `SpaceGrant`, and `key_id` and `mlkem768_encaps_key_b64` in `PeerPresence`, are part of the canonical CBOR that the record's existing signature covers. A grant with a changed, added or missing entry in `revocations` therefore fails verification. The associated data of attach bundles and of `SealedCredentials` does not change.
- **IDs in canonical CBOR.** A `key_id` or `<endpoint_mac>` is a text string there, with the same lowercase hexadecimal characters as in JSON, like the digests in existing records. Key derivation, the associated data above, the prefixes of `.snap` and `.spack`, and the transcript of the peer tunnel use the 16 raw bytes of a `key_id`.

**What a rotation leaves alone.** Nothing stored is encrypted again, renamed or moved.

| Part | Across a rotation |
|---|---|
| Leases, lease marks, `peers/`, `refs/`, `commits/` and `quarantine/` names | Unchanged, because `k_name` is. A workspace has one lease object at all times |
| A flush in progress | If the generation changed since the flush began, it repeats from step 1 with the new keys, as a further attempt |
| Unmodified files | Keep their stored chunks, in the generation that sealed them. The carry set does not depend on generations |
| Git and `jj` refs, certificates and attestations | Records already stored stay valid, subject to rule 5. New ones use the current generation |
| The Git lock | Judged by its age alone, as before. One that a revoked member holds runs out after `GIT_LOCK_TTL_SECONDS` |
| Garbage collection and `kleya space recover` | Read all generations. A run that finds a newer access record starts again if it has changed nothing, and stops otherwise |
| `manifest.sealed` | Not rewritten by a rotation. `key_check_b64` is always computed with the first generation |
| Local store | `k_local_root` does not change, so a mounted or suspended Space keeps its local data |
| Peer tunnel | `k_wire_psk` changes. Two hosts connect only while both hold the same generation, and use the store until then |

**What this does not do.**

- A former member keeps what it has copied. If it can still read the bucket, it can also decrypt everything stored before the rotation, including files that later snapshots carry on unchanged, and any upload that a host began before it noticed the change.
- It can go on recognising the object names of members and workspaces that it knows or guesses, because `k_name` does not change.
- Write access to the bucket still lets it delete or overwrite objects, including `access.signed`. Hosts and machines that have seen the current record keep to it. One that has not cannot know that something is being withheld, unless its own grant names a generation that the record it finds does not list.
- The same holds for a machine with the root key. If it has never seen a revocation, and an older record is put back before it looks, it goes on from the older one. It can then still list the revoked member as live and send it keys. Those keys are of that machine's own record and open nothing that was sealed under the record with the revocation. They do open what is written by hosts that follow the other record. No host or machine that has seen the revocation accepts that record. The two are then in conflict, and the owner learns of it from the next command on either machine that can see both, from a command that reaches a host with the other record, and from `AccessRecordRejected` on that host. `kleya space rotate-keys` ends the conflict, and the revocation then ends every grant that the member got from the machine that did not know of it. If every holder of the record with the revocation is gone, nothing shows that it existed, except objects that were stored under its keys. The Master Key still opens those, once the owner has [replaced the lost record](06-ipc-and-daemon.md#replacing-a-lost-access-record), but whom it revoked is lost. The owner should therefore run `kleya space members` on another machine after a revocation, which gives that machine a copy.
- A member whose `PeerPresence` has been deleted from the bucket is not seen as live unless a lease names it. It gets no keys, keeps its data, and fails its writes with `KeysNotDelivered` until it is attached again. If it is a `paired` Node that answers, the command reports it.
- Readers of the bucket can see how many members were revoked and when, and how many received keys, but not who they are or which workspaces they held.
- Bucket credentials, and any session credentials the member received through the Space, must be removed or replaced at their issuer.
- A leaked Master Key or root key is not repaired by a rotation. That needs a new Space.

---

## Snapshot commit and garbage collection

A snapshot is **complete** when its `.snap` object and those of all its [parts](#snapshots-in-parts) exist, and every chunk that they name is in at least one stored packlet. The empty-workspace digest, which the lease of a new workspace names, stands for no object and always counts as stored and complete. Every snapshot named by a `WorkspaceLease`, `SliceRoot` or `QuarantineRecord` is complete when it is committed and stays complete while it is named, except that a quarantine record published late can name unmodified files that are gone (see [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix)). The two sections below give the rules, and [Ordering argument](#ordering-argument) shows why they suffice.

`.snap` and `.spack` keys are never reused. Each object is sealed under a new random `object_salt`, so uploading the same content again produces a new key. An object's `Last-Modified` therefore dates its only upload, and deleting a key cannot affect a later flush.

### Snapshots in parts

The snapshot of a workspace is stored as several `.snap` objects. Other hosts can so follow a [contribution](02-namespace-and-vcs.md#contributions) without the list of the files in the workspace, and nobody stores or reads a list again that is still the same.

| Object | Lists |
|---|---|
| The snapshot itself, the only one that a record names | The `listed_tree`: the current commit, the branches, the operation heads of `jj` and the newest other files of the contribution |
| Its `files_part` | The `root_tree` and the `worktree_tree`, which only the next holder needs |
| Its `parts` | The remaining files of the contribution, each in one of them |

**Nothing that is missing looks as if it was removed.** The signed header names each part by its digest, and `linked_tree` is the digest of the whole contribution, however it is divided. A reader puts the `listed_tree` and all `parts` together and compares. It is an error, and never an empty contribution or an empty workspace, if

- a part is missing, or is not what its digest says,
- a part is none, belongs to another workspace, or has a higher `epoch` than the snapshot,
- two of them have the same path, or together they do not have the digest in `linked_tree`,
- together they have more than `CONTRIBUTION_BYTES_MAX` of entries, which no writer stores, or
- the `files_part` has another `root_tree` or `worktree_tree` than the snapshot.

The host then takes nothing over and shows nothing new, a collection stops, and `kleya space recover` reports the snapshot as incomplete. So that the digest depends on nothing but the files, their modification times are 0 in a contribution, and its directories have no attributes. No reader uses either.

**Division.** Git objects, packs, and the store and operations of `jj` never change once they are written, and artifacts rarely do. Once those that no part has take `CONTRIBUTION_TAIL_BYTES` of entries, the next snapshot moves them into new parts of up to `LISTING_PART_BYTES`. Later snapshots name a part again for as long as the contribution has every file in it as it is. If one is gone, for example after `git gc`, the others are listed anew. When there are more than `CONTRIBUTION_PARTS_MERGE` parts below `CONTRIBUTION_PART_MIDDLE_BYTES`, they are put together, and so are those from there up to `CONTRIBUTION_PART_LARGE_BYTES`. A file is therefore listed a few times at most before it stays in a large part. No part has files of both `repo/` and `artifacts/`. The `files_part` is named again if neither the files nor the worktree have changed.

**Which parts are named again.** Only those of the snapshot that the lease names, and only if this host has confirmed that snapshot and other hosts accept its lease. This is the rule for the [carry set](#flush), and garbage collection relies on it in the same way. After a flush that could not be confirmed, under a refused lease and for a quarantine, all parts are stored again as new objects. If the parts of the last snapshot cannot be read, that is no failure: all of them are stored again.

A host keeps the sealed objects of the newest snapshot of each workspace in memory, up to 64 MiB in all, for its peers and because the next snapshot has most of the parts. What is missing there is read from a peer or the bucket, `SNAPSHOT_PARTS_AT_ONCE` objects at a time. The peers are asked first, one after the other. If none of them has sent the object after `SNAPSHOT_PEER_WAIT`, the bucket is asked as well, and the first of them to have it counts. If that is the bucket, the peer that was asked last is not asked for snapshots during `SNAPSHOT_PEER_REST`. A host whose session is open but which does not answer therefore delays nobody for long. Snapshots of the [shared slices](#shared-slice-publication) are read from the bucket only, because no host keeps them for others.

### Flush

**Edits.** An edit is any change to a name, to metadata or to content in what a snapshot of the workspace contains, in `ws/<ws>/` or in its `linked_tree`. No snapshot contains access times, so a `SETATTR3` that sets only one is no edit. The client of macOS sends that whenever a program maps a file to read it. A change of `repo/` or `artifacts/` that belongs in a [contribution](02-namespace-and-vcs.md#contributions) is an edit of each held workspace whose snapshot carries it. A change to a file with hard links is an edit in each workspace that has a name of it, and needs the right to write to all of them. Each NFS operation commits all its changes to names and inodes, and the mark that the workspace has edits, in one `redb` transaction. An edit is **unflushed** until a confirmed commit contains it. A change of the ignore patterns that the manifest has counts as an edit of every held workspace.

**When.** Each held workspace with unflushed edits is flushed in the background once it has been quiet for `SNAPSHOT_DEBOUNCE_MS`, or once its oldest unflushed edit is `FLUSH_DELAY_MAX_SECONDS` old, but not before the gap has passed since its last flush began. So is a workspace with a new lease mode to record, and one that a restarted daemon has not yet confirmed that it still holds. Any other workspace is not flushed, and causes no request to the bucket but its [heartbeats](05-loopback-nfs-and-recovery.md#lease-heartbeats-and-offline-limits). One flush runs per workspace at a time, and `BACKGROUND_FLUSHES_MAX` in the background of one daemon. All these times are taken from a clock that nobody can set and that does not count time asleep.

**Gap.** The gap is the longer of `FLUSH_INTERVAL_MIN_SECONDS` and the length of the last flush. Also, no flush begins before `FLUSH_SNAPSHOT_GAP_FACTOR` times what uploading the last snapshot with its new parts took, but at most `FLUSH_INTERVAL_MAX_SECONDS`, has passed since the flush began that uploaded them, whether or not that succeeded. A larger workspace or a slower connection is therefore flushed less often, and listings take about a quarter of the connection at most, unless that limit applies. The gap does not delay `unmount`, `ws flush` or `ws release`.

**Failure.** A background flush that fails is repeated after one second. The wait doubles with every further failure up to `FLUSH_RETRY_MAX_SECONDS`, and is as long as the failed flush within that limit. A new grant ends it. The edits stay local and the status names the reason, which is logged only when it changes. A flush goes on with the packlets that failed ones have uploaded, so a connection that keeps breaking still makes progress. It then has the start time of the first of them, for which these uploads are recent. It uses none that was begun more than half of `FLUSH_COMMIT_SECONDS_MAX` before, by the wall clock or the other one, nor one that was sealed under earlier keys or could not be confirmed.

**What it reads.** A snapshot contains the workspace as it was at one moment. Names, metadata and the list of each file's extents come from one `redb` read transaction, and `redb` keeps what that needs while the tree is walked. A changed extent is always written to a new file. The one that it replaces is kept until the flush has read the file it belongs to, also if that file is removed meanwhile. So no program waits while a flush reads or uploads, and no flush waits for a program. An edit made after this moment is in none of the snapshot and stays unflushed. A file whose stored content is known, because it was never changed here or not since it was last flushed, is not read.

If the volume is full, the extents that are kept only for flushes are given up. A flush then reads each such file as it is at that time, and programs that change this file wait until it is read. If the file has been removed or replaced as well, the flush fails and is repeated. Nothing has to be written to read a workspace, so a full volume does not keep it from being flushed.

**Beside other work.** The state of the daemon is locked only to begin a snapshot, to update the lease, for at most `LEASE_UPDATE_TIMEOUT`, and to record the result. Status, signing, `exec` and the end of the grant are not delayed otherwise. Each time the flush takes the lock again, it goes on only if the workspace is still held under the same lease, grant and keys, and else starts anew. A plain `unmount`, `ws flush` and `ws release` wait for a running flush and then flush what is left. `unmount --offline` and the end of the grant stop it at once, and wait up to `FLUSH_STOP_TIMEOUT` until its copies of the keys are zeroized.

For each leased workspace the daemon keeps a **carry set**: the chunk digests that a flush may name without uploading. Attaching sets it to the chunks of the lease's `root_snapshot`, or to the empty set if that is the empty workspace.

1. Check that the stored lease is the one that this host holds, and [give way](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) if another host has the workspace. If nothing is unflushed and there is no new lease mode, the flush is done. Otherwise take the store's time as the start time, then build the tree. Modified files are chunked, and the chunks outside the carry set are uploaded as soon as they fill a packlet, so the memory that a flush needs for contents does not grow with the amount edited. For the snapshot of a quarantine, files with local content are read and uploaded in full, whatever the carry set has, because the lease of the new holder may not keep their other chunks. An unmodified hydrated file keeps its digests, but each digest outside the carry set is read from the local cache, a peer or S3, verified, and uploaded again in a new packlet. If a chunk cannot be read, the flush fails with `FlushIncomplete` naming the path, and commits nothing.
2. Upload what is left of the packlets, then the new [parts](#snapshots-in-parts) of the snapshot, and last the snapshot itself. Its `parent_snapshot` is the last snapshot whose commit was confirmed. If the trees equal the last confirmed ones and the lease names that snapshot, upload neither. The lease is then updated only for a new mode, and the edits count as flushed.
3. Take the store's time again to date the lease, as [Authority of stored records](#authority-of-stored-records) requires. If it is more than `FLUSH_COMMIT_SECONDS_MAX` after the start time, fail with `FlushIncomplete` and commit nothing. If a newer access record has been accepted since the start time, repeat from step 1 with the new keys, as a further attempt. If it ends this host's grant, stop with `GrantRevoked`; the edits stay local.
4. [Store the content](#content-that-leaves-the-snapshots) of files that would lose it. Reduce the carry set to the digests that are also in the new snapshot, then update the lease with `If-Match`. The reduced set is safe whether or not the update takes effect. It is written to the local store before the update is sent.
5. Confirm the commit. The store's time must still be within `FLUSH_COMMIT_SECONDS_MAX` of the start time and within `RECORD_TIME_SKEW_SECONDS` of the lease's timestamp, and every packlet and every `.snap` uploaded by this flush must exist. Only then does the carry set become the chunks of the new snapshot, and only then is the lease mark saved. The confirmed lease and the new carry set are written to the local store in one transaction. It also clears the edit marks, unless the workspace was changed since the moment of the snapshot. Extents are given up only after that.
6. If confirmation fails, repeat from step 1 with new objects. After `FLUSH_COMMIT_ATTEMPTS_MAX` attempts the flush returns `FlushIncomplete`. Local data stays in place and the next flush uploads it again.

If the result of a lease update or release is unknown and reading the record back does not settle it, the operation fails and a later flush finds out. Until then the workspace keeps its lease and its edits, and is not fenced. On an HTTP `412`, the flush reads the current lease:

- **An earlier update by this daemon took effect:** the lease has the daemon's epoch, endpoint and signing key. The daemon adopts its ETag, `updated_at` and snapshot. If it names the snapshot just uploaded, the flush continues at step 5, otherwise it repeats from step 1 as a further attempt.
- **An earlier release by this daemon took effect:** the lease has no holder, the next epoch and the daemon's signing key. The daemon attaches the workspace again without hydrating it, keeps the carry set, because a release keeps the snapshot, and repeats from step 1 as a further attempt.
- **The daemon had already attached it again:** the lease has the daemon's endpoint and signing key, the snapshot it held, and an epoch two higher, one for the release and one for the new lease. The daemon goes on from it as from an earlier update, with a new certificate for commits, because a certificate names the epoch.
- **Any other lease with a higher epoch** [fences](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) the workspace. The `QuarantineRecord` is published in place of the lease update and confirmed by steps 5 and 6.

A signing key ends with its daemon. A daemon that [resumes](05-loopback-nfs-and-recovery.md#retained-local-store) a local store also counts the epochs and keys that earlier daemons of this host recorded there as its own.

A writer of `roots/*.sealed` follows the same steps, as described in [Shared slice publication](#shared-slice-publication).

#### Contributions in a flush

`worktree_tree` and `linked_tree` are built after the tree of the workspace, from the same `redb` read transaction, and their chunks go into the same packlets. If that fails, the flush goes on with those of the snapshot that the lease names, and the contribution is built again later, after the waits of a failed flush. If any object of that snapshot is lost as well, the new one says that it [lacks its contribution](01-domain-model.md#entities) until then, so other hosts go on to show the last one. One thing does make the flush fail: a workspace taken from another host whose contribution has not been [taken over](02-namespace-and-vcs.md#contributions) yet, and whose old contribution cannot be read in full. Its new snapshot would lose the other host's commits. A flush also fails, and is repeated, while the snapshot that the lease names cannot be reached. `ws flush`, `ws release` and a plain `unmount` also fail if a contribution cannot be stored, after the files of the workspace have been.

#### Flushed files and their extents

After a commit is confirmed, each file that the flush has read and whose content is unchanged since counts as **flushed**. In transactions of up to `FLUSHED_BATCH_FILES` files, the stored payload and chunk list are noted on the inode. Later flushes use them and neither read nor upload the file again. If the daemon stops before that, the next flush reads the file once more and uploads only chunks that the carry set lacks.

A flushed file keeps its local extents until it has not been changed for `RECLAIM_QUIET_SECONDS`, counted from its `ctime`, so a file that is written repeatedly stays local and can be changed offline. The daemon looks for such files every `RECLAIM_POLL_INTERVAL`. It first copies their chunks into the cache, where they are ordinary entries that can be evicted. Then, in one transaction for up to `RECLAIM_BATCH_FILES` files and under their exclusive inode locks, it checks again that each is flushed and unchanged, clears `has_extents` and removes the extents. From then on the file is a remote one. A file keeps its extents while

- it is in use by another operation, until the next look,
- the packlet index has not one of its chunks, for example because the index is full, as this host could then not read the chunk from S3 again,
- a [rule](#hydration-source-selection) keeps this host from reading chunks from `s3`, or
- one of its chunks is in no carry set on this host. This is checked under the same lock under which a chunk [leaves the carry sets](#content-that-leaves-the-snapshots), so no file becomes remote in between.

**Full disk.** When a write finds too little space, flushed files give up their extents without a wait, oldest change first and without a copy in the cache, until the write and the store's own reserve fit. At most `RECLAIM_SCAN_FILES_MAX` files are looked at for one write. If that is not enough, the extents that are kept for running flushes go too. The write is then repeated once. Unflushed extents are never given up and do not count against `cache_max_gib`.

Extents that no inode refers to, such as those kept for a flush when the daemon was killed, are removed when the store is next opened.

#### Content that leaves the snapshots

The bucket keeps a chunk for this host only while a carry set has it. An unmodified file can have its content in the bucket alone and still be moved to where no snapshot contains it: to an ignored directory, `shared/`, `artifacts/`, `repo/` or another workspace. So before a chunk leaves the last carry set on this host that has it, the daemon stores the content of each such file in the local store, from the cache, a peer or S3. Content that no packlet has any more, or that is damaged, holds nothing up. If that cannot be told, because the bucket does not answer or a packlet has a key that this host does not have, the operation fails and the carry set stays as it is. This happens in step 4 of a flush, and when a workspace is released, fenced or found to be taken. In the last three cases it does not cover the files of the workspace itself, which are then only shown, nor ever those of a workspace that this host does not hold.

If the content cannot be fetched, the operation fails before it changes anything, and is repeated by the next one. Content that is stored nowhere any more, or is damaged, is logged and holds nothing up. A chunk in the local cache is therefore never the only copy, and can be evicted at any time.

### Shared slice publication

A host with an unlimited grant publishes the [shared slices](02-namespace-and-vcs.md#shared-slices), and every host applies them. `union-cas` holds the Git objects, the store and the operations of `jj`, and `artifacts/`. `coord` holds the effective Git refs as one sorted file in `packed-refs` format, with symbolic refs such as `HEAD` as files beside it because that format cannot hold them, the shared keys of the Git config, the heads of the commit tables of `jj`, and `shared/` without `claims/`. The paths in both are those of the mount.

**When.** One pass publishes what this host has changed and applies what others have. It runs when a shared change is due by the rules that a [flush](#flush) follows, when the Space is mounted, when a workspace is attached, when a peer announces a snapshot or an operation head, and every `SHARED_POLL_SECONDS`, but at most every `SHARED_PASS_GAP`. The flush of a workspace waits up to `SHARED_FIRST_TIMEOUT` for a pass, because its `head` and index can name objects that are to be published. If the pass takes longer or fails, the workspace is flushed all the same and contributes the objects that the shared slices lack, so a problem with the repository does not stop edits from being saved. Each confirmed root, and each change of the operation heads, is [announced](04-mesh-and-credentials.md#announcements) to peers. A pass that only applies announces nothing. No lock on files, and no lock on the state of the daemon, is held during requests to the store or while Git or `jj` runs, because these read through the mount.

**Publish.** One `redb` read transaction captures refs, names of objects and `shared/` together. Git and `jj` write objects first and replace refs by renaming, so every captured ref has its objects. The order is:

1. New chunks, then the `union-cas` snapshot and root.
2. The `coord` snapshot and root.
3. The workspace snapshots and their leases.
4. New `refs/op_heads/` records, then deletion of those that they replace.

**Updating a root** follows the steps of [Flush](#flush), including the time limits, the confirmation and the marks. The daemon merges its changes into the current stored snapshot, uploads the result and writes the root with `If-Match` and `seq + 1`, or with `If-None-Match: "*"` and `seq = 1` if there is none. `parent_snapshot` names the snapshot that is replaced, whichever host wrote it, so that a host still hydrating that one can finish. The carry set is the chunks of the root that is replaced and those uploaded by this publication. On `412` the daemon merges again with the new root and uploads every chunk that has left the carry set, up to `SLICE_CAS_ATTEMPTS_MAX` attempts with a random delay between them. Before the root is sent, the bases note what it is to hold. If the answer is lost, or the daemon stops, the next pass finds the snapshot in the root or among its `previous` ones and knows what became of it. If a root cannot be confirmed, the chunks uploaded for it do not count as carried, and the next root names them only after they were uploaded again.

**Listings in parts.** Objects are never removed from `union-cas`, so its listing only grows. Once the entries for `repo/` in the snapshot take `LISTING_PART_BYTES`, the next publication moves them into further snapshots, its `parts`, which no publication has to write again. A publication therefore uploads at most about `LISTING_PART_BYTES` of listing beside one new part, however large the repository is. At `LISTING_PARTS_MAX` parts publication fails, and `status` says so. A root is complete only if all parts are.

- **A pack is never divided.** The `.pack`, `.idx` and `.rev` files of one Git pack go into the same snapshot. If they are larger together than `LISTING_PART_BYTES`, they have a part of their own.
- **A reader takes all listings together.** Versions up to `v0.1.0-rc.9` divided packs, and dropped the two halves when they read them. A pack counts if any snapshots of the root have its `.pack` and its `.idx` between them. If one snapshot has both, other files of that pack elsewhere are ignored. A host takes the same divided packs in once, so that they do not come back after a `git gc` there. A host that may publish then lists such a pack as a whole in the next root, for hosts of these versions, and uploads nothing again. Until that root is confirmed, `repo/` counts as unpublished there.
- **Only what is listed counts as shared.** Whenever a host that may publish reads a new root, it compares its files with all listings. A file that it had noted as shared and that no listing has is noted as shared no longer, and `repo/` counts as unpublished. The same pass then publishes a loose object or pack if a ref needs something in it, and every operation, view and table of `jj`. Objects that no ref needs stay on the host.

**Apply.** A host reads in the opposite order (operation heads, `coord`, `union-cas`) and applies objects first, then refs and other names, then operation heads, so nothing refers to an object that is not yet visible. Contents hydrate on demand. A ref or operation head whose objects are missing is not applied and is reported. Other refs are applied all the same, but operation heads [wait](02-namespace-and-vcs.md#shared-slices) for one that is missing, unless it is a mark of `jj` that they do not need. A pass that begins by publishing heads of the last one applies only heads that the bucket had before the last one looked at the refs. A copy of a diverged ref that cannot be made keeps only that ref waiting, also if the copy has a later commit than the ref. Only records whose ETag has changed are downloaded. A host keeps what it last applied from a record that is now missing or refused.

- A file of the host that a program has changed or removed since the pass has read it is not replaced. The rest of the pass is repeated.
- Files in `artifacts/` and `shared/` are merged by path as [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#local-scratch-slice-4-and-artifacts-slice-1) says. The changes to one area are made in small transactions, so programs do not wait for all of them.
- Of the Git config, only the shared keys are changed, by `git config` on a copy.
- Files that no host publishes, such as those in `artifacts/.ws/` or `shared/claims/`, are ignored if a listing names them.

**Changes of names in `shared/`** replace the `coord` root in the same way, but one call at a time and without a merge, as described in [Coordination in `shared/`](02-namespace-and-vcs.md#coordination-in-shared). A pass gives way to them: it holds the turn to replace the root only while it does so. If a call has changed `shared/` since the pass has read it, the pass begins again, and the second time it keeps the turn.

**Failure.** A pass that fails is repeated after the waits of a failed [flush](#flush). `unmount` publishes before it releases workspaces, and fails if that does. The [teardown](05-loopback-nfs-and-recovery.md#teardown-and-grant-expiry) at the end of a grant publishes as well if there is time.

### Format of the shared data

`format.signed` holds one `SpaceFormat`: the highest format that a host with access to the Space may store. Without it, that is format 1. It is signed by the root key and, like `access.signed`, not sealed, so that a host can read it whatever keys it has. The number only goes up. A `kleya-spaced` reads the data of every format up to its own `SPACE_FORMAT`. It is **outdated** for a Space with a higher one.

**Raising it.** A `kleya-spaced` can store nothing without a grant, and needs a new one after each start. So `kleya` raises the record before it hands out a grant, and the record is there before the first object of a new format is. `EnrollInfo` has the `format` of the daemon, and one that does not send it is from before format 2.

| Format of the daemon | What `kleya` does before it signs the grant |
|---|---|
| Higher than the record, and not higher than that of this `kleya` | Raises the record to it |
| Not higher than the record | Leaves the record. If the daemon is outdated, the grant is signed all the same, because edits wait there, and stderr says what [`status`](06-ipc-and-daemon.md#kleya-space-command-mapping) says |
| Higher than that of this `kleya` | Signs no grant and exits `2`: this `kleya` has to be updated first. Otherwise a Node could name any number and stop all other hosts |
| None, and the Space has a record | Signs no grant and exits `2`, with the commands that update that daemon. It would not notice that it is outdated. Without a live grant it refuses a plain `unmount` while edits wait, so the message names `--offline` too |

The same is done for `kleya` itself before a worker command that stores signed records, which are `recover` with a repair, `revoke` and `rotate-keys`. The worker reads the record and writes it with `If-Match` or `If-None-Match: "*"`, reads it back as [every other](#authority-of-stored-records), and after a `412` begins again. If that fails, the command ends with `Io` (74), and nothing was signed.

In an [empty prefix](#s3-prefix-layout) the worker stores nothing and answers with format 1, because the settings may name a wrong place. The attach then [refuses a Space of which nothing is there](06-ipc-and-daemon.md#kleya-space-command-mapping). If it succeeds, because the host still has the Space, `kleya` raises the record right after it.

**Reading it.** Data first, then the format. Whoever has read what another host has stored reads this record afterwards, and only then uses the data:

- Each pass over the shared slices reads the roots and lists what else it needs, then reads this record, with `If-None-Match`, so an unchanged one costs one small request. After a `412` for a root both are read again. A call in `shared/` that replaces the `coord` root does the same if the root is not the one of the last pass.
- An attach of a workspace that this host does not hold, a takeover and the restore of a quarantine read it after the lease or the record.
- Whoever meets a record or snapshot that is missing, cannot be read or does not verify reads it before anything is repaired, replaced or deleted for that reason. This holds for a root, for a claim that would be written over, and for `gc` and `recover`. An attach that cannot read `manifest.sealed` reads it too, and then fails with the message of an outdated host. If the Space has a higher format, the object is newer and not damaged.

A host without a mount and one with a local copy follow the same rules.

**Why that is enough.** The record is stored before the first object of the new format. A host that has read such an object therefore finds the record. One that has read the state before it, and writes afterwards, writes with a condition: its `PUT` of a root fails with `412`, or it was first, and the newer host merges with data of a format that it knows. Operation heads have no condition. One that an outdated host was writing at that moment is one more head, which `jj` merges.

**A record that is lost or put back.** A host keeps its copy at `<state_dir>/<space>/format.signed`, beside that of `access.signed` and by the same rules. If the store has a lower one, none, or one that does not verify, the host goes by its copy and stores that again. A host without a copy takes a record that does not verify for none, and logs a warning.

**Worker commands.** `gc`, `recover`, `revoke` and `rotate-keys` of an outdated `kleya` store and delete nothing and exit `2`, because `kleya` cannot tell what newer data refers to. `recover` without a repair and `members` say on stderr that what they report as unreadable may be newer.

### Garbage collection

1. Acquire `refs/git_lock.sealed`, then take the store's time as the **GC start time**. Object ages compare two times from the same store and do not depend on the operator's clock. A dry run takes no lock.
2. Read every record under `leases/`, `roots/` and `quarantine/` and verify it as [Authority of stored records](#authority-of-stored-records) requires. A lease that this host has a mark for and that is not listed counts as missing. A root is compared with this host's mark like a lease, and a `coord` root without a `union-cas` root counts as a missing `union-cas` root. A record that rule 5 refuses stops the collection like any other. The marks kept in `details` of the access record count beside those of this host: if the workspace has no lease, or one that does not pass, the collection stops, and a snapshot that only `details` names is not lost.
3. List `snapshots/`. An object is **recent** until its age at the GC start time reaches `GC_RETENTION_SECONDS`. The live snapshots are those named by a record, the recent ones, and the `parent_snapshot` of each recent one if it is still listed, each with all its [parts](#snapshots-in-parts). The `parent_snapshot` of a snapshot that a `QuarantineRecord` names is kept too if it is still listed, with its parts but not the chunks that they name. A [restore](05-loopback-nfs-and-recovery.md#restoring-and-deleting-a-quarantine) compares the lists of files, and needs no content of the older one. If its bytes do not match its key, it is kept as it is and the run goes on, because a restore can do without it.
4. Read each live snapshot whose chunks are kept, check that its `BLAKE3` digest equals its key, and collect the chunks it names. The header of a snapshot that a record names is verified against that record. The header of any other is not, because such a snapshot can only cause more to be kept.
5. List `packlets/`. Keep recent packlets without reading them. Read the header of each older packlet, `RECOVER_READS_MAX` at a time, and keep the packlet when it holds any collected chunk.
6. List `refs/claims/`. Pick each record whose age at the GC start time has reached `CLAIM_RETENTION_SECONDS`, unless it is a claim that still counts. Age is the store's modification time, as for other objects. A record that cannot be read or verified is picked by age alone and does not stop the collection, because a claim names no other object.
7. Delete the remaining snapshots, then the remaining packlets, then the picked claim records. A dry run only reports how many there are of each.

GC stops with `GcStopped`, and deletes nothing more, when it cannot be sure what is referenced: a listed record or live snapshot is missing, unreadable, fails its digest check or fails verification, a named snapshot does not exist, an older packlet's header is unreadable, or the lock is lost. The empty-workspace digest is exempt. The error names the object key and, when an object and not the store or the lock is the problem, `kleya space recover`. A listing that ends before its last page counts as failed. A record that cannot be verified is never treated as naming nothing. A dry run stops for the same reasons and with the same error; it has no lock to lose.

GC renews the lock with `If-Match` before the first store request that follows `GIT_LOCK_RENEW_SECONDS` since the last renewal, and also while a request takes longer than that. It goes by the monotonic and the wall clock of its host, whichever has moved further, so that time spent asleep counts. The request goes on while the lock is renewed, because requests can wait for each other inside the store's client, for example while one of them loads new credentials for all. A renewal that has begun is completed even if the request ends first. A renewal or a release that takes longer than `RECORD_PUT_TIMEOUT_SECONDS` counts as failed. If the renewal fails, the request beside it is abandoned; only a `PUT` goes on, for at most as long again. A deletion is abandoned when the last renewal is `GIT_LOCK_TTL_SECONDS - GIT_LOCK_RENEW_SECONDS` old, and sent again once the lock is renewed, so that none leaves the host after the lock has ended. The lock keeps a collection from running beside another one, the [replacement of an old claim record](02-namespace-and-vcs.md#coordination-in-shared), or a repair by `kleya space recover`. Flushes and publications take no lock and are safe without it, as the next section shows. A repair is not: it names a snapshot that no record may name while it runs, so it holds the lock and checks the snapshot again (see ["Recovery"](06-ipc-and-daemon.md#recovery)).

### Ordering argument

The argument is the same for a workspace and for a shared slice, whose root takes the place of the lease. Take one workspace, and let `H0` be the snapshot GC finds in its lease, with `H1`, `H2` and so on committed later. GC deletes nothing that any of them needs:

- **`H0`** and its chunks are live by steps 2 to 4, so no packlet holding one of them is deleted.
- **A part of a later snapshot** either was a part of every snapshot from `H0` onwards, and is live, or was uploaded by a flush after `H0`, because a flush names again only parts of the snapshot that its lease update replaces.
- **Any other later `.snap` object**, and each new part, was uploaded no more than `FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS` before the store received the lease, because readers refuse a lease whose own time differs further from that moment. The commit came after the GC start time. It is recent.
- **A chunk of a later snapshot** either was in every snapshot from `H0` onwards, and is live, or first reappeared in some later snapshot. The snapshot before that one did not contain it, so it was outside the carry set and was uploaded in a new packlet by that flush. That packlet is recent.

The conditional lease update proves that the snapshot whose chunks were carried was still the current one at the commit. For flushes, a deletion decision stays valid however late it is carried out, because no flush can come to need an old object that nothing names: it carries chunks only from the current snapshot, and otherwise uses new keys. The argument also holds if a store returns a lease that is out of date by up to `GC_RETENTION_SECONDS - FLUSH_COMMIT_SECONDS_MAX - RECORD_TIME_SKEW_SECONDS`, which is more than 17 hours.

A fenced host carries chunks from a snapshot that is no longer current. For the same 17 hours after that snapshot was replaced, its replacement is recent and names it as `parent_snapshot`, so its parts and chunks are live. The same rule lets a host finish hydrating a snapshot that has just been replaced. Later than that, a host that has lost the workspace may no longer be able to read files of the replaced snapshot that it has neither modified nor cached.

| Interruption | State afterwards |
|---|---|
| Flush stops before the lease update | The old snapshot is current and complete. The edits stay unflushed. New objects are used by the next attempt or removed by a later GC |
| Lease update sent, result unknown | Either snapshot is current, and both are complete. The next flush resolves the `412` as above |
| Publication stops after the `union-cas` root | The new objects are stored and no ref names them yet. The next pass publishes the refs |
| Publication stops before the operation heads | Other hosts have the refs. The next pass publishes the heads |
| Flush stops between commit and confirmation | The new snapshot is complete. A commit late enough to endanger it is refused by readers, as described below |
| GC stops while reading | Nothing was deleted. The lock expires after `GIT_LOCK_TTL_SECONDS` |
| GC stops while deleting | A part of the unneeded objects is gone. The next GC decides afresh |

One case needs an operator. A host can be suspended between steps 3 and 4 for so long that GC removes the new objects before the lease update is sent. Step 5 detects this and commits a new snapshot. If the host crashes first, the stored lease is dated too far from its storage time, so readers refuse it and GC stops. [`kleya space recover <name> --ws <ws>`](06-ipc-and-daemon.md#recovery) on that host then restores the last confirmed snapshot, which is still complete.

---

## Hydration and locality prefetch flow

```text
NFSPROC3_READ(inode, offset, count)
  ├─▶ Local upper extents exist? ──yes──▶ AEAD-open local 64 KiB extents (0 ms WAN)
  └─▶ Map [offset, offset+count) to ChunkRef slice; for up to 16 chunks at once:
        ├─▶ Hit in local encrypted NVMe LRU cache? ──yes──▶ AEAD-open + return
        └─▶ Miss: join the chunk's flight, or start one
              1. Rank the eligible sources (rules, then measured cost), and ask the first one
              2. Miss, error or no byte for 5 s ──▶ ask the next source at once; after an error
                 or silence of a peer that is S3, if the chunk is indexed
                 No answer within the hedge delay ──▶ ask the next source as well
              3. First verified chunk wins and cancels the other attempt; seal into local LRU;
                 wake every waiter
              4. What else the request brings goes to the flights that wait for it
        Assemble chunks in file order, then reply
```

**Flights.** At most one flight exists per `Blake3Digest`; reads, prefetch, read-ahead and flushes that need the same chunk share it. A flight is owned by the daemon rather than the RPC that started it, so it survives a client retry. It ends at the first verified chunk, or when every source has missed or failed. It also ends if every eligible source has missed or failed while a rule excludes another one. Requests still waiting then start another flight, with the backoff and limits in [`05-loopback-nfs-and-recovery.md`](05-loopback-nfs-and-recovery.md#partition-degradation-and-recovery-matrix). The time limit of a chunk runs from the start of the first flight that a read or flush needed, so the chunks of a large file that still wait for a free flight do not time out. A flush uses the same flights for chunks outside its carry set and for [content that leaves the snapshots](#content-that-leaves-the-snapshots), of which it reads several chunks at once. It repeats a flight that failed to reach a source, until `COLD_READ_TIMEOUT_SECONDS` have passed. It stops at once, unless discovery is still reading headers, if every source has missed, if the content cannot be used or if its key is missing, because none of these passes with time. A flight that began before the flush asked for the chunk does not settle this: it may have looked before the chunk was stored, so the flush starts another.

When the server stops, it aborts every flight that no flush waits for, and has stopped only when their requests have ended; the flush that follows can start its own. Before the keys are dropped, at grant expiry, revocation and the end of a teardown, all flights are aborted and no other can start. No flight outlasts the keys, and an aborted flight never writes to the cache.

**Verification.** Both sources verify `blake3(plaintext) == digest`, and the flight verifies it again before it stores the chunk. "Not found", an error or a failed verification never ends a flight while another source remains. A chunk counts as missing only if every source has answered that it does not have it, S3 among them: without store access, or while a rule excludes a connected source, nothing is missing. A rule or a source counts if it was there when the flight began, even if the source has disconnected since. Only S3 can show that a chunk is damaged. Whatever goes wrong with a peer, including a reply that leaves the chunk out or a session that is no longer valid, leaves open whether that peer has it. If one source has it damaged and another failed for a reason that leaves this open, the flight ends with the second error. A flush gives up damaged content, and must not do so while the chunk may still be had. A verified chunk is returned to its readers even when it cannot be cached.

**Concurrency.** A daemon runs at most `HYDRATION_INFLIGHT_CHUNKS_MAX` flights. One request, and one file that a flush stores, waits for at most `HYDRATION_FILE_INFLIGHT_MAX` chunks at the same time. Prefetch and read-ahead hold at most `HYDRATION_PREFETCH_INFLIGHT_MAX` flights, so they cannot starve foreground reads. A foreground read that joins a prefetch flight promotes it to foreground, also while it is running, and its chunk then does not count as prefetched in the cache.

**Packed reads.** Most files are small, and a round trip costs more than their bytes. A request therefore also brings chunks that are queued for prefetch at that moment and that no source was asked for. A chunk that a read or a flush waits for is always asked for by itself.

- **What a request covers.** It begins with the chunk that it is made for. From S3 it goes on to wanted chunks behind that one in the same packlet, each at most `PACKED_READ_GAP_BYTES_MAX` behind the last, and ends within `PACKED_READ_BYTES_MAX`. That is one `Range GET`. A peer is asked for the chunks that have waited longest, by their digests in one `FETCH_CHUNKS`; their sizes are known from the packlet index, and a chunk that is not indexed is left out. Neither brings more than `PACKED_READ_CHUNKS_MAX` other chunks with `PACKED_READ_CONTENT_BYTES_MAX` of content, chosen among the `PACKED_READ_CANDIDATES_MAX` that have waited longest.
- **Nobody waits for a neighbour.** The chunk that the request is made for is returned as soon as it has arrived. The rest of the request goes on beside the flight, and hands over each chunk when that has arrived. It holds one place for prefetch at the source, and is dropped if there is none or reads wait for all that are free. The time limits of an attempt hold for it once more, and a source that fails or is slow meanwhile is judged like after any attempt. It ends when none of its chunks is wanted any more, and before the keys are dropped.
- **Every chunk is on its own.** Each is verified by itself. A flight whose chunk is on its way with another request takes no place, also if that request took the chunk along at the moment at which the flight was to ask. It otherwise behaves as if it had asked that source when the request was sent: a foreground flight, which is one that a read has joined meanwhile, asks a second source after the hedge delay. If there is none, or no budget for it, it asks the same source for the chunk alone, so that on a slow link it does not wait for all that lies before its chunk. If the chunk is damaged or missing, or the request ends early, the flight asks the sources itself, that one included. Only this shows that a chunk is missing or damaged. A chunk comes along with another request at most once.

**Directory prefetch.** The first cold read in a directory queues up to `PREFETCH_MAX_FILES` sibling `SingleChunk` files, beginning behind the file that was read in the order of names, and going on with the first name after the last one. The next batch follows when half as many files as the last one had were read since: files that it had fetched, or others that had to be waited for. If the fetched ones alone are that many, the batch has twice the size, up to `PREFETCH_WINDOW_FILES_MAX`; otherwise it has `PREFETCH_MAX_FILES` again. So prefetch stays ahead of a tool that reads the whole directory, and stops when nobody reads on. A batch has at most `PREFETCH_MAX_BYTES` and looks at up to `PREFETCH_SCAN_ENTRIES_MAX` entries. Once every entry was looked at, a new round takes `PREFETCH_MAX_FILES / 2` cold reads. This is known for the `PREFETCH_DIRECTORIES_MAX` directories read last. A batch is queued in the order of the digests, which is the order of a packlet, so that few requests bring it. If a read that is cold itself causes it, that read asks first and its request takes along what it can. No other request is made for the batch before the read has its chunk, because they would take most of a slow link from it. After a read that has failed, the directory is begun again. Beyond `HYDRATION_PREFETCH_QUEUED_MAX` chunks, nothing more is queued. While the cache cannot store chunks, because the volume is full, neither prefetch nor read-ahead queues any, since each would be fetched again when it is read. Both go on once a chunk that a read has brought can be stored.

**Sequential read-ahead.** When two reads of a `Chunked` file cover the same or adjacent chunks and advance through the file, `kleya-spaced` queues the next `READAHEAD_CHUNKS_MIN` chunks. The window doubles on each further advance up to `READAHEAD_CHUNKS_MAX`, and resets when a read lands further behind the furthest one than the window reaches ahead, or beyond what was queued. Reads arriving out of order inside the window do not reset it. A file whose number of chunks has changed has other content and starts anew. Until a reset each chunk is queued once, and only if it is not in the cache. The state of the `READAHEAD_FILES_MAX` files read last is kept in memory. Read-ahead chunks count as prefetched in the cache, so they are evicted before chunks that were read, once they are no longer protected.

---

## Hydration source selection

Every connected peer and S3 is a **source**. A peer counts only while both hosts hold the same key generation and neither access record ends the other's grant, because no session exists otherwise. The first matching rule gives each source a strategy; an unmatched source is `adaptive`.

| Strategy | Behavior |
|---|---|
| `prefer` | Ranked ahead of `adaptive` sources |
| `adaptive` | Ranked by measured cost |
| `fallback` | Attempted only after every `prefer` and `adaptive` source has missed or failed; never the target of a hedge |
| `never` | Not used for chunk hydration |

**Ranking.** Sources are ordered by strategy class, then by cost: median latency divided by hit rate over the retained outcomes, with the hit rate floored at `1/HYDRATION_HIT_RATE_FLOOR`. A source with fewer than `HYDRATION_SAMPLES_MIN` outcomes has no cost and ranks after the measured sources of its class. One with that many outcomes and no hit among them ranks after those. Ties, including a cold start, resolve to peers in endpoint order and then S3. After `HYDRATION_FAILURES_MAX` consecutive failures a source ranks last in its class for `HYDRATION_COOLDOWN_SECONDS`. S3 can be asked only for a chunk that is [indexed](#packlet-discovery). After a peer has failed or stayed silent in a flight, S3 is next in that flight if the chunk is indexed and no rule makes S3 a `fallback`.

**Samples.** Each source retains up to `HYDRATION_SAMPLES_MAX` outcomes younger than `HYDRATION_SAMPLE_TTL_SECONDS`, also while a peer is disconnected. Hits record latency. Misses and failures count against the hit rate only. When an attempt is cancelled because one that started later has won, it records its elapsed time as latency and does not affect the hit rate, so a source that keeps losing still accumulates evidence of being slow. Any other cancelled attempt records nothing: a hedge stopped after a few milliseconds would make its source look fast.

**Trying sources out.** One in `HYDRATION_EXPLORE_INTERVAL` prefetch flights also asks another source for its chunk, beside the flight and not in place of it: the one with the fewest outcomes that is neither the best nor a `fallback`. While that source has too few outcomes to be ranked, it is one flight in `HYDRATION_EXPLORE_INTERVAL_UNKNOWN`. Each source is tried out with one chunk at a time, and what arrives is discarded. This lets a source gain or recover its rank without delaying any read.

**Hedging.** Only foreground flights hedge, and a flight has at most two concurrent attempts. The hedge delay is the active source's 95th-percentile latency clamped to `HEDGE_DELAY_MIN_MS..=HEDGE_DELAY_MAX_MS`, or `HEDGE_DELAY_DEFAULT_MS` before it has enough samples. Hedges are limited to `HEDGE_BUDGET_PERCENT` of the last `HEDGE_WINDOW_FLIGHTS` foreground flights, or to `HEDGE_ALLOWANCE` if that is more. An attempt that is started because another source has missed or failed, or because the first attempt has lasted for `HYDRATION_ATTEMPT_TIMEOUT_MS`, does not consume the budget.

**Slow sources.** An attempt, including the opening of its stream, ends after `HYDRATION_ATTEMPT_TIMEOUT_MS` without a byte, and after `HYDRATION_ATTEMPT_TOTAL_MS` in any case. Once an attempt has lasted for `HYDRATION_ATTEMPT_TIMEOUT_MS`, whether or not bytes arrive, the concurrency limit of its source is halved, down to 1. Attempts that ran together halve it once. After as many hits as the limit allows attempts, the limit grows by 1, up to the configured one. A slow link then carries a few chunks at a time, each of which arrives before its reader gives up.

**Saturation.** Places at a source go to foreground flights first, and then in the order of arrival. Prefetch, read-ahead and attempts that try a source out leave one place at each source free for foreground flights, unless the source has only one. After the limit of a source has fallen, more prefetch requests may be running than may begin under the new one. They go on, but leave one place free for foreground flights, also if the source has only one. Another foreground flight may then begin beyond the limit only if none runs at that source, and no other prefetch begins until fewer run than the new limit lets prefetch take, and a place is free. The requests at a source never exceed the largest limit that the rules have allowed since the oldest of them began. If the best source has no free place, a flight takes another one of the `prefer` and `adaptive` classes only if that is likely to answer sooner, given how many flights wait before it, or if neither has been measured. Otherwise it waits for a place; a foreground flight does so for at most the hedge delay of the best source, and then takes any of these sources. Saturation never activates a `fallback` source.

**Rules.** `SpaceConfig.hydration.rules` is evaluated in order and the first rule whose `reader` and `source` both match applies. `max_concurrency` limits each matching source separately. Each daemon takes its own site from its `SpaceGrant` and each peer's site from the grant verified during the peer handshake. New rules take effect with the next attach.

```json
{
  "local_site": "home",
  "rules": [
    { "reader": "aws-eu-west-1", "source": "s3", "strategy": "prefer", "max_concurrency": 32 },
    { "reader": "aws-eu-west-1", "source": "home", "strategy": "fallback" },
    { "reader": "home", "source": "home", "strategy": "prefer" }
  ]
}
```

Rules cover chunk payloads only. Snapshots, leases, roots and other control records keep their own access paths. When a read cannot get a chunk and at least one connected source is excluded by `never`, the daemon logs a warning naming the chunk and the excluded sources and increments `policy_blocked_reads` before returning `NFS3ERR_IO`. A flush that needs such a chunk fails and gives nothing up.

---

## Packlet discovery

S3 can serve a chunk once its packlet header is indexed. `kleya-spaced` starts discovery in the background when S3 access is installed: it lists `packlets/` and reads unknown headers with `PACKLET_DISCOVERY_CONCURRENCY` concurrent requests. The index is kept in memory.

A flight never runs its own listing. If no `prefer` or `adaptive` peer has the chunk and it is not indexed, the flight waits for discovery until the chunk is indexed, the run ends, or `HYDRATION_ATTEMPT_TIMEOUT_MS` passes. The wait takes no place in the concurrency limit of S3 and records no sample. The attempt to read the chunk afterwards has the limits of any other.

- **Miss.** Only a run whose listing began after the flight started can show that S3 does not have the chunk, because the chunk may have been stored after an earlier listing. If the active run is older, the flight requests another. Runs start at most once per `PACKLET_DISCOVERY_INTERVAL_MS`.
- **Failure.** If the wait times out, or a request of the run fails, S3 counts as failed for that flight, and a `fallback` source may be used. A failed request ends one of the concurrent readers, and the run fails once the others have read the rest, so that a packlet that can never be read, such as an archived one, does not hide the others. The next run reads only the headers that are still unknown. A full index also counts as a failure and is logged, never as a miss.

A header that is missing, fails verification or claims to be longer than `PACKLET_HEADER_DECOMPRESSED_BYTES_MAX` is logged and skipped without failing the run, so that it does not hide the intact ones. When a `Range GET` finds that an indexed packlet no longer exists, the index forgets that packlet and a new run reads the current listing and every header again, because another packlet may hold the same chunk. The flight looks its chunk up once more after that run before S3 counts as having missed. If the chunk is still not found and a packlet is of a key generation that this host does not have, the result is `UnknownKeyId`, not a miss.

---

## Local cache reclamation

The cache holds only chunks that can be fetched again, so any cached chunk may be evicted at any time. It is bounded per Space by `cache_max_gib` and has no age limit.

**Eviction.** When the cache exceeds its limit, one background thread evicts to `CACHE_LOW_WATER_PERCENT` of it. The same thread runs when free space falls below the reserve. Unread prefetched chunks older than `PREFETCH_PROTECT_SECONDS` go first, oldest first, then all other chunks in least-recently-used order. A foreground read moves a prefetched chunk into the normal order. Serving a chunk to a peer counts as use.

**Accounting.** Sizes and access order are held in memory with a running total, so hits and inserts neither scan nor commit. Access order is persisted in one transaction at least every `CACHE_RECENCY_PERSIST_SECONDS` while it is changing, and when a store that is not locked is closed. When an existing store is opened, cache files without a record and records without a file are deleted. A database of records that cannot be read costs the cached chunks and nothing else. A cached chunk whose file is missing or damaged is dropped with a warning and fetched again.

**Free space.** The cache keeps the smaller of `DISK_RESERVE_PERCENT` of its volume and `DISK_RESERVE_BYTES_MAX` free, evicting below its own limit when necessary. If the reserve cannot be met even with an empty cache, new chunks are returned without being stored. The cache also leaves room for the [file that the store keeps for removing files](05-loopback-nfs-and-recovery.md#nfsv3-correctness-and-mount-parameters) until that is written. The reserve is measured on the volume, so it also holds when several Spaces share a disk.

**Failure.** Caching is best effort. A verified chunk is returned to its readers, and a flush goes on, even when the chunk cannot be stored; the failure is logged and counted.

---

## Assumptions and open questions

**Assumptions**

- S3 `Range` requests return HTTP `206 Partial Content` with deterministic byte offsets across AWS S3, Cloudflare R2, Tigris, and MinIO.
- The store sets `Last-Modified` itself on an ordinary `PUT`, returns it in whole seconds on `GET` and `LIST`, returns `Date` on every response, and uses closely matching clocks for both. AWS documents that only S3 can set `Last-Modified`. S3 directory buckets are refused at configuration (names ending in `--x-s3` or `--xa-s3`), because `RenameObject` moves an object to a new key and keeps its old modification time.
- A store or bucket that lets a client supply the modification time, or receive replicas with their original time, gives that client the power to backdate records. Space members must not have that permission.
- Conditional requests were tested on AWS S3 (one bucket in `eu-west-2`), Cloudflare R2 (one bucket in Western Europe) and MinIO `RELEASE.2026-12-21` in a container. In 1,000 of 1,000 rounds on each, exactly one of 20 concurrent `PUT`s with `If-None-Match: "*"` succeeded, and exactly one of 20 with the same `If-Match`; a `GET` after a successful `PUT` returned the new object; and a `GET` with a matching ETag answered `304` with a usable `Date`. Tigris, Ceph and other stores were not tested, nor were writers on several hosts.
- Other properties of stores have not all been measured. Cloudflare documents part numbers, conditional writes and the multipart ETag suffix for R2, but not `Last-Modified` for multipart uploads, and no Tigris documentation of `Last-Modified` was found. The ETag check does not depend on either. MinIO's published source shows that an ordinary `PUT` can take a modification time from a request header, and that in its non-strict compatibility mode single `PUT` ETags end in `-1`, so that every record would be refused. The ignored contract tests in `crates/space-s3/tests/store_contract.rs` check these properties against a real bucket and should be run for each store before a release.
- Nothing except `kleya space gc` deletes snapshots, packlets and claims under the Space prefix. A bucket lifecycle rule that expires objects breaks this.
- `Last-Modified` of an uploaded object is not earlier than a store time sampled before the upload began. A difference of minutes between a store's own clocks does not matter for garbage collection, because the margin is more than 17 hours.
- `Date` and `Last-Modified` come from closely matching clocks. A difference of a few seconds could refuse an honest record that a member stored just before its revocation, or accept one stored just after it. The first is reported and can be repaired.
- Supported stores answer a conditional `GET` with `304` and a `Date` header. The contract tests check it for each store. If one does not, reading the access record costs a full `GET`.
- The in-memory cache index takes about 120 bytes for each chunk. Measured with 330,000 chunks, about the default `cache_max_gib` of 20, it adds 41 MB, and the store opens within 0.8 s in 99 of 100 cases.
- A background snapshot is to an application what a power failure at that moment would be. It has every change that the kernel had sent by then and none that came later, and the kernel sends writes when it chooses to, unless the application syncs. Applications that need several files to agree, such as a database and its write-ahead log, can rely on it only as far as they are written to survive a power failure.
- A flush of a workspace with a changed file stores the list of all its files, so the size of that list and the connection decide how long it takes. Measured on 2026-12-25 over a connection limited to 20 Mbit/s: in a Git worktree of 100,000 files the list had 17.5 MB, and the slowest of 27 flushes took 10.1 s. The goal is 10 s, with a tolerance of 10 % on a connection that slow.
- Chunks of large files average close to `CHUNK_AVG_BYTES`. Measured on 2026-12-23: 66.4 KiB for 1 GiB of random data, and 63.1, 66.1 and 65.3 KiB for the files over 64 KiB among Rust sources, programs and shared libraries, the last chunk of each file included.
- Discovery makes two small requests for each packlet, about 262,000 for 1 TiB. Until it has read a packlet's header, the chunks in that packlet come only from peers. For 50 GiB in 6,400 packlets, a run took 5.3 to 5.4 seconds from a host in the region of an AWS S3 bucket (three runs), and 11.7 to 16.3 seconds at a simulated round trip of 50 ms with assumed delays in the store (200 runs; `crates/space-daemon/tests/discovery_time.rs`, 2026-12-23).

**Decisions**

- *Direct S3 access from `kleya-spaced`.* **Let `kleya-spaced` talk directly to S3 without proxying object bytes through `kleyad`.** Keeps `aws-sdk-s3` out of `kleyad` and `kleya` while letting cold reads continue transparently even if `kleyad` restarts.
- *Range requests over neighbours.* **Fetch what lies between two wanted chunks rather than ask twice.** Below `PACKED_READ_GAP_BYTES_MAX` the bytes in between arrive sooner than a second answer on all but slow links. A request covers no more than an ordinary chunk, so that on a slow link it lasts no longer than one. Entries of a packlet are ordered by digest, which spreads the files of a directory over it. An order by path would put them side by side and save most of the remaining requests, but changes the format.
- *One chunk first.* **Begin a request with the chunk that it is made for, although wanted ones may lie before it.** A read then never waits for bytes that it did not ask for.
- *A read before its neighbours.* **Prefetch the rest of a directory only after the read that causes it has its chunk.** To ask for everything at once saves a round trip for each directory: in the order of the tree, 3,914 small files took 52 s instead of 60 s with a round trip of 50 ms. But over 1 Mbit/s the first read in a directory of files of 60 KB then took 7.8 s in place of 0.6 s, because it had a sixteenth of the link.
- *Independent AEAD sealing per chunk frame inside `.spack`.* **Authenticate each chunk frame individually with `BLAKE3`-derived per-object subkeys and counter nonces rather than encrypting the 16 MiB packlet as one stream.** Enables random-access `Range` decryption of a single 64 KiB chunk without downloading the enclosing 16 MiB object while eliminating `HKDF-SHA256` and `HMAC-SHA256`.
- *Encrypt local cache, `redb` values, and upper extents under `k_local`.* **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers. [Host files](09-host-files.md#trust-and-secrecy) are the exception: tools read and write them directly, so they are not encrypted.
- *A salt for each local store.* **Keep it in plaintext beside the store.** It has no use without `k_local_root`, and a store with a salt of its own can be opened after a restart on every host in the same way. A new store never uses a key again under which earlier extents were sealed.
- *Store time instead of present time.* **Require the grant to have been live when the store received the record.** Checking against the present would make a workspace unreadable when its last writer's grant lapses. Checking the record's own timestamp lets the writer choose the answer.
- *Writers use the store's clock.* **Sample it for each signed record.** A host with a wrong clock would otherwise write a lease that nobody accepts, and find out only when the workspace is next opened.
- *A 300-second tolerance after expiry.* **Compare the grant with the record's timestamp, not with the storage time.** Checking the storage time directly would close the last five minutes, but an honest record signed seconds before expiry and stored just after it would make the workspace unreadable.
- *Offline commit signing.* **Estimate the store's time from the last sample instead of refusing.** An agent in `optimistic` mode must be able to commit while cut off. The certificate and the upload deadline still bound what the estimate can claim.
- *Copy windows are signed by the root key and kept in the manifest.* **Do not offer a local option to skip the check.** Every host then applies the same exception, limited to one period.
- *A failing record stops `gc`.* **Do not skip it.** Ignoring a record would delete the data it names.
- *S3 directory buckets are refused.* **Reject them at configuration.** Renaming keeps the old time, so a record prepared while a grant was live could be put in place after it expired.
- *Split a long listing instead of packing objects.* **Entries of `repo/` move into parts that are never written again.** One listing of a repository with 60,000 commits is far larger than what a slow connection can upload with each publication. Repacking on a host would make smaller listings, but it rewrites content that every other host then downloads again. Measured on 2026-12-24: after 9,000 commits more, half with `jj`, in a repository with 50,000 commits, one listing would have had 58 MB. In 18 to 20 parts, publishing one commit uploaded 0.7 MB at the median and 1.9 MB at most. It took 2.7 s at the median and 3.9 s in 99 of 100 cases, with 50 ms per request and 20 Mbit/s.
- *List the files of a workspace apart from its contribution.* **A small snapshot that names parts.** Every commit gives other hosts a new snapshot to read. When that held everything, each of them read many megabytes of a large checkout for a commit of a few kilobytes, and these reads took the connection from the holder's own flushes.
- *Sign the digest of the whole contribution.* **Not only the names of its parts.** What readers compare is then the same whichever way the writer has divided it, and a mistake in dividing or joining shows as an error instead of as a deleted branch.
- *Name again only parts of the snapshot that is replaced.* **As with chunks.** A host may know of many more parts, but the rules of garbage collection hold only for these.
- *Remember what was sent.* **Note the snapshot in the bases, and make the local store durable, before its root is sent.** A host that cannot tell its own earlier write from that of another host would take its own values for a conflict.
- *Delete old claims in `gc`.* **Keep dead claims for 30 days and use the existing lock for reused names.** Grants last at most 30 days, so an older record is dead unless its holder has signed it again, which makes it new. The delay leaves a month in which to see who held a task. Conditional deletes would be simpler, but not every S3-compatible store has them, and a bucket lifecycle rule would delete a reused name without checking.
- *Age and carry rules instead of a shared lock.* **Flushes and GC never wait for each other.** A flush can take hours, and a lock held that long would block other hosts and would still have to be broken after a crash.
- *New keys instead of refreshing old objects.* **A flush that needs an old unreferenced chunk uploads it again in a new packlet.** Rewriting the old object would race with a deletion already decided, and identical content can keep the same ETag, so a conditional delete would not detect it.
- *GC time from the store.* **GC and flushes measure age and elapsed time by the store's clock.** A wrong clock on the operator's machine cannot make new objects look old.
- *No second reference check before each delete.* **GC decides once and then deletes.** Keys are never reused and chunks are carried only from the current snapshot, so an old unreferenced object cannot become needed after the decision. A second check would still leave a gap before the delete.
- *Retention and flush limits.* **24 hours and 6 hours.** A grant lasts 24 hours by default, so a longer flush would outlive it. The four-to-one ratio leaves room for stale reads and for hosts that are fenced late. The cost is up to a day of extra stored objects.
- *Fixed retention.* **No flag or setting shortens it.** A shorter value would remove the guarantee for every host, not only for the operator who set it.
- *Release the lock by overwriting it.* **Use `If-Match` on a record that expires at once.** Spaces already requires conditional writes from every store. Conditional deletes would be a new requirement.
- *Free-space reserve instead of a host-wide cache budget.* **Keep `cache_max_gib` per Space and let every daemon respect the same volume reserve.** Each Space runs its own daemon, so a shared budget would need coordination between processes.
- *A database for the cache alone.* **Keep the records of cached chunks out of the database that holds edits.** Evicting must work on a full disk, where a failed write makes a `redb` database unusable until it is opened again.
- *A grant of four hours for GC.* **Longer than other short-lived grants.** GC reads the header of every old packlet, and renewal fails once the grant expires. The grant's key exists only in the worker's memory.
- *Derive each generation from the Master Key.* **Keep one Master Key and add the key ID to the derivation.** The operator's `KeyEnvelope` never changes, so a rotation works with read-only key stores, needs no second secret to be saved safely, and gives every machine that holds the envelope the same keys.
- *One number for both changes.* **Every revocation is also a rotation.** One conditional write then ends the member's authority and its view of new content together, and no state exists in which only one of them has happened.
- *Records list what they replace.* **No generation numbers.** With numbers, a machine that was shown an older record can publish until its number is the higher one, and every host would then accept a record that lacks a revocation. Accepting only records with all known revocations is not enough either: two records with the same number would have the same keys, and a grant could not be told apart from one given before the revocation. With a list and a random ID, both questions have one answer.
- *Keep conflicting records in the bucket.* **Hosts store theirs under `access-held/`.** Otherwise a revocation known only to a host could never reach a machine that can sign the record that ends the conflict, and that host would stay blocked.
- *Grants list the revocations of their member.* **A revocation ends every grant that does not list it.** Whether a grant was given in knowledge of a revocation is then written in the grant itself. The answer is the same in every record and for every order of `replaces`, and a record that ends a conflict only has to unite the revocations. With the generation alone, a grant signed under one of two conflicting records cannot be told apart from one given before the revocation. Revoking the member again in the new record would end it, but also grants that were given after the revocation, and the work stored under them would no longer count.
- *An entry for everybody.* **A record that replaces lost ones ends every grant given before it.** A list of known members would leave out those that no presence or lease names, and a host that was offline would keep its access. Since grants list the entries that they were given in knowledge of, one entry decides for every host, present or not, without a new rule or record type.
- *The revocations of both records in a conflict.* **A host does not wait for the record that ends the conflict.** Each of the two may end a grant that the other does not know to have ended. This includes the host's own grant.
- *Do not encrypt old content again.* **New keys protect new content only.** The former member could have read the old content already, and uploading a whole Space again would not take that back. An owner who needs it creates a new Space and copies the files.
- *Keep `k_name`.* **Object names stay the same.** New names would move every lease to a new key, and two hosts on different generations could then both hold one workspace.
- *No tolerance after a revocation.* **Rule 5 has no skew.** The tolerance after expiry exists for honest writers. The revocation command releases or reports the workspaces that the member held, so a write caught in between is not left unexplained.
- *Keep the last good leases in the record.* **Not in a file on the operator's machine.** The entry is signed and stored in the same write as the revocation it belongs to. It cannot be lost, go stale or be matched to the wrong revocation, and any machine with the keys can finish the repair.
- *A rotation leaves no live member behind unnoticed.* **Refuse to publish while a live member could not get keys.** Otherwise a rotation would cut off hosts whose presence happens to be damaged, and report success. The operator can accept the gap for an urgent revocation.
- *Seconds, not milliseconds, between flushes.* **Keep the 350 ms quiet period but flush at most every 10 s.** Each flush costs at least two writes, several reads and a check of what it stored, and the `.snap` lists the whole tree. On a healthy connection, losing a host then costs roughly the last 30 seconds of edits plus the time of a flush.
- *Small files leave the listing.* **Inline only files of up to 1,024 bytes.** Every flush uploads the listing again, but a chunk only once. A digest and its framing take about 100 bytes, so tiny files are still cheaper inline, and a packlet filled with files just over the limit keeps its header within `PACKLET_HEADER_DECOMPRESSED_BYTES_MAX`. The cost is one fetch when such a file is first read. The listing takes about 250 bytes for each file of a tree of Rust sources, so a workspace of more than about 250,000 such files cannot be flushed.
- *Pace flushes by upload time.* **Wait four times as long as the last `.snap` took to upload.** That follows both the size of the workspace and the speed of the connection, which a limit on size alone would not. The cost is that edits in a large workspace on a slow connection are stored up to 5 minutes later. Several busy workspaces on one host each take their own quarter.
- *Keep replaced extents instead of locking files.* **A flush reads the workspace as it was at one moment.** Reading each file under its lock would make programs wait for a large file, or need a second copy of it on the disk, and the snapshot would mix files from different moments. Extents are never changed in place, so keeping the replaced ones for the time of a flush costs only the space of what is overwritten meanwhile.
- *Reclaim after a quiet period.* **Wait 10 minutes.** A reclaimed file that changes again is hydrated in full first, which for a log that is appended to costs more than reclamation saves. The cost is that recent edits take local space for longer, outside `cache_max_gib`. A full disk ends the wait.
- *No request for an unchanged workspace.* **Whether another host has taken it is found out by the next flush.** The flush checks the lease before it uploads anything.
- *One chunk per peer request.* **Hydration sends single-digest `FETCH_CHUNKS` requests.** Batches would tie the fate of many chunks to one stream.
- *Adaptive by default.* **Rules override measurement; they do not replace it.** Fixed bandwidth figures go stale when a laptop changes networks. Until both have been measured, a peer is asked before S3, because it often is closer and costs nothing. Short runs of reads beside a peer at 120 ms and 5 Mbit/s and a bucket at 10 to 40 ms therefore had a 99th percentile of up to 1.4 times that of the bucket alone.
- *Rules name both ends.* **Match on (reader, source).** One `SpaceConfig` is copied unchanged to every member, so a source-only rule would impose the operator's view of the network on each Node.
- *Signed site labels.* **Carry `site` in `SpaceGrant`.** Endpoint IDs change when a cloud Node is replaced, and self-declared labels would let a member choose how others treat it.
- *No separate default strategy.* **Unmatched sources are `adaptive`; a final `*` rule changes that.** Avoids two ways to express the same thing.
- *No `race` strategy.* **`prefer` with hedging covers the latency case.** Adding `race` waits for measurements that show a need.
- *`never` is a reader preference, not access control.* **It stops this reader using a source; it does not stop a peer serving others.** Access remains governed by `SpaceGrant`.
- *Hedge rather than always race.* **Start a second source only after the first exceeds its own 95th-percentile latency, within a 10 % budget.** Racing every chunk doubles transfer and competes for the same downlink during bulk hydration.
- *Measured latency instead of relay detection.* **Rank by observed cost and have no special case for relayed peers.** A slow relay ranks low from its own samples, without `kleyad` exposing path types.
- *Try sources out beside prefetch.* **An attempt that explores is never the one that a flight depends on.** Reads often join a prefetch flight. When exploring replaced the first attempt of such a flight, the 99th percentile of chunk latency in file accesses replayed over simulated sources was 2.2 to 24 times that of the best single source; beside it, it is 0.9 to 1.03 times that. The cost is at most about 6 % more prefetch traffic, and 25 % for a source that has not been measured.
- *Wait for a better source.* **A saturated source is left for another only if that is likely to be faster.** Sending the overflow of a fast source to a slow one made bursts of reads wait for the slow one.
- *S3 after the first failure.* **Once a peer has failed or stayed silent in a flight, ask S3 next if the chunk is indexed.** Peers often hang together, when the network between the hosts does. Three attempts of 5 seconds would use up `COLD_READ_TIMEOUT_SECONDS`, and the read would fail although the bucket has the chunk.
- *Progress instead of a fixed time.* **End an attempt after 5 seconds without a byte, not after 5 seconds in total.** With a fixed time, a sequential read over a simulated link of 1 Mbit/s and 200 ms had a 99th percentile of 13.7 seconds and wasted 40 % of the bandwidth on attempts that were cut off. By progress it is 8.6 seconds with 95 % used. Below about 1 Mbit/s some reads still take longer than `COLD_READ_TIMEOUT_SECONDS` and return `NFS3ERR_IO`; the chunks that have arrived stay in the cache.
- *Sixteen chunks at once.* **Bound one request, one stored file and, by default, one source by 16.** Chunks that are fetched together share the bandwidth. With 32 at once, chunks of a sequential read over 1 Mbit/s take up to 10.7 seconds at the 99th percentile, and with 16 up to 8.6. The cost is on fast distant links: at 100 Mbit/s and 50 ms, a file over 1 MiB arrives at about 75 Mbit/s, because 16 chunks do not always fill the link. `max_concurrency` raises the limit of a source, not that of a file.
- *Sixty-four header reads at once.* **Set `PACKLET_DISCOVERY_CONCURRENCY` to 64.** With 16, the same run took 19.6 to 19.9 seconds from the region of the bucket, more than the 15 seconds that a restart should cost there.
- *The packlet index stays in memory.* **Keep `PACKLET_INDEX_ENTRIES_MAX` at 1,000,000 chunks and rebuild the index after a restart.** That covers about 61 GiB of large files, and less with many small ones. In a larger Space, some chunks cannot be read from S3. Moving the index to the local store is a separate change, to be proposed when a Space comes near that size.

**Open questions**

- Does any supported store other than S3 directory buckets offer a rename that keeps the modification time? The contract tests check it with the store's own rename request where one is given.

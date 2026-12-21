# 01 — Domain Model

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../01-domain-model.md`](../../01-domain-model.md) and [`canonical-types.schema.json`](canonical-types.schema.json).

`space-core::model` defines validated identifiers, slice descriptors, cryptographic grants, Merkle metadata nodes, and lease records. Constructors validate all bounds at parse time.

---

## Identifiers and named limits

| Newtype / Constant | Rule / Value | Purpose |
|---|---|---|
| `SpaceName` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes) | Local handle and mount directory name |
| `WorkspaceName` | `^[a-z0-9][a-z0-9_-]{0,62}$` (max 63 bytes, excludes `repo`, `artifacts`, `shared`) | Handle under `ws/<name>` |
| `SpaceId` | 64 lowercase hex chars (`BLAKE3` of canonical root `HybridSigningPublicKey`) | Algorithm-agile cryptographic identity of a Space |
| `HybridSigningPublicKey` | `mldsa65-ed25519` (`1_952`-byte `ML-DSA-65` + `32`-byte `Ed25519`, base64) | Composite root or member verifying key bundle |
| `HybridSignature` | `mldsa65-ed25519` (`3_309`-byte `ML-DSA-65` + `64`-byte `Ed25519`, base64) | Composite post-quantum + classical signature; both halves must verify |
| `SliceKind` | `union-cas` \| `coord` \| `leased-workspace` \| `local-scratch` | Consistency slice discriminator |
| `LeaseMode` | `optimistic` \| `strict` | Offline continuation vs grace-window halt policy |
| `VcsMode` | `jj` \| `git` \| `both` | Enabled version-control workspace integrations |
| `INLINE_FILE_BYTES_MAX` | `4_096` | Files at or below 4 KiB ride inline in `InodeEntry` |
| `SINGLE_CHUNK_BYTES_MAX` | `65_536` | Files at or below 64 KiB store one `Blake3Digest` without FastCDC |
| `CHUNK_MIN_BYTES` / `AVG` / `MAX` | `16_384` / `65_536` / `262_144` | FastCDC Gear-hash cut bounds |
| `LOCAL_EXTENT_BYTES` | `65_536` | Fixed plaintext slice size per AEAD-sealed extent block in the local workspace upper store |
| `PACKLET_TARGET_BYTES` / `MAX` | `8_388_608` / `16_777_216` | Bundled `.spack` size threshold and hard ceiling |
| `SNAPSHOT_DEBOUNCE_MS` | `350` | Coalescing window for dirty local workspace writes |
| `LEASE_HEARTBEAT_SECONDS` | `20` | Background S3 presence and lease refresh cadence |
| `LEASE_STRICT_GRACE_SECONDS` | `120` | Maximum offline duration in `strict` lease mode before fencing local writes |
| `GIT_LOCK_TTL_SECONDS` | `15` | Stale recovery ceiling on `refs/git_lock.sealed` |
| `COLD_READ_JUKEBOX_SECONDS` | `5` | Window during which offline cold reads return `NFS3ERR_JUKEBOX` |
| `COLD_READ_TIMEOUT_SECONDS` | `15` | Hard bound before an unreachable cold chunk returns `NFS3ERR_IO` |

Compile-time assertions in `space-core::limits` verify `INLINE_FILE_BYTES_MAX < CHUNK_MIN_BYTES`, `CHUNK_MIN_BYTES < CHUNK_AVG_BYTES`, `CHUNK_AVG_BYTES == SINGLE_CHUNK_BYTES_MAX`, `CHUNK_AVG_BYTES < CHUNK_MAX_BYTES`, `CHUNK_MAX_BYTES < PACKLET_TARGET_BYTES`, `PACKLET_TARGET_BYTES <= PACKLET_MAX_BYTES`, and `COLD_READ_JUKEBOX_SECONDS < COLD_READ_TIMEOUT_SECONDS`.

`SpaceId` is computed deterministically as `blake3::hash(b"kleya-space-pubkey-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`. Every `HybridSignature` signs and verifies a domain-separated byte transcript `b"kleya-space-sig-v1\0" || <record_tag_ascii> || b"\0" || <canonical_cbor_payload_without_signature>`; verification succeeds only when both the `ML-DSA-65` and `Ed25519` halves pass. For member-signed S3 records (`PeerPresence`, `WorkspaceLease`, `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `GitRefLock`, `QuarantineRecord`), verifiers require either `grant = null` with `BLAKE3(signer_public_key) == space_id` (root signer) or a root-signed `SpaceGrant` matching `space_id`, `member`, `signer_public_key`, and (for mutating records) `role == "writer"` and allowed `workspaces`. `CommitAttestation` (`record_tag = "commit-attestation"`) is signed with the active `CommitSigningCert.commit_public_key` rather than a root or member key.

---

## Entities

- **`SpaceConfig`** — local per-Space configuration record (`~/.config/kleya/spaces/<space>.json`, overridable via `KLEYA_SPACES_DIR` and written atomically at mode `0600`) holding `space_name`, `space_id`, `bucket`, `prefix`, optional `endpoint_url` and `region`, `key_store`, optional `key_selector` (required when `key_store == "op"`), `cache_max_gib`, `commit_signing` (`bool`, default `true`), `credential_sources` (`SessionSources`), and optional `author_template` (`AuthorIdentity`).
- **`SealedEnvelope`** — self-contained AEAD wrapper (`version`, 32-byte random `salt_b64`, 12-byte `nonce_b64`, `ciphertext_b64`) used for every S3 control record so no workspace names, peer addresses, or VCS pointers appear in plaintext at rest.
- **`SpaceManifest`** — root metadata decrypted from `manifest.sealed` in S3: `version` (`1`), `space_id`, `space_name`, `root_public_key` (`HybridSigningPublicKey` whose `BLAKE3` digest equals `space_id`), `vcs` (`VcsMode`), `created_at`, `key_check_b64` (AEAD verification tag), `default_ignore` patterns, and root `signature` (`HybridSignature`). It contains no wrapped private key material.
- **`KeyEnvelope`** — local operator keyring record unlocked exclusively by `kleya` CLI binding `space_id` to its 32-byte FIPS 204 `ML-DSA-65` seed (`mldsa65_seed_b64`, reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`), 32-byte `Ed25519` seed (`ed25519_seed_b64`), 32-byte master AEAD key (`master_aead_key_b64`), and optional 32-byte local-cache key salt (`local_disk_salt_b64`) inside a native store (`< 400` bytes JSON, within Windows Credential Manager's 2560-byte limit) or `0600` file.
- **`SpaceGrant`** — root-signed capability (`HybridSignature`) issued to a `member` (`IrohEndpointId` owned by that host's `kleyad`) and binding `member_public_key` (`HybridSigningPublicKey` generated in `kleya-spaced` RAM), authorizing `role` (`writer` or `reader`), allowed `workspaces` (empty on `writer` grants authorizes all workspaces; non-empty restricts mutations to listed workspaces), `issued_at`, and `expires_at`. A `BLAKE3`-derived domain subkey bundle accompanies enrollment only over an encrypted channel.
- **`PeerPresence`** — per-node S3 record decrypted from `peers/<endpoint_mac>.sealed` carrying `space_id`, `endpoint_id`, `member_public_key`, optional `grant` (`SpaceGrant`), `relay_url`, `direct_addrs`, `leased_workspaces`, `updated_at`, and member `signature`.
- **`WorkspaceLease`** — persistent S3 CAS record decrypted from `leases/ws-<ws_mac>.sealed` carrying `space_id`, `workspace`, nullable `holder` (`IrohEndpointId`, `null` when released), nullable `holder_public_key` (`HybridSigningPublicKey`), monotonic `epoch` (`u64 >= 1`), `mode` (`optimistic` or `strict`), `root_snapshot` (`Blake3Digest`), `vcs` (`jj`, `git`, or `both`), `updated_at`, `signer_public_key`, optional `grant`, and `signature`.
- **`SliceRoot`** — S3 CAS head pointer decrypted from `roots/union_cas.sealed` and `roots/coord.sealed` carrying `space_id`, `slice` (`union-cas` or `coord`), monotonic `seq` (`u64 >= 1`), `root_snapshot` (`Blake3Digest`), `updated_at`, `author_endpoint`, `signer_public_key`, optional `grant`, and `signature` so cold mounts hydrate non-workspace slices when zero peers are online.
- **`OpHeadRecord`** — signed `jj` operation-head marker decrypted from `refs/op_heads/<op_mac>.sealed` carrying `space_id`, `op_id`, `workspace`, `created_at`, `signer_public_key`, optional `grant`, and `signature`.
- **`InodeEntry` & `ChunkRef`** — directory Merkle tree nodes mapping relative names to file mode, byte size, `mtime_ns`, and payload descriptor (`Inline`, `SingleChunk`, `Chunked`, `Symlink`, or `Dir`).
- **`SnapshotHeader`** — signed root descriptor for a non-scratch slice revision (`space_id`, `slice`, optional `workspace`, `epoch`, `seq`, optional `parent_snapshot`, `root_tree`, `created_at`, `author_endpoint`, `signer_public_key`, optional `grant`, `signature`).
- **`PackletHeader` & `PackletIndexEntry`** — plaintext 40-byte framing prefix + AEAD-encrypted chunk table at offset 40 of each `.spack` object mapping `chunk` (`Blake3Digest`) to `(frame_offset, frame_len, uncompressed_len)` and implicit 1-based frame counter nonce.
- **`AuthorIdentity` & `SealedCredentials`** — public per-workspace VCS attribution (`author_name`, `author_email`) and ChaCha20-Poly1305 sealed `SessionPacket` (`version`, `space_id`, `generation`, `expires`, `salt_b64`, `nonce_b64`, `ciphertext_b64`, root `signature`) carrying expiring grants across Space members.
- **`CommitSigningCert` & `CommitAttestation`** — operator- or `SpaceGrant`-attested per-(workspace, epoch) commit-signing certificate (`cert_id`, `space_id`, `workspace`, `epoch`, `holder`, `author`, `commit_public_key`, `issued_at`, `expires_at`, `signer_public_key`, optional `grant`, `signature`) and detached post-quantum `mldsa65-ed25519` commit attestation (`space_id`, `workspace`, `epoch`, `cert_id`, `vcs`, `payload_blake3`, `sshsig_blake3`, optional `commit_id`, `created_at`, `signature` by `commit_public_key`) pairing with the subkey's OpenSSH `SSHSIG` on unattended `git` and `jj` commits.
- **`GitRefLock` & `QuarantineRecord`** — short-lived lock record for `.git/refs` updates and recovery pointer published when a fenced host preserves orphaned offline edits, both binding `space_id`, `signer_public_key`, optional `grant`, and `signature`.
- **`ControlFrame`** — encrypted `kleya/space/1` CBOR peer message (`AnnounceSnapshot`, `AnnounceOpHeads`, `AnnounceCredentials`, or `RevokeCredentials`).
- **`SpaceIpcRequest` & `SpaceIpcResponse`** — versioned local `0600` Unix-socket RPC frames (`caps/spaces/<space>.sock`) exchanged between `kleya space ...` and `kleya-spaced`.
- **`AttachSubkeys`, `ScopedS3Credentials`, `WorkerLockAuthority`, `WorkerRequest`, & `WorkerResponse`** — derived domain subkey bundle (`SpaceDomainKeys` + `root_public_key` + optional `ScopedS3Credentials`) sealed under `ML-KEM-768` during `AttachGrant` and one-shot `kleya-spaced worker` stdio JSON messages for unmounted `init`, `gc`, and `verify-commit`.

---

## Relationships

```text
SpaceManifest 1───* WorkspaceLease 1───1 SnapshotHeader (workspace head)
      │                   │                     │
      ├── 2 SliceRoot ────┼────────────────────▶│ (union-cas & coord heads)
      │                   ├── 0..* CommitSigningCert 1───* CommitAttestation
      │                   │                     │
      │                   │ held by (0..1)      └── references ──* InodeEntry
      │                   ▼                                            │
      ├───────────* PeerPresence (IrohEndpointId)                      ▼
      ├───────────* SpaceGrant (authorizes peer)                   ChunkRef *──* PackletHeader
      ├───────────* OpHeadRecord (active jj op_heads)
      └───────────* SealedCredentials (generation, expires)
```

---

## Lifecycle: workspace lease and partition fencing

Initial workspace creation (`WorkspaceLeaseManager::create_workspace`, invoked on first `kleya space ws attach`) writes the initial `leases/ws-<ws_mac>.sealed` record with `If-None-Match: "*"` at `epoch = 1`. Subsequent releases (`ws release`, clean `unmount`), re-attachments (`ws attach`), and takeovers (`ws attach --takeover`) never delete the lease object; each transition updates `leases/ws-<ws_mac>.sealed` via `If-Match` and increments `epoch`, preserving `root_snapshot` while unleased and preventing ABA epoch resets.

```text
  (initial ws attach: If-None-Match "*" -> epoch=1)
                      │
                      ▼
        Unleased(holder=none, epoch=E) ◀──(ws release / unmount: If-Match -> E+1)──┐
                      │                                                            │
                      │ ws attach (If-Match -> epoch=E+1)                          │
                      ▼                                                            │
             Active(holder=A, E+1) ────────────────────────────────────────────────┘
                │               │
   network lost │               │ B runs `ws attach --takeover`
   (optimistic) ▼               │ or Kleya confirms A Terminated
         OfflineDirty(A, E+1)   │ (If-Match -> epoch=E+2)
           │          │         ▼
           │          │      Active(holder=B, E+2)
           │          │         ▲
           ▼          └─────────┤ A reconnects, gets HTTP 412 (remote epoch > E+1):
    Active(A, E+1)              │ 1. Fence local ws read-only & stop child (exit 75)
    (S3 still E+1: flush)       │ 2. Upload chunks + QuarantineRecord
                                │ 3. Track winning epoch snapshot
```

---

## Required query patterns

| Query | Access path | Where used |
|---|---|---|
| Resolve slice & workspace heads | S3 `GET roots/{union_cas,coord}.sealed` and `leases/ws-<ws_mac>.sealed` (+ ETags cached in `redb`) | `mount`, `ws attach`, `ws release`, heartbeat flush |
| Discover active mesh peers | S3 `LIST peers/` + `GET` changed `<endpoint_mac>.sealed` | Startup discovery and background peer refresh |
| Lookup directory entry or inode | Local encrypted `redb` `(slice_root, parent_inode, name)` table | `NFSPROC3_LOOKUP`, `GETATTR`, `READDIRPLUS` (0 ms WAN) |
| Hydrate file byte range | Local upper extent -> local NVMe chunk LRU -> `kleyad`-bridged `FETCH_CHUNKS` -> `redb` `PackletHeader` offset + S3 `Range GET` | `NFSPROC3_READ` |
| Reconcile `jj` operation heads | Union of local `op_heads`, S3 `refs/op_heads/*.sealed`, and `AnnounceOpHeads` | `repo/.jj/repo/op_heads/heads/` lookups |

---

## Assumptions and open questions

**Assumptions**

- S3 object ETags change on every overwrite and `PUT` with `If-Match` rejects stale ETags with HTTP `412 Precondition Failed`.

**Decisions**

- *Monotonic integer epochs over wall-clock leases.* **Fencing compares `u64` epochs advanced via S3 `If-Match`.** Clock skew across hosts cannot allow a stale writer to overwrite a newer lease holder.
- *Explicit takeover rule.* **Heartbeats report liveness, never trigger automatic takeover.** Prevents transient regional network drops from causing unnecessary split-brain quarantines.

**Open questions**

- (None at this stage.)

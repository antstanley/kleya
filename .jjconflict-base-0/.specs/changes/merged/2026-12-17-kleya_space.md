# Change: Add pluggable Spaces daemon (`kleya-spaced`) for geo-distributed sparse workspace filesystems

**Status:** Merged · **Merged:** 2026-12-21 · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Specify `kleya-spaced`, the pluggable headless Spaces capability daemon built inside the `antstanley/kleya` Cargo workspace and controlled through the unified `kleya space` CLI. `kleya-spaced` mounts one logical project disk space over a pure-Rust loopback NFSv3 server (`127.0.0.1`), replicates directory metadata locally in encrypted `redb`, hydrates 64 KiB FastCDC chunks on demand over `kleyad`'s Unix-socket capability bus (`ALPN kleya/space/1`, zero `iroh` linked into `kleya-spaced`) backed by S3-compatible object storage, encrypts all remote objects, object-key tokens, and local caches/upper extents with client-side `ChaCha20-Poly1305` keyed exclusively through `BLAKE3`, authenticates capabilities and unattended `git`/`jj` commits with hybrid `ML-DSA-65 + Ed25519` signatures, coordinates `jj` workspaces and `git` worktrees across regions with zero always-on servers, and delivers expiring credentials issued through Kleya's built-in session providers.

---

## Motivation

Running multiple coding agents across separate physical machines and geographies still leaves each Node with an isolated disk: agents cannot share one backing Git or Jujutsu repository, inspect another agent's uncommitted checkout, publish binary artifacts without manual file transfers, or survive spot reclamation with dirty working state intact. Traditional shared POSIX filesystems either stall `git status` and compiler lookups on cross-region metadata round trips or require always-on metadata clusters that violate Kleya's scale-to-zero model.

Implementing Spaces as a headless pluggable capability binary (`kleya-spaced`) managed by `kleya` and routed over `kleyad`'s Unix-socket capability bus (`v1`) decouples filesystem and S3 dependencies from both `kleya` (CLI) and `kleya-noded` (Nodes execution): restarting `kleyad` or `kleya-noded` never drops an active NFSv3 mount, operator laptops mount Spaces without installing remote-execution handlers, and remote Nodes attach Spaces natively through `kleyad` over `kleya/core/1` with zero cross-CLI subprocess shelling.

This spec builds on [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and [CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md), and composes optionally with [Nodes (`kleya-noded`)](2026-12-21-pluggable_nodes_service.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`11-credentials-and-sso.md`](../../11-credentials-and-sso.md) | Extend `Session provider contract` with shared grant issuance rules and isolated native-store key namespaces for Spaces (`KeyEnvelope`) |
| Adds `.specs/spaces/README.md` | Package spec index with `Read first` pointer to global `.specs/` guidelines and Core/CLI contracts |
| Adds `.specs/spaces/specs/00-overview.md` | Problem, goals, non-goals, pluggable crate shape (`space-core`, `space-nfs`, `space-s3`, `space-daemon`), and scope summary for `kleya-spaced` |
| Adds `.specs/spaces/specs/01-domain-model.md` | Validated identifiers, entities (`SliceRoot`, `OpHeadRecord`, `CommitSigningCert`, `CommitAttestation`, etc.), relationships, lease fencing state machine, and named limits |
| Adds `.specs/spaces/specs/02-namespace-and-vcs.md` | Four consistency slices, headless `repo/` layout, `jj` workspaces, `git` worktrees, unattended hybrid commit signing, `.spaceignore` scratch, and `/artifacts` |
| Adds `.specs/spaces/specs/03-sparse-storage-and-s3.md` | Local encrypted `redb` engine, FastCDC + BLAKE3 chunking, encrypted `.spack` packlets, S3 prefix layout, and conditional-write protocol |
| Adds `.specs/spaces/specs/04-mesh-and-credentials.md` | End-to-end post-quantum `kleya/space/1` tunnel over `kleyad`'s capability bus, serverless peer discovery, local key wrapping, and Space-attached credentials |
| Adds `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` | Single-port `MOUNTv3` + `NFSv3` loopback server, local VFS locking, resilience to `kleyad`/`kleya-noded` restarts, offline degradation, epoch fencing, and quarantine recovery |
| Adds `.specs/spaces/specs/06-ipc-and-daemon.md` | Local `kleya-spaced` `0600` control socket (`caps/spaces/<space>.sock`), unmounted S3 worker mode, `kleya-spaced@<space>.service` lifecycle, and `kleya space` command mapping |
| Adds `.specs/spaces/specs/canonical-types.schema.json` | JSON Schema (Draft 2020-12) for Space configuration, S3 records, `kleya/space/1` frames, and local `kleya` ↔ `kleya-spaced` control IPC |

---

## Proposed changes

### `.specs/11-credentials-and-sso.md` → Session provider contract (Add)

Append after the paragraph on native stores and 1Password lookup keys (`dev.kleya.session.<preset>` and `Kleya/session/<preset>/<selector>`).

> Companion Spaces credential attachments managed through `kleya space creds` reuse the same two-phase `describe` and `issue` contract, preset variable allowlists, identity checks, and non-manufactured expiry rules. Space root key envelopes (`KeyEnvelope`) use the separate native-store namespace `dev.kleya.space.<space>` (account `master-key`, or configured `key_selector`) on macOS and target `Kleya/space/<space>/<selector>` (`master-key` when `key_selector` is unset) on Windows (storing `ML-DSA-65` as its 32-byte FIPS 204 seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)` so the serialized `KeyEnvelope` stays below Windows Credential Manager's 2560-byte blob limit), or an explicit `op` account/vault/item selector with field `kleya-space-master-key`. Neither capability enumerates or reads the other's store namespace.

### `.specs/spaces/README.md` (Add)

> # Kleya Spaces (`kleya-spaced`) specifications
>
> **Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding and testing discipline in [`../development-guidelines.md`](../development-guidelines.md), terminal conventions in [`../design-guidelines.md`](../design-guidelines.md), session credential rules in [`../11-credentials-and-sso.md`](../11-credentials-and-sso.md), Core capability bus rules in [`../core/specs/03-capability-bus-ipc.md`](../core/specs/03-capability-bus-ipc.md), and CLI command conventions in [`../cli/specs/01-command-tree.md`](../cli/specs/01-command-tree.md) apply across `kleya-spaced`.
>
> | Page | Topic |
> |---|---|
> | [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, pluggable crate graph, and scope summary |
> | [`specs/01-domain-model.md`](specs/01-domain-model.md) | Identifiers, entities, relationships, lease lifecycle, and named limits |
> | [`specs/02-namespace-and-vcs.md`](specs/02-namespace-and-vcs.md) | Consistency slices, `jj` workspaces, `git` worktrees, unattended commit signing, local scratch, and `/artifacts` |
> | [`specs/03-sparse-storage-and-s3.md`](specs/03-sparse-storage-and-s3.md) | Replicated metadata, FastCDC + BLAKE3 chunks, `.spack` packlets, and S3 conditional writes |
> | [`specs/04-mesh-and-credentials.md`](specs/04-mesh-and-credentials.md) | End-to-end `kleya/space/1` tunnel over `kleyad`, serverless discovery, client-side encryption, and Space-attached credentials |
> | [`specs/05-loopback-nfs-and-recovery.md`](specs/05-loopback-nfs-and-recovery.md) | Loopback `NFSv3` + `MOUNTv3` server, offline behavior, split-brain fencing, and quarantine |
> | [`specs/06-ipc-and-daemon.md`](specs/06-ipc-and-daemon.md) | Local `kleya-spaced` IPC, daemon lifecycle, `kleya-spaced@<space>.service`, and `kleya space` dispatch |
> | [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for every Spaces entity, wire frame, and local IPC message |

### `.specs/spaces/specs/00-overview.md` (Add)

> # Spaces (`kleya-spaced`) — Design Overview
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`../../architecture-principles.md`](../../architecture-principles.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md).
>
> `kleya-spaced` is the pluggable headless daemon that mounts one logical, geo-distributed sparse project disk across an operator workstation and multiple Kleya Nodes. It serves a pure-Rust loopback NFSv3 mount (`127.0.0.1`), transfers hot chunks peer-to-peer through local `kleyad` (`ALPN kleya/space/1`), and persists encrypted snapshots, chunk packlets, and lease records in an S3-compatible bucket with zero always-on servers. All human and agent commands enter through the unified `kleya space` CLI.
>
> ---
>
> ## Problem
>
> Multi-agent workflows span an operator laptop and ephemeral compute Nodes across regions (for example, ARM build Nodes in `eu-west-1` and GPU Nodes in `us-east-1`). Single-host `git worktree` tools cannot cross machine boundaries, while generic distributed POSIX filesystems require permanent metadata clusters and stall version-control and build commands on cross-region `stat()` latency.
>
> Agents also need controlled access to scoped credentials (`GH_TOKEN`, model API keys, cloud role sessions, and VCS author/signing identities) without writing secret files into a mounted working tree where `jj` auto-snapshotting or `git add` can commit them.
>
> ---
>
> ## Goals
>
> 1. Present one logical directory tree (`repo/`, `ws/`, `artifacts/`, `shared/`) across macOS and Linux hosts with sub-millisecond local metadata lookups.
> 2. Hydrate file contents sparsely at 64 KiB average FastCDC chunk granularity so multi-gigabyte Git packfiles and datasets transfer only read slices.
> 3. Support concurrent `jj` workspaces and `git` worktrees across geographies with 0 ms WAN write latency inside each machine's leased workspace.
> 4. Keep build churn and private files (`target/`, `node_modules/`, `.venv/`, `*.local`) strictly local to the active host.
> 5. Require no cloud infrastructure beyond one S3-compatible bucket supporting `If-Match`, `If-None-Match`, and byte-range `GET`.
> 6. Encrypt all remote S3 payloads, identifying S3 key tokens, local `redb` metadata values, local chunk caches, and local workspace upper extents at rest using `ChaCha20-Poly1305` and `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) backed by local operator stores, with zero internal `SHA-256` or cloud KMS dependencies.
> 7. Authenticate root manifests, grants, leases, and peer sessions with hybrid post-quantum `ML-DSA-65 + Ed25519` signatures and an end-to-end `ML-KEM-768` + `k_wire_psk` tunnel inside `kleya/space/1` streams bridged from `kleyad`, keeping Space encryption keys completely out of `kleyad` memory.
> 8. Attach expiring credentials, per-workspace VCS identities, and operator-attested per-workspace hybrid `mldsa65-ed25519` commit-signing subkeys without exposing secret files inside the mount.
> 9. Recover deterministically from network partitions, `kleyad` / `kleya-noded` restarts, and spot terminations via S3 epoch fencing, quarantine snapshots, and divergent-ref preservation.
>
> ## Non-goals
>
> - Shipping a separate human CLI binary (all UX lives in `kleya space ...`).
> - Embedding `iroh` or NAT traversal inside `kleya-spaced` (owned by `kleyad`).
> - FUSE kernel bindings (`libfuse`, `macFUSE`) or macOS kernel extensions.
> - Multi-writer concurrent POSIX edits to the same checked-out workspace directory from two machines simultaneously.
> - Cloud-managed KMS, external relational databases, Redis, etcd, or 24/7 coordinator servers.
> - Native Windows mounts (Linux under WSL remains compatible with the Windows Credential Manager bridge for operator key and grant lookup via `kleya`).
> - Automatic background lease theft on transient heartbeat timeouts without explicit `--takeover` or provider-confirmed Node termination.
>
> ---
>
> ## System shape
>
> ```text
> ┌───────────────────────────────────────────────────────────────────────────┐
> │                        kleya (CLI: `kleya space ...`)                     │
> │  keyring unlock ─ SpaceGrant minting ─ consent ─ caps/spaces/<s.sock>     │
> └──────────────────────────────────────┬────────────────────────────────────┘
>                                        │ 0600 Unix socket (Space IPC v1)
>                                        ▼
> ┌───────────────────────────────────────────────────────────────────────────┐
> │                     space-daemon (`kleya-spaced`)                         │
> │  local IPC server ─ bus client (kleyad.sock) ─ Space e2e crypto ─ leases  │
> └──────────────┬───────────────────────┬──────────────────────────┬─────────┘
>                │                       │                          │
>                ▼                       ▼                          ▼
> ┌─────────────────────┐ ┌─────────────────────────┐ ┌───────────────────────┐
> │      space-nfs      │ │       kleya-ipc         │ │       space-s3        │
> │ 127.0.0.1 MOUNTv3 + │ │ kleyad.sock +           │ │ S3-compatible store   │
> │ NFSv3 loopback srv  │ │ kleyad-streams.sock     │ │ If-Match + Range GET  │
> └──────────┬──────────┘ │ (ALPN kleya/space/1)    │ └───────────┬───────────┘
>            │            └─────────────────────────┘             │
>            └───────────────────────────┬────────────────────────┘
>                                        ▼
>                         ┌─────────────────────────────┐
>                         │         space-core          │
>                         │ model/   merkle/   slices/  │
>                         │ leases/  packlet/  crypto/  │
>                         │ ports/   limits/   fakes/   │
>                         └─────────────────────────────┘
> ```
>
> - **`space-core`** owns validated types, slice routing, FastCDC chunking, BLAKE3 Merkle trees, `.spack` codecs, `ChaCha20-Poly1305` envelope crypto, lease state machines, and deterministic multi-geo partition fakes. It imports only `kleya-core` (for `SessionSources`) and zero S3, `iroh`, or OS mount crates.
> - **`space-nfs`** implements an asynchronous pure-Rust ONC-RPC, `MOUNTv3`, and `NFSv3` server bound to `127.0.0.1` plus platform mount helpers (`mount_nfs` on macOS, `mount.nfs` on Linux).
> - **`space-s3`** implements the `ObjectStore` port against any S3-compatible endpoint using conditional `PUT` (`If-Match` / `If-None-Match`) and HTTP `Range` reads.
> - **`space-daemon` (`kleya-spaced`)** wires `space-core`, `space-nfs`, `space-s3`, and `kleya-ipc` into the headless per-Space daemon, keeping `iroh`, EC2 provisioning, and interactive CLI UX strictly outside the binary.
>
> ---
>
> ## Scope summary
>
> | Area | Implementation | Notes |
> |---|---|---|
> | Platforms | `aarch64-apple-darwin`, `{x86_64,aarch64}-unknown-linux-gnu` | Same target matrix and glibc 2.34 floor as `kleya` |
> | OS mount | Loopback `NFSv3` + `MOUNTv3` on `127.0.0.1` | Zero FUSE, zero kexts, `unsafe_code = "forbid"` across workspace |
> | Cloud storage | Any S3-compatible bucket (`If-Match`, `If-None-Match`, `Range`) | AWS S3, Cloudflare R2, Tigris, MinIO; direct from `kleya-spaced` |
> | Encryption & KDF | `aws-lc-rs` `ChaCha20-Poly1305` + `blake3` (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) | Zero internal `SHA-256`; covers S3 payloads/keys and local NVMe cache, `redb` values, and upper extents |
> | Post-quantum auth & KEX | Hybrid `mldsa65-ed25519` signatures + `ML-KEM-768` + `k_wire_psk` inner tunnel | `SpaceId = BLAKE3(root_pubkeys)`; `kleyad` never sees Space keys or plaintext |
> | Peer transport | Routed through local `kleyad` (`ALPN = b"kleya/space/1"`) | Dedicated QUIC connection per peer, 1:1 `UnixStream` claim-token bridge |
> | VCS support | Jujutsu (`jj workspace`) and Git (`git worktree`) | Headless `repo/` store + leased `ws/<name>/` checkouts + hybrid `mldsa65-ed25519` unattended commit signing |
> | Release | `cargo-dist` in `antstanley/kleya` (`kleya-spaced-<target>.tar.xz`) | Published alongside `kleya`, `kleyad`, `kleya-noded`, and first-party provider plugins under one `blake3.sum` |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Target Linux Nodes provide `mount.nfs` (`nfs-utils` on Amazon Linux 2023) and passwordless `sudo` for the development user, while macOS hosts provide `/sbin/mount_nfs`.
> - The selected S3-compatible bucket enforces strong read-after-write consistency and atomic `If-Match` and `If-None-Match` conditional writes.
> - Clocks across participating hosts stay within five minutes for credential and presence expiry checks; lease fencing relies on monotonic integer epochs rather than wall-clock ordering.
>
> **Decisions**
>
> - *Headless `kleya-spaced` binary driven by `kleya space` CLI.* **Separate the Spaces daemon binary from the human/agent CLI and from Core networking (`kleyad`).** Prevents `kleya-noded` or `kleyad` restarts from dropping live NFSv3 mounts, keeps `space-nfs`/`redb`/`aws-sdk-s3` out of `kleya`, and lets laptops mount Spaces without installing `kleya-noded`.
> - *Skip FUSE.* **Use a single pure-Rust loopback NFSv3 server on both macOS and Linux.** Eliminates `libfuse` C bindings, preserves `unsafe_code = "forbid"` workspace-wide, and avoids macOS Recovery Mode kernel-extension installation.
> - *Zero cloud servers.* **Coordinate exclusively through S3 conditional writes and `kleyad`-bridged peer-to-peer streams.** Keeps idle infrastructure cost at zero beyond stored S3 bytes.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/01-domain-model.md` (Add)

> # 01 — Domain Model
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`../../01-domain-model.md`](../../01-domain-model.md) and [`canonical-types.schema.json`](canonical-types.schema.json).
>
> `space-core::model` defines validated identifiers, slice descriptors, cryptographic grants, Merkle metadata nodes, and lease records. Constructors validate all bounds at parse time.
>
> ---
>
> ## Identifiers and named limits
>
> | Newtype / Constant | Rule / Value | Purpose |
> |---|---|---|
> | `SpaceName` | `^[a-z0-9][a-z0-9-]{0,62}$` (max 63 bytes) | Local handle and mount directory name |
> | `WorkspaceName` | `^[a-z0-9][a-z0-9_-]{0,62}$` (max 63 bytes, excludes `repo`, `artifacts`, `shared`) | Handle under `ws/<name>` |
> | `SpaceId` | 64 lowercase hex chars (`BLAKE3` of canonical root `HybridSigningPublicKey`) | Algorithm-agile cryptographic identity of a Space |
> | `HybridSigningPublicKey` | `mldsa65-ed25519` (`1_952`-byte `ML-DSA-65` + `32`-byte `Ed25519`, base64) | Composite root or member verifying key bundle |
> | `HybridSignature` | `mldsa65-ed25519` (`3_309`-byte `ML-DSA-65` + `64`-byte `Ed25519`, base64) | Composite post-quantum + classical signature; both halves must verify |
> | `SliceKind` | `union-cas` \| `coord` \| `leased-workspace` \| `local-scratch` | Consistency slice discriminator |
> | `LeaseMode` | `optimistic` \| `strict` | Offline continuation vs grace-window halt policy |
> | `VcsMode` | `jj` \| `git` \| `both` | Enabled version-control workspace integrations |
> | `INLINE_FILE_BYTES_MAX` | `4_096` | Files at or below 4 KiB ride inline in `InodeEntry` |
> | `SINGLE_CHUNK_BYTES_MAX` | `65_536` | Files at or below 64 KiB store one `Blake3Digest` without FastCDC |
> | `CHUNK_MIN_BYTES` / `AVG` / `MAX` | `16_384` / `65_536` / `262_144` | FastCDC Gear-hash cut bounds |
> | `LOCAL_EXTENT_BYTES` | `65_536` | Fixed plaintext slice size per AEAD-sealed extent block in the local workspace upper store |
> | `PACKLET_TARGET_BYTES` / `MAX` | `8_388_608` / `16_777_216` | Bundled `.spack` size threshold and hard ceiling |
> | `SNAPSHOT_DEBOUNCE_MS` | `350` | Coalescing window for dirty local workspace writes |
> | `LEASE_HEARTBEAT_SECONDS` | `20` | Background S3 presence and lease refresh cadence |
> | `LEASE_STRICT_GRACE_SECONDS` | `120` | Maximum offline duration in `strict` lease mode before fencing local writes |
> | `GIT_LOCK_TTL_SECONDS` | `15` | Stale recovery ceiling on `refs/git_lock.sealed` |
> | `COLD_READ_JUKEBOX_SECONDS` | `5` | Window during which offline cold reads return `NFS3ERR_JUKEBOX` |
> | `COLD_READ_TIMEOUT_SECONDS` | `15` | Hard bound before an unreachable cold chunk returns `NFS3ERR_IO` |
>
> Compile-time assertions in `space-core::limits` verify `INLINE_FILE_BYTES_MAX < CHUNK_MIN_BYTES`, `CHUNK_MIN_BYTES < CHUNK_AVG_BYTES`, `CHUNK_AVG_BYTES == SINGLE_CHUNK_BYTES_MAX`, `CHUNK_AVG_BYTES < CHUNK_MAX_BYTES`, `CHUNK_MAX_BYTES < PACKLET_TARGET_BYTES`, `PACKLET_TARGET_BYTES <= PACKLET_MAX_BYTES`, and `COLD_READ_JUKEBOX_SECONDS < COLD_READ_TIMEOUT_SECONDS`.
>
> `SpaceId` is computed deterministically as `blake3::hash(b"kleya-space-pubkey-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`. Every `HybridSignature` signs and verifies a domain-separated byte transcript `b"kleya-space-sig-v1\0" || <record_tag_ascii> || b"\0" || <canonical_cbor_payload_without_signature>`; verification succeeds only when both the `ML-DSA-65` and `Ed25519` halves pass. For member-signed S3 records (`PeerPresence`, `WorkspaceLease`, `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `GitRefLock`, `QuarantineRecord`), verifiers require either `grant = null` with `BLAKE3(signer_public_key) == space_id` (root signer) or a root-signed `SpaceGrant` matching `space_id`, `member`, `signer_public_key`, and (for mutating records) `role == "writer"` and allowed `workspaces`. `CommitAttestation` (`record_tag = "commit-attestation"`) is signed with the active `CommitSigningCert.commit_public_key` rather than a root or member key.
>
> ---
>
> ## Entities
>
> - **`SpaceConfig`** — local per-Space configuration record (`~/.config/kleya/spaces/<space>/config.toml`, also accepted as YAML, JSON, or JSONC) holding `space_name`, `space_id`, `bucket`, `prefix`, optional `endpoint_url` and `region`, `key_store`, optional `key_selector` (required when `key_store == "op"`), `cache_max_gib`, `commit_signing` (`bool`, default `true`), `credential_sources` (`SessionSources`), and optional `author_template` (`AuthorIdentity`).
> - **`SealedEnvelope`** — self-contained AEAD wrapper (`version`, 32-byte random `salt_b64`, 12-byte `nonce_b64`, `ciphertext_b64`) used for every S3 control record so no workspace names, peer addresses, or VCS pointers appear in plaintext at rest.
> - **`SpaceManifest`** — root metadata decrypted from `manifest.sealed` in S3: `version` (`1`), `space_id`, `space_name`, `root_public_key` (`HybridSigningPublicKey` whose `BLAKE3` digest equals `space_id`), `vcs` (`VcsMode`), `created_at`, `key_check_b64` (AEAD verification tag), `default_ignore` patterns, and root `signature` (`HybridSignature`). It contains no wrapped private key material.
> - **`KeyEnvelope`** — local operator keyring record unlocked exclusively by `kleya` CLI binding `space_id` to its 32-byte FIPS 204 `ML-DSA-65` seed (`mldsa65_seed_b64`, reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`), 32-byte `Ed25519` seed (`ed25519_seed_b64`), 32-byte master AEAD key (`master_aead_key_b64`), and optional 32-byte local-cache key salt (`local_disk_salt_b64`) inside a native store (`< 400` bytes JSON, within Windows Credential Manager's 2560-byte limit) or `0600` file.
> - **`SpaceGrant`** — root-signed capability (`HybridSignature`) issued to a `member` (`IrohEndpointId` owned by that host's `kleyad`) and binding `member_public_key` (`HybridSigningPublicKey` generated in `kleya-spaced` RAM), authorizing `role` (`writer` or `reader`), allowed `workspaces` (empty on `writer` grants authorizes all workspaces; non-empty restricts mutations to listed workspaces), `issued_at`, and `expires_at`. A `BLAKE3`-derived domain subkey bundle accompanies enrollment only over an encrypted channel.
> - **`PeerPresence`** — per-node S3 record decrypted from `peers/<endpoint_mac>.sealed` carrying `space_id`, `endpoint_id`, `member_public_key`, optional `grant` (`SpaceGrant`), `relay_url`, `direct_addrs`, `leased_workspaces`, `updated_at`, and member `signature`.
> - **`WorkspaceLease`** — persistent S3 CAS record decrypted from `leases/ws-<ws_mac>.sealed` carrying `space_id`, `workspace`, nullable `holder` (`IrohEndpointId`, `null` when released), nullable `holder_public_key` (`HybridSigningPublicKey`), monotonic `epoch` (`u64 >= 1`), `mode` (`optimistic` or `strict`), `root_snapshot` (`Blake3Digest`), `vcs` (`jj`, `git`, or `both`), `updated_at`, `signer_public_key`, optional `grant`, and `signature`.
> - **`SliceRoot`** — S3 CAS head pointer decrypted from `roots/union_cas.sealed` and `roots/coord.sealed` carrying `space_id`, `slice` (`union-cas` or `coord`), monotonic `seq` (`u64 >= 1`), `root_snapshot` (`Blake3Digest`), `updated_at`, `author_endpoint`, `signer_public_key`, optional `grant`, and `signature` so cold mounts hydrate non-workspace slices when zero peers are online.
> - **`OpHeadRecord`** — signed `jj` operation-head marker decrypted from `refs/op_heads/<op_mac>.sealed` carrying `space_id`, `op_id`, `workspace`, `created_at`, `signer_public_key`, optional `grant`, and `signature`.
> - **`InodeEntry` & `ChunkRef`** — directory Merkle tree nodes mapping relative names to file mode, byte size, `mtime_ns`, and payload descriptor (`Inline`, `SingleChunk`, `Chunked`, `Symlink`, or `Dir`).
> - **`SnapshotHeader`** — signed root descriptor for a non-scratch slice revision (`space_id`, `slice`, optional `workspace`, `epoch`, `seq`, optional `parent_snapshot`, `root_tree`, `created_at`, `author_endpoint`, `signer_public_key`, optional `grant`, `signature`).
> - **`PackletHeader` & `PackletIndexEntry`** — plaintext 40-byte framing prefix + AEAD-encrypted chunk table at offset 40 of each `.spack` object mapping `chunk` (`Blake3Digest`) to `(frame_offset, frame_len, uncompressed_len)` and implicit 1-based frame counter nonce.
> - **`AuthorIdentity` & `SealedCredentials`** — public per-workspace VCS attribution (`author_name`, `author_email`) and ChaCha20-Poly1305 sealed `SessionPacket` (`version`, `space_id`, `generation`, `expires`, `salt_b64`, `nonce_b64`, `ciphertext_b64`, root `signature`) carrying expiring grants across Space members.
> - **`CommitSigningCert` & `CommitAttestation`** — operator- or `SpaceGrant`-attested per-(workspace, epoch) commit-signing certificate (`cert_id`, `space_id`, `workspace`, `epoch`, `holder`, `author`, `commit_public_key`, `issued_at`, `expires_at`, `signer_public_key`, optional `grant`, `signature`) and detached post-quantum `mldsa65-ed25519` commit attestation (`space_id`, `workspace`, `epoch`, `cert_id`, `vcs`, `payload_blake3`, `sshsig_blake3`, optional `commit_id`, `created_at`, `signature` by `commit_public_key`) pairing with the subkey's OpenSSH `SSHSIG` on unattended `git` and `jj` commits.
> - **`GitRefLock` & `QuarantineRecord`** — short-lived lock record for `.git/refs` updates and recovery pointer published when a fenced host preserves orphaned offline edits, both binding `space_id`, `signer_public_key`, optional `grant`, and `signature`.
> - **`ControlFrame`** — encrypted `kleya/space/1` CBOR peer message (`AnnounceSnapshot`, `AnnounceOpHeads`, `AnnounceCredentials`, or `RevokeCredentials`).
> - **`SpaceIpcRequest` & `SpaceIpcResponse`** — versioned local `0600` Unix-socket RPC frames (`caps/spaces/<space>.sock`) exchanged between `kleya space ...` and `kleya-spaced`.
>
> ---
>
> ## Relationships
>
> ```text
> SpaceManifest 1───* WorkspaceLease 1───1 SnapshotHeader (workspace head)
>       │                   │                     │
>       ├── 2 SliceRoot ────┼────────────────────▶│ (union-cas & coord heads)
>       │                   ├── 0..* CommitSigningCert 1───* CommitAttestation
>       │                   │                     │
>       │                   │ held by (0..1)      └── references ──* InodeEntry
>       │                   ▼                                            │
>       ├───────────* PeerPresence (IrohEndpointId)                      ▼
>       ├───────────* SpaceGrant (authorizes peer)                   ChunkRef *──* PackletHeader
>       ├───────────* OpHeadRecord (active jj op_heads)
>       └───────────* SealedCredentials (generation, expires)
> ```
>
> ---
>
> ## Lifecycle: workspace lease and partition fencing
>
> `kleya space ws create` writes the initial `leases/ws-<ws_mac>.sealed` record with `If-None-Match: "*"` at `epoch = 1`. Subsequent releases (`ws release`, clean `unmount`), re-attachments (`ws attach`), and takeovers (`ws attach --takeover`) never delete the lease object; each transition updates `leases/ws-<ws_mac>.sealed` via `If-Match` and increments `epoch`, preserving `root_snapshot` while unleased and preventing ABA epoch resets.
>
> ```text
>   (ws create: If-None-Match "*" -> epoch=1)
>                       │
>                       ▼
>         Unleased(holder=none, epoch=E) ◀──(ws release / unmount: If-Match -> E+1)──┐
>                       │                                                            │
>                       │ ws attach (If-Match -> epoch=E+1)                          │
>                       ▼                                                            │
>              Active(holder=A, E+1) ────────────────────────────────────────────────┘
>                 │               │
>    network lost │               │ B runs `ws attach --takeover`
>    (optimistic) ▼               │ or Kleya confirms A Terminated
>          OfflineDirty(A, E+1)   │ (If-Match -> epoch=E+2)
>            │          │         ▼
>            │          │      Active(holder=B, epoch=E+2)
>            │          │         ▲
>            ▼          └─────────┤ A reconnects, gets HTTP 412 (remote epoch > E+1):
>     Active(A, E+1)              │ 1. Fence local ws read-only & stop child (exit 75)
>     (S3 still E+1: flush)       │ 2. Upload chunks + QuarantineRecord
>                                 │ 3. Track winning epoch snapshot
> ```
>
> ---
>
> ## Required query patterns
>
> | Query | Access path | Where used |
> |---|---|---|
> | Resolve slice & workspace heads | S3 `GET roots/{union_cas,coord}.sealed` and `leases/ws-<ws_mac>.sealed` (+ ETags cached in `redb`) | `mount`, `ws attach`, `ws release`, heartbeat flush |
> | Discover active mesh peers | S3 `LIST peers/` + `GET` changed `<endpoint_mac>.sealed` | Startup discovery and background peer refresh |
> | Lookup directory entry or inode | Local encrypted `redb` `(slice_root, parent_inode, name)` table | `NFSPROC3_LOOKUP`, `GETATTR`, `READDIRPLUS` (0 ms WAN) |
> | Hydrate file byte range | Local upper extent -> local NVMe chunk LRU -> `kleyad`-bridged `FETCH_CHUNKS` -> `redb` `PackletHeader` offset + S3 `Range GET` | `NFSPROC3_READ` |
> | Reconcile `jj` operation heads | Union of local `op_heads`, S3 `refs/op_heads/*.sealed`, and `AnnounceOpHeads` | `repo/.jj/repo/op_heads/heads/` lookups |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - S3 object ETags change on every overwrite and `PUT` with `If-Match` rejects stale ETags with HTTP `412 Precondition Failed`.
>
> **Decisions**
>
> - *Monotonic integer epochs over wall-clock leases.* **Fencing compares `u64` epochs advanced via S3 `If-Match`.** Clock skew across hosts cannot allow a stale writer to overwrite a newer lease holder.
> - *Explicit takeover rule.* **Heartbeats report liveness, never trigger automatic takeover.** Prevents transient regional network drops from causing unnecessary split-brain quarantines.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/02-namespace-and-vcs.md` (Add)

> # 02 — Logical Namespace and Version Control Semantics
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> Every host mounts a Space as a single directory tree divided into the four consistency slices defined in [`01-domain-model.md`](01-domain-model.md) (see [`00-overview.md`](00-overview.md) for system shape). Slice rules align filesystem operations with Jujutsu (`jj`) and Git (`git`) on-disk invariants so concurrent multi-geo agents avoid lock contention and repository corruption.
>
> ---
>
> ## Responsibilities
>
> 1. Route every path inside the mount to one of four deterministic slice types (`UnionCas`, `Coord`, `LeasedWorkspace`, `LocalScratch`).
> 2. Maintain a headless backing repository under `repo/` shared by all workspaces under `ws/<workspace>/`.
> 3. Keep platform-specific build outputs and local secrets isolated to the host that created them.
> 4. Expose intentional cross-machine outputs under `artifacts/` and lightweight coordination files under `shared/`.
>
> ---
>
> ## Directory layout and slice routing
>
> ```text
> <mount-root>/
> ├── repo/                              # Headless repository (no root working copy)
> │   ├── .git/
> │   │   ├── objects/                   # Slice 1: UnionCas
> │   │   ├── refs/                      # Slice 2: Coord (git_lock.sealed on .lock)
> │   │   ├── packed-refs                # Slice 2: Coord (git_lock.sealed on .lock)
> │   │   ├── config                     # Slice 2: Coord (managed VCS guardrails)
> │   │   ├── kleya-space/allowed_signers # Slice 2: Coord (read-only synthesized OpenSSH allowed_signers)
> │   │   └── worktrees/<ws>/            # Slice 3: LeasedWorkspace(<ws>)
> │   └── .jj/
> │       └── repo/
> │           ├── store/                 # Slice 1: UnionCas (git_target -> ../../../.git)
> │           ├── op_store/              # Slice 1: UnionCas
> │           ├── index/                 # Slice 1: UnionCas
> │           ├── workspace_store/       # Slice 2: Coord (relative ../../../ws/<ws> map)
> │           └── op_heads/heads/        # Slice 2: Coord (OR-Set union)
> ├── ws/
> │   ├── <ws>/                          # Slice 3: LeasedWorkspace(<ws>)
> │   │   └── target/, node_modules/...  # Slice 4: LocalScratch (.spaceignore)
> │   └── .quarantine/<ws>@epoch-<E>/    # Read-only fenced recovery trees
> ├── artifacts/                         # Slice 1: UnionCas (publish-once outputs)
> └── shared/                            # Slice 2: Coord (blackboard and task claims)
> ```
>
> Direct working-tree file creation at `repo/` outside `.git/` and `.jj/` returns `NFS3ERR_ACCES`. All checkouts reside under `ws/<ws>/`.
>
> ---
>
> ## Jujutsu (`jj workspace`) mechanics
>
> `kleya space ws create <space> <ws>` initializes `ws/<ws>/.jj/repo` containing the relative byte string `../../../repo/.jj/repo` (resolved relative to `ws/<ws>/.jj/`, with `repo/.jj/repo/store/git_target` pointing to `../../../.git`), registers `../../../ws/<ws>` in `repo/.jj/repo/workspace_store/`, and creates `ws/<ws>/.jj/working_copy/` inside Slice 3 (`LeasedWorkspace(<ws>)`).
>
> - Working-copy lock files (`working_copy.lock`), `checkout`, and `tree_state` remain private to `<ws>`'s single-writer lease.
> - New commits, trees, blobs, and operation records written under `repo/.jj/repo/store/`, `repo/.git/objects/`, `repo/.jj/repo/op_store/`, and `repo/.jj/repo/index/` replicate asynchronously as immutable Slice 1 objects.
> - Directory mutations in `repo/.jj/repo/op_heads/heads/` map to an Observed-Remove Set backed by AEAD-sealed `refs/op_heads/<op_mac>.sealed` objects in S3 (where `<op_mac>` is hex `blake3::keyed_hash(&k_name, op_id.as_bytes())` and the decrypted payload is a writer-signed `OpHeadRecord`) plus `AnnounceOpHeads` frames over `kleya/space/1`. Concurrent `jj` commands in different regions leave multiple head IDs present, which `jj` merges automatically on the next invocation using its operation DAG (`View::wc_commit_ids` keys working-copy commits by `WorkspaceId`).
>
> ---
>
> ## Git (`git worktree`) mechanics
>
> When Git worktrees are enabled on a Space (`--vcs git` or `--vcs both`), `kleya-spaced` enforces four invariants on `repo/.git/`:
>
> 1. **Relative pointer paths.** `repo/.git/config` sets `worktree.useRelativePaths = true` (Git 2.48+). `ws/<ws>/.git` stores `gitdir: ../../repo/.git/worktrees/<ws>` and `repo/.git/worktrees/<ws>/gitdir` stores `../../../../ws/<ws>/.git` (with `commondir` set to `../..`) so mounts at `/Users/<op>/space/<name>` and `/home/ec2-user/space/<name>` resolve identically. If an older Git client writes an absolute host prefix matching the local mount root, `kleya-spaced` rewrites it to the matching relative form before snapshotting.
> 2. **Lease-bound worktree index.** `repo/.git/worktrees/<ws>/` (`index`, `HEAD`, `logs/`, `commondir`) routes to `LeasedWorkspace(<ws>)`. `git status`, `git diff`, and `git add` run locally with zero network round trips.
> 3. **Disabled background garbage collection.** `repo/.git/config` enforces `gc.auto = 0` and `maintenance.auto = false`. Worker hosts never unlink loose objects or rewrite packfiles implicitly; repository compaction runs only through `kleya space gc` holding `refs/git_lock.sealed` and retaining tombstoned objects for a grace epoch.
> 4. **Coordinated ref locks with offline journal fallback.** Creating a `.lock` file under `repo/.git/refs/` or `repo/.git/packed-refs.lock` while online acquires `refs/git_lock.sealed` via S3 `If-None-Match: "*"` (`GIT_LOCK_TTL_SECONDS = 15`), flushes referenced Slice 1 objects before committing the ref rename, and deletes `refs/git_lock.sealed`. While offline, ref transitions `(ref_name, old_oid, new_oid)` record in the encrypted local journal and replay via compare-and-swap on reconnect; if `ref_name` moved away from `old_oid` remotely, `kleya-spaced` preserves `new_oid` at `refs/heads/space-diverged/<branch>-<endpoint_short>` without overwriting the remote ref.
>
> ---
>
> ## Unattended commit signing (`git` and `jj`)
>
> When `SpaceConfig.commit_signing` is `true` (default), acquiring or attaching a writer lease (`ws create`, `ws attach`, `space attach --node`) mints an ephemeral per-(workspace, epoch) composite `mldsa65-ed25519` subkey in `kleya-spaced`'s `Zeroizing` RAM (`cert_id = blake3::hash(b"kleya-space-commit-key-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`), and publishes a signed `CommitSigningCert` to `commits/certs/<cert_mac>.sealed` (where `<cert_mac>` is hex `blake3::keyed_hash(&k_name, cert_id.as_bytes())`, attested either directly by the operator's root `HybridSigningPublicKey` or by the holder's writer `SpaceGrant`, with `expires_at` capped by `SpaceGrant.expires_at`).
>
> - `repo/.git/kleya-space/allowed_signers` is a deterministic read-only (`NFS3ERR_ROFS` on direct POSIX writes or unlinks) virtual `Coord` file synthesized locally by `kleya-spaced` from the verified `CommitSigningCert` set in `commits/certs/*.sealed` (ordered by `cert_id`, formatting `<author_email> namespaces="git",valid-after="<UTC>",valid-before="<UTC>" ssh-ed25519 <pub>`), eliminating multi-writer file races and unauthenticated signer injection.
> - `kleya space exec --space <space> --ws <ws>` configures `git` (`gpg.format = ssh`, `commit.gpgsign = true`, `user.signingkey = key::ssh-ed25519 <pub>`, `gpg.ssh.program` invoking `kleya space sign-commit`, `gpg.ssh.allowedSignersFile` pointing to `repo/.git/kleya-space/allowed_signers`) and `jj` (`signing.behavior = "own"`, `signing.backend = "ssh"`, `signing.key = "ssh-ed25519 <pub>"`, `signing.backends.ssh.program` invoking `kleya space sign-commit`, `signing.backends.ssh.allowed-signers` pointing to `repo/.git/kleya-space/allowed_signers`) through environment variables without writing private keys into the mount.
> - Because `git` and `jj` pass the unsigned commit buffer `P` to `sign-commit` on stdin and compute the VCS `commit_id` only after embedding the returned `SSHSIG`, `kleya-spaced` keys attestations on `payload_blake3 = blake3::hash(P)`. On each `-Y sign` request over `caps/spaces/<space>.sock`, `kleya-spaced` checks that its workspace lease epoch is still unfenced and `now < cert.expires_at`, emits a standard OpenSSH `SSHSIG` (`namespace = "git"`) from the subkey's `Ed25519` half (`sshsig_blake3 = blake3::hash(sshsig_pem_bytes)`), and records a detached `CommitAttestation` signed by `CommitSigningCert.commit_public_key` (`HybridSignature` over the `commit-attestation` CBOR transcript binding `cert_id`, `vcs`, `payload_blake3`, and `sshsig_blake3`, with optional `commit_id`) under `commits/sigs/<payload_mac>.sealed` (`<payload_mac> = hex(blake3::keyed_hash(&k_name, payload_blake3.as_bytes()))`, queued in the local encrypted journal while offline and flushed with Slice 1 objects before ref updates). `kleya space sign-commit` also implements `-Y find-principals`, `-Y check-novalidate`, and `-Y verify` against `allowed_signers` so `git log --show-signature`, `git verify-commit`, and `jj log` verify signatures inside `kleya space exec`.
> - Releasing a lease, unmounting, `SpaceGrant` expiry, or HTTP `412` epoch fencing immediately zeroizes the in-memory commit-signing private key. `kleya space verify-commit <space> <rev>` resolves `<rev>` via `kleya-spaced`, extracts its embedded `SSHSIG` and unsigned commit payload `P`, derives `payload_blake3` and `<payload_mac>`, fetches `commits/sigs/<payload_mac>.sealed` and `commits/certs/<cert_mac>.sealed`, and verifies (1) `CommitSigningCert`'s root or `SpaceGrant` `HybridSignature` chain back to `SpaceId`, (2) `CommitAttestation`'s `HybridSignature` under `commit_public_key`, and (3) the embedded `SSHSIG` over `P` under `commit_public_key`'s `Ed25519` half.
>
> ---
>
> ## Local scratch (Slice 4) and `/artifacts` (Slice 1)
>
> `.spaceignore` at `ws/<ws>/.spaceignore` (seeded with built-in defaults `**/target/`, `**/node_modules/`, `**/.venv/`, `**/__pycache__/`, `**/.pytest_cache/`, `**/*.local`, `**/.env.local`) marks matching subtrees as Slice 4 (`LocalScratch`).
>
> - Slice 4 paths exist inside the lease-holder's encrypted local NVMe upper extent store and remain invisible to snapshot hashing, S3 uploads, and remote read-only observers.
> - By default Slice 4 directories stay in-place inside `kleya-spaced`'s encrypted loopback upper store so tools sensitive to symlink `realpath` resolution (such as Node.js `node_modules`) see canonical paths and all local scratch bytes remain encrypted at rest under `kleya-spaced`'s memory-only key.
> - `kleya space scratch link <space> <ws> <relpath> [--unencrypted-host-scratch]` replaces a Slice 4 directory (such as `target`) with a native POSIX symlink to `/var/tmp/kleya-space/<space>/<ws>/<relpath>` so compiler `mmap` and linker writes bypass loopback TCP entirely. Because native `/var/tmp` files bypass `kleya-spaced` extent encryption and rely instead on host volume encryption (macOS FileVault or encrypted root EBS volumes on Kleya Nodes), `scratch link` requires interactive confirmation or `--unencrypted-host-scratch`, and `kleya space unmount` removes `/var/tmp/kleya-space/<space>/`.
> - Cross-machine build outputs and datasets publish explicitly into `artifacts/<path>` via atomic `RENAME3` or `kleya space artifact publish <space> <source-file> <artifact-relpath>`. Once published, files under `artifacts/` are immutable (`NFS3ERR_ROFS` on in-place modification; replacement uses temp write + rename or a new versioned path).
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Git 2.48 or newer and `jj` are installed on Kleya Nodes by the bootstrap template; the VFS relative-path normalizer covers older local Git installations on operator laptops.
>
> **Decisions**
>
> - *Headless `repo/` directory.* **Forbid a working-tree checkout in `repo/`.** Eliminates contention on a root `.git/index` and colocated `.git/HEAD` across machines.
> - *In-place scratch default with opt-in symlink escape.* **Keep `node_modules/` in-place in the local upper store and reserve native `/var/tmp` symlinks for explicit `scratch link` targets.** Node's module resolver resolves symlinks by default and breaks peer-dependency lookup when `node_modules` points outside the project hierarchy.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/03-sparse-storage-and-s3.md` (Add)

> # 03 — Sparse Storage Engine and S3 Protocol
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> `kleya-spaced` separates eager, lightweight metadata replication from lazy, sub-file data hydration for the Merkle entities defined in [`01-domain-model.md`](01-domain-model.md). Every participating host caches the full namespace metadata tree in an embedded `redb` database while fetching file payload chunks on demand from online peers via `kleyad` or encrypted `.spack` packlets directly from S3-compatible object storage.
>
> ---
>
> ## Responsibilities
>
> 1. Maintain local transactional tables for slice roots, inodes, chunk manifests, packlet offset directories, and LRU cache accounting.
> 2. Split files larger than `65_536` bytes with FastCDC and address every chunk by its 32-byte `BLAKE3` digest.
> 3. Bundle dirty chunks into encrypted `4–16 MiB` `.spack` objects so small-file trees never incur per-file S3 request amplification.
> 4. Enforce causal upload ordering: all `.spack` objects referenced by a snapshot or VCS pointer reach S3 (or peer memory for peer-only announcements) before the pointer object is written.
>
> ---
>
> ## Chunking, Packlets and at-rest encryption
>
> | File size | Representation in `InodeEntry` | Hydration cost |
> |---|---|---|
> | `0..=4_096` bytes | `Inline { data_b64 }` inside `.snap` | 0 additional fetches after snapshot load |
> | `4_097..=65_536` bytes | `SingleChunk { blake3 }` | 1 chunk lookup |
> | `> 65_536` bytes | `Chunked { manifest_blake3 }` (`InodeEntry.size` holds total bytes) | Byte-range binary search over `ChunkRef` `(offset, len, blake3)` entries; hydrates only touched chunks |
>
> `kleya-spaced` encrypts data and metadata at rest across both S3-compatible object storage and local host NVMe disks using RFC 8439 `aws_lc_rs::aead::CHACHA20_POLY1305` (12-byte nonces) and a two-tier `BLAKE3` key hierarchy (`blake3::derive_key` with static compile-time context strings followed by `blake3::keyed_hash` / `BLAKE3-XOF`), eliminating `SHA-256`, `HMAC-SHA256`, and `HKDF-SHA256` from all Space protocols:
>
> 1. **Domain root derivation (`blake3::derive_key`).** From the 256-bit Space Master Key, `space-core` derives disjoint 256-bit domain keys using hardcoded ASCII context constants:
>    - `k_obj_root = blake3::derive_key("kleya-space 2026-12 v1 s3-object-prf", &master_key)`
>    - `k_name = blake3::derive_key("kleya-space 2026-12 v1 s3-name-mac", &master_key)`
>    - `k_local_root = blake3::derive_key("kleya-space 2026-12 v1 local-disk-prf", &master_key)`
>    - `k_wire_psk = blake3::derive_key("kleya-space 2026-12 v1 wire-psk", &master_key)`
> 2. **Remote S3 payload encryption (`k_obj`).** Every remote object generates a fresh 32-byte random `object_salt` (`aws_lc_rs::rand::SystemRandom`), computes `k_obj = blake3::keyed_hash(&k_obj_root, &object_salt)`, and seals payloads with `ChaCha20-Poly1305`:
>    - **Control records** (`manifest.sealed`, `roots/*.sealed`, `peers/*.sealed`, `leases/*.sealed`, `commits/certs/*.sealed`, `commits/sigs/*.sealed`, `refs/op_heads/*.sealed`, `refs/git_lock.sealed`, `quarantine/*.sealed`) serialize as `SealedEnvelope` JSON/CBOR documents (32-byte `salt_b64` + 12-byte `nonce_b64`) so workspace names, slice pointers, peer addresses, lease holders, commit certificates, and `jj` operation IDs remain ciphertext in S3.
>    - **`SealedCredentials` packets** (`grants/current.sealed` and peer credential broadcasts) derive `k_creds = blake3::keyed_hash(&k_obj_root, &salt_32b)`, seal the serialized `SessionPacket` under a 12-byte `nonce_b64` with AAD `b"kleya-space-creds-v1\0" || space_id || b"\0" || generation || expires_be8`, and carry a root `HybridSignature`.
>    - **`.snap` objects** (`snapshots/<blake3>.snap`, `refs/git_refs.snap`) prefix a 32-byte `object_salt` and compress a serialized CBOR bundle (`SnapshotHeader`, `children_blake3 -> Vec<InodeEntry>` directory tables, and `manifest_blake3 -> Vec<ChunkRef>` file chunk manifests) with zstd (level 3) before AEAD sealing at frame counter `0`.
>    - **`.spack` objects** carry a 40-byte unencrypted framing prefix (`4-byte magic/version b"SPK\x01" || 4-byte big-endian u32 header_frame_len || 32-byte object_salt`), an AEAD-sealed zstd-compressed `PackletHeader` at bytes `40..(40 + header_frame_len)` (12-byte big-endian frame counter nonce `0`) listing `PackletIndexEntry` records, and sequential independently AEAD-sealed zstd-compressed chunk frames (`entries[i]` sealed under 12-byte big-endian frame counter nonce `i + 1`). `packlet_blake3` (and the `<blake3>` key in `packlets/<blake3>.spack`) equals `blake3::hash(b"kleya-space-packlet-v1\0" || object_salt || entries[0].chunk || ... || entries[N-1].chunk)`. Caching the decrypted header `(frame_offset, frame_len, frame_index)` locally lets any host fetch one 64 KiB chunk out of a 16 MiB packlet with a single HTTP `Range: bytes=<start>-<end>` request and verify `blake3(plaintext)` against the expected `Blake3Digest`.
> 3. **Remote S3 object-key anonymization (`k_name`).** `blake3::keyed_hash(&k_name, token.as_bytes())` maps `<workspace>`, `<endpoint_id>`, `<op_id>`, `<cert_id>`, `<payload_blake3>`, and `<workspace>:<fenced_epoch>:<holder>` to 64-char lowercase hex tokens in S3 paths (`leases/ws-<ws_mac>.sealed`, `peers/<endpoint_mac>.sealed`, `refs/op_heads/<op_mac>.sealed`, `commits/certs/<cert_mac>.sealed`, `commits/sigs/<payload_mac>.sealed`, `quarantine/<quarantine_mac>.sealed`), preventing bucket listings from leaking project structure, epoch numbers, certificate digests, or topology.
> 4. **Local host disk at-rest encryption (`k_local`).** On mount, `kleya-spaced` computes `k_local = blake3::keyed_hash(&k_local_root, &local_disk_salt_32b)` held only in `Zeroizing` RAM (on remote Nodes `local_disk_salt_32b` is ephemeral per daemon run; on operator workstations `local_disk_salt_32b` lives inside `KeyEnvelope` in the native credential store so encrypted warm caches survive restarts without placing keys on the filesystem):
>    - **Local chunk LRU cache (`cache/`):** Stores cached chunks AEAD-sealed on NVMe and decrypts into memory during `NFSPROC3_READ`.
>    - **Local `redb` database:** Seals all table value blobs (inodes, directory maps, inline `<= 4 KiB` file contents, cached `PackletHeader` directories, `createverf3` tokens, and offline ref/op journals) under `k_local` before `redb` transaction commit.
>    - **Local workspace upper store (`upper/`):** Persists dirty Slice 3 workspace writes and in-place Slice 4 scratch files as `LOCAL_EXTENT_BYTES` (`65_536`-byte) AEAD-sealed extent blocks rather than plaintext host files. Stopping `kleya-spaced` or rebooting a remote Node leaves all local cache, metadata, and upper blocks cryptographically unreadable on disk.
>
> ---
>
> ## S3 prefix layout
>
> ```text
> s3://<bucket>/<prefix>/
> ├── manifest.sealed                           # SealedEnvelope<SpaceManifest> (If-None-Match "*")
> ├── roots/
> │   ├── union_cas.sealed                      # SealedEnvelope<SliceRoot> (If-Match ETag)
> │   └── coord.sealed                          # SealedEnvelope<SliceRoot> (If-Match ETag)
> ├── peers/<endpoint_mac>.sealed               # SealedEnvelope<PeerPresence>
> ├── leases/ws-<ws_mac>.sealed                 # SealedEnvelope<WorkspaceLease> (If-Match ETag)
> ├── refs/
> │   ├── op_heads/<op_mac>.sealed              # SealedEnvelope<OpHeadRecord> active jj head marker
> │   ├── git_lock.sealed                       # SealedEnvelope<GitRefLock> (If-None-Match "*")
> │   └── git_refs.snap                         # Encrypted snapshot of repo/.git/refs + packed-refs
> ├── grants/current.sealed                     # Optional expiring SealedCredentials packet
> ├── commits/
> │   ├── certs/<cert_mac>.sealed               # SealedEnvelope<CommitSigningCert>
> │   └── sigs/<payload_mac>.sealed             # SealedEnvelope<CommitAttestation>
> ├── quarantine/<quarantine_mac>.sealed        # SealedEnvelope<QuarantineRecord>
> ├── snapshots/<blake3>.snap                   # Immutable encrypted Merkle trees
> └── packlets/<blake3>.spack                   # Immutable encrypted 4–16 MiB chunk bundles
> ```
>
> ---
>
> ## Hydration and locality prefetch flow
>
> ```text
> NFSPROC3_READ(inode, offset, count)
>   ├─▶ Lease-holder local upper extent exists? ──yes──▶ pread() + AEAD-open local 64 KiB extent (0 ms WAN)
>   └─▶ Map [offset, offset+count) to ChunkRef slice
>         ├─▶ Hit in local encrypted NVMe LRU cache? ──yes──▶ AEAD-open + return verified bytes
>         └─▶ Miss:
>               1. Query connected peers via kleyad-bridged kleya/space/1 stream (64 MiB window)
>               2. If no direct peer path (or peer only reachable via throttled public relay
>                  while S3 is reachable), issue S3 HTTP Range GET directly from kleya-spaced
>               3. Decrypt frame, verify blake3(plaintext) == expected digest, seal into local LRU
>               4. On first cold read in a directory, queue background batch prefetch of
>                  sibling SingleChunk files (<= 64 KiB, max 32 files / 1 MiB per trigger)
> ```
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - S3 `Range` requests return HTTP `206 Partial Content` with deterministic byte offsets across AWS S3, Cloudflare R2, Tigris, and MinIO.
>
> **Decisions**
>
> - *Direct S3 access from `kleya-spaced`.* **Let `kleya-spaced` talk directly to S3 without proxying object bytes through `kleyad`.** Keeps `aws-sdk-s3` out of `kleyad` and `kleya` while letting cold reads continue transparently even if `kleyad` restarts.
> - *Independent AEAD sealing per chunk frame inside `.spack`.* **Authenticate each chunk frame individually with `BLAKE3`-derived per-object subkeys and counter nonces rather than encrypting the 16 MiB packlet as one stream.** Enables random-access `Range` decryption of a single 64 KiB chunk without downloading the enclosing 16 MiB object while eliminating `HKDF-SHA256` and `HMAC-SHA256`.
> - *Encrypt local cache, `redb` values, and upper extents under `k_local`.* **Keep all `kleya-spaced` local persistence encrypted at rest using an in-memory key.** Protects workspace and cache data on stopped or unencrypted host volumes without FUSE or kernel drivers.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/04-mesh-and-credentials.md` (Add)

> # 04 — End-to-End Peer Tunnel over `kleyad`, Key Management and Attached Credentials
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`../../11-credentials-and-sso.md`](../../11-credentials-and-sso.md) and [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md).
>
> Hosts mounting the same Space form an `N:N` authenticated peer mesh on ALPN `kleya/space/1` transported by local `kleyad` while keeping Space encryption keys and end-to-end authentication strictly inside `kleya-spaced`. Operator-approved credentials and identities attach to the Space through encrypted, expiring in-memory grants rather than files inside the mount.
>
> ---
>
> ## Responsibilities
>
> 1. Store Space root hybrid signing (`ML-DSA-65` + `Ed25519`) and master encryption keys in operator-local credential stores unlocked exclusively by `kleya` CLI without cloud KMS dependencies.
> 2. Register `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` on `kleyad.sock` so multiple mounted Spaces coexist on one `kleyad` without leaking `SpaceId` in plaintext ALPN, and authenticate peer sessions end-to-end inside `kleya-spaced` using `SpaceGrant` (`HybridSignature`), `ML-KEM-768`, `kleyad`'s 32-byte QUIC `channel_binding`, and `k_wire_psk`.
> 3. Discover peers across geographies via encrypted `peers/<endpoint_mac>.sealed` records containing `relay_url` and direct address hints passed to `kleyad`'s `DialPeer` bus RPC.
> 4. Deliver verified, expiring credential presets (`github`, `agent`, `aws`, `gcp`, `azure`, `cloudflare`, `git`) and per-workspace VCS author and signing identities to agent processes in memory.
>
> ---
>
> ## Key management and `SpaceGrant` enrollment
>
> `kleya space init <name>` generates a hybrid `ML-DSA-65 + Ed25519` root signing keypair (`aws_lc_rs::signature::{PqdsaKeyPair, ML_DSA_65, ML_DSA_65_SIGNING}` persisted as its 32-byte FIPS 204 seed and reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`, plus `aws_lc_rs::signature::ED25519`; `SpaceId` is the 64-char hex `BLAKE3` digest of the canonical `HybridSigningPublicKey`) and a 32-byte Space Master Key using OS CSPRNG (`aws_lc_rs::rand::SystemRandom`), storing `KeyEnvelope` in the configured local store (`macos-keychain` service `dev.kleya.space.<name>` with account `master-key` or `key_selector`, `windows-credential-manager` target `Kleya/space/<name>/<selector>` defaulting `<selector>` to `master-key`, `op` item field `kleya-space-master-key`, or `~/.config/kleya/keys/<space_id>.key` at mode `0600` inside a `0700` directory).
>
> Neither `kleyad` nor any `kleya-spaced` daemon ever retains the root signing private keys or raw Master Key:
>
> - Each `kleya-spaced` instance generates an ephemeral daemon-scoped `HybridSigningPublicKey` pair and `ML-KEM-768` encapsulation keypair in `Zeroizing` RAM, and queries local `kleyad` (`BusRequest::HostInfo`) for the host's `IrohEndpointId`.
> - On the operator workstation, `kleya space mount` unlocks `KeyEnvelope` once in `kleya`, queries `SpaceIpcRequest::EnrollInfo` from local `kleya-spaced` over `caps/spaces/<space>.sock`, mints a root-signed `SpaceGrant` binding `(host_endpoint_id, member_public_key)`, encapsulates the derived domain subkeys under `mlkem768_encaps_key`, sends `SpaceIpcRequest::AttachGrant` over `caps/spaces/<space>.sock`, and zeroizes the root keys before exiting.
> - On a remote Node, `kleya space attach <space> --node <handle> --ws <ws>` (or `kleya launch --space <space> --ws <ws>`) ensures `kleya-spaced` is installed and enabled via `kleyad` (`kleya/core/1`), forwards `SpaceIpcRequest::EnrollInfo` inside `CoreFrame::CapabilityControl` over the paired `kleya/core/1` session to obtain `(IrohEndpointId, HybridSigningPublicKey, mlkem768_encaps_key)`, signs a bounded `SpaceGrant` (`expires_at` default 24 hours, scoped to `<ws>`), encapsulates `(k_obj_root, k_name, k_local_root, k_wire_psk, optional scoped_s3_credentials)` inside `sealed_subkeys_b64` under `aws_lc_rs::kem::ML_KEM_768`, and forwards `SpaceIpcRequest::AttachGrant` (carrying `SpaceConfig`, `SpaceGrant`, `mlkem768_ciphertext_b64`, and `sealed_subkeys_b64`) directly to remote `kleya-spaced` via `CoreFrame::CapabilityControl`. `kleyad` forwards the payload verbatim without decrypting Space keys or S3 credentials.
> - Remote `kleya-spaced` holds decrypted subkeys in `Zeroizing` memory. If `kleya-spaced` restarts or the Node reboots, the operator re-attaches or refreshes the grant; terminating a Node or letting `SpaceGrant.expires_at` pass revokes peer mesh admission automatically.
>
> ---
>
> ## Post-quantum inner peer tunnel (`kleya/space/1` over `kleyad`)
>
> `kleyad` opens dedicated per-peer QUIC connections on `kleya/space/1` and bridges each stream 1:1 over `kleyad-streams.sock`. Inside those streams, `kleya-spaced` runs an end-to-end post-quantum + symmetric tunnel so neither `kleyad` nor bare `Ed25519`/`X25519` outer transport is a single point of failure:
>
> 1. **Post-quantum mutual greeting.**
>    - Dialer sends `(revision, nonce_a, mlkem768_encaps_key_a, SpaceGrant_a)` on the first bridged bidirectional control stream.
>    - Listener verifies `SpaceGrant_a` (`ML-DSA-65` and `Ed25519` must both pass against `SpaceId`, `SpaceGrant_a.member` matches `peer` from `kleyad`'s `SessionOpened`, and `now < SpaceGrant_a.expires_at`), encapsulates `(mlkem768_ct_b, ss_pq) = ML_KEM_768.encapsulate(mlkem768_encaps_key_a)`, and replies `(revision, nonce_b, mlkem768_ct_b, SpaceGrant_b)`, which the dialer verifies under the same rules.
>    - Both sides combine `channel_binding` (the 32-byte QUIC TLS 1.3 `EXPORTER-kleya-cap-v1` value delivered by `kleyad` in `SessionOpened`) into `transcript = blake3::hash(len_prefixed(b"kleya/space/1", space_id, revision_a, revision_b, nonce_a, nonce_b, mlkem768_encaps_key_a, mlkem768_ct_b, SpaceGrant_a, SpaceGrant_b, channel_binding))`, and expand 128 bytes from `BLAKE3-XOF`: `blake3::Hasher::new_keyed(&k_wire_psk).update(&ss_pq).update(transcript.as_bytes()).finalize_xof()` -> `(k_a2b_aead, k_b2a_aead, k_confirm_a, k_confirm_b)`.
>    - Both sides exchange and verify `blake3::keyed_hash(&k_confirm_*, transcript.as_bytes())` plus a domain-separated `HybridSignature` by each peer's `member_public_key` over `transcript` before admitting any Space frame. Confidentiality holds if any one of `ML-KEM-768`, `X25519`, or `k_wire_psk` holds; `kleyad` sees only AEAD ciphertext on `kleyad-streams.sock`.
> 2. **Encrypted control frames (`ControlFrame` in [`canonical-types.schema.json`](canonical-types.schema.json), max 64 KiB length-prefixed CBOR sealed under `k_a2b_aead` / `k_b2a_aead` with 12-byte counter nonces).**
>    - `AnnounceSnapshot { slice, workspace, epoch, seq, snapshot_b3, inline_small_tree }`
>    - `AnnounceOpHeads { added: Vec<String>, removed: Vec<String> }`
>    - `AnnounceCredentials { generation, expires, sealed_b3 }`
>    - `RevokeCredentials { generation }`
> 3. **Unidirectional role-tagged streams (claimed from `kleyad-streams.sock` and AEAD-framed under per-stream keys derived via `blake3::keyed_hash(&k_*_aead, &stream_id_le)` with sequential 12-byte big-endian frame counter nonces and a trailing authenticated zero-length EOF frame so truncated streams fail closed).**
>    - `0x01 FETCH_CHUNKS` / `0x02 CHUNK_DATA`: requester sends up to 1,024 `Blake3Digest` entries; responder streams length-framed zstd-compressed chunks.
>    - `0x03 FETCH_SNAPSHOT`: streams `.snap` bytes directly from the lease-holder before S3 packlet flush completes.
>
> ---
>
> ## Space-attached credentials and identities
>
> Space configuration declares public identity bindings (`SessionSources` from [`../../canonical-types.schema.json`](../../canonical-types.schema.json)) and an optional `AuthorIdentity` template (for example, `author_name = "Kleya ({workspace})"`, `author_email = "alice+{workspace}@example.com"`).
>
> - **Issuance.** `kleya space creds grant <space> --creds <presets>` runs Kleya's two-phase `describe` and interactive stderr confirmation flow inside `kleya` CLI, verifies returned identities and expiries, packs the combined `SessionPacket` (`<= 48 KiB`), seals it under `ChaCha20-Poly1305` as `SealedCredentials`, delivers it to local `kleya-spaced` for broadcast over `kleya/space/1`, and optionally writes `grants/current.sealed` to S3 when `--persist-s3` is confirmed.
> - **Zero filesystem exposure.** `kleya-spaced` never exposes credentials as files inside the NFS mount, preventing `jj` working-copy auto-snapshots and `git add` from capturing secrets.
> - **Consumption.** `kleya space exec --space <space> --ws <ws> -- <program> [args...]` connects to `caps/spaces/<space>.sock`, verifies `now < packet.expires` when a `SessionPacket` is active, injects allowed preset environment variables plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, `JJ_USER`, and `JJ_EMAIL`, wires `kleya space sign-commit` for `git` and `jj` when `commit_signing` is enabled, and registers a socket-backed `GIT_ASKPASS` / `credential.helper` so rotating `GH_TOKEN` on the operator machine updates running Nodes without restarting shells.
> - **Git push, fetch, and unattended commit signing.** Unattended remote Nodes push and fetch over HTTPS using an expiring `github` (`GH_TOKEN`) grant while signing `git` and `jj` commits locally through `kleya-spaced`'s memory-only per-(workspace, epoch) `mldsa65-ed25519` subkey (`CommitSigningCert` + `CommitAttestation`, see [`02-namespace-and-vcs.md`](02-namespace-and-vcs.md#unattended-commit-signing-git-and-jj)). Live `ssh-agent` forwarding remains an explicit opt-in override only while the operator peer stays connected.
> - **Revocation.** `kleya space creds revoke <space>` instructs `kleya-spaced` to delete `grants/current.sealed` from S3 and broadcast `RevokeCredentials` to all connected peers, which zeroize the in-memory packet immediately.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - S3 access from remote Nodes uses either temporary STS/R2 credentials supplied during `kleya space attach` or an instance role scoped strictly to `s3://<bucket>/<prefix>/*` (never a Space KMS decrypt role).
>
> **Decisions**
>
> - *End-to-end Space encryption above `kleyad`.* **Keep `ML-KEM-768` + `k_wire_psk` + `SpaceGrant` authentication inside `kleya-spaced` rather than delegating Space decryption to `kleyad`.** Preserves zero-knowledge isolation in `kleyad` so Core remains a thin transport router with zero Space key material.
> - *Out-of-mount credential delivery.* **Deliver Space grants only through `caps/spaces/<space>.sock` and `kleya space exec` process environments.** Jujutsu snapshots untracked files into commit storage automatically on every command, making in-tree secret files unsafe even temporarily.
> - *Per-(workspace, epoch) hybrid commit-signing subkeys.* **Mint memory-only `mldsa65-ed25519` workspace signing subkeys attested by `CommitSigningCert`, emit native OpenSSH `SSHSIG` signatures for `git` and `jj` alongside detached post-quantum `CommitAttestation` records, and zeroize keys on lease release or epoch fencing.** Keeps unattended cloud-agent commits cryptographically attributable without forwarding a persistent operator `ssh-agent`.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/05-loopback-nfs-and-recovery.md` (Add)

> # 05 — Loopback NFSv3 Server and Split-Brain Recovery
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> `space-nfs` exposes the mounted Space to the host kernel by binding a single TCP socket on `127.0.0.1:<ephemeral>` that multiplexes ONC-RPC `MOUNT` version 3 and `NFS` version 3 without contacting `rpcbind`, serving the slices and recovery rules from [`01-domain-model.md`](01-domain-model.md) and [`03-sparse-storage-and-s3.md`](03-sparse-storage-and-s3.md).
>
> ---
>
> ## Responsibilities
>
> 1. Serve `NFSv3` and `MOUNTv3` procedures deterministically over `127.0.0.1` with zero `unsafe` code.
> 2. Enforce slice write rules (`NFS3ERR_ROFS` on non-leased workspaces, published artifacts, and `repo/.git/kleya-space/allowed_signers`; `NFS3ERR_ACCES` on root `repo/` working files).
> 3. Keep local mounts operational across `kleyad` or `kleya-noded` restarts without returning `EIO` to local processes.
> 4. Bound cold-read stalls during network outages and reconcile offline edits, VCS commits, and true split-brain lease takeovers without silent data loss.
>
> ---
>
> ## NFSv3 correctness and mount parameters
>
> - **Mount invocation.**
>   - macOS (unprivileged): `mount_nfs -o vers=3,tcp,port=<P>,mountport=<P>,locallocks,nobrowse,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
>   - Linux (`sudo` / unit): `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
> - **Idempotent `CREATE3` `EXCLUSIVE`.** `space-nfs` persists the 8-byte `createverf3` verifier inside encrypted `redb` inode metadata so retried `open(O_CREAT | O_EXCL)` calls succeed idempotently for the same verifier and return `NFS3ERR_EXIST` for competing callers. Git and Jujutsu `.lock` files rely on this contract.
> - **Weak cache consistency (`wcc_data`).** Mutating RPCs (`WRITE3`, `CREATE3`, `REMOVE3`, `RENAME3`, `SETATTR3`) return exact pre-operation and post-operation monotonic `ctime` attributes so the host NFS client invalidates directory and page caches immediately on `rename()`.
> - **Local VFS locking (`locallocks` / `local_lock=all`).** On macOS `locallocks` (never `nolocks`, which causes `mount_nfs` to reject every `flock()` and `fcntl()` call with `ENOTSUP`) and on Linux `nolock,local_lock=all` execute kernel-local `flock()` and `fcntl()` locks inside the host VFS across processes sharing a single-writer workspace (`cargo`, `jj`, `sqlite`), while cross-host coordination uses S3 conditional writes.
> - **Resilience to `kleyad` restarts.** When `kleyad` restarts or upgrades, `kleya-spaced` keeps its `127.0.0.1` NFSv3 socket open, serves local writes and warm reads at 0 ms, routes cold chunk reads directly to S3 `Range GET`, and automatically reconnects and re-registers `kleya/space/1` on `kleyad.sock` with jittered backoff (200 ms to 2 s).
>
> ---
>
> ## Partition degradation and recovery matrix
>
> | Operation during outage | Behavior while cut off from S3 and peers | Behavior on recovery |
> |---|---|---|
> | Writes in own leased `ws/<ws>/` (`optimistic` default) | Succeed at 0 ms against encrypted local NVMe upper extents and `redb` journal | If S3 lease `epoch` is unchanged, flush `.spack` packlets then update `WorkspaceLease` via `If-Match`. If `epoch` advanced (HTTP `412`), fence local `ws/<ws>/` read-only, stop supervised `exec` child with exit code `75`, upload orphaned chunks, publish `QuarantineRecord` at `ws/.quarantine/<ws>@epoch-<old>/`, and adopt the winning epoch snapshot |
> | Writes in own leased `ws/<ws>/` (`strict` mode) | Continue up to `LEASE_STRICT_GRACE_SECONDS` (120 s), then return `NFS3ERR_ROFS` and signal supervised child with exit code `75` | Same epoch check as `optimistic` |
> | Cold chunk `READ3` miss | Retry peers and S3; return `NFS3ERR_JUKEBOX` up to `5 s`, then fail fast with `NFS3ERR_IO` at `15 s` while keeping warm/local files responsive | Next `open()` / `read()` hydrates normally |
> | `jj` commits / rebases in `ws/<ws>/` | Succeed locally; objects queue in encrypted Slice 1 outbox | Upload `.spack` objects first, then publish `refs/op_heads/<op_mac>.sealed`. `jj` 3-way merges concurrent heads on next command (`bookmark??` on colliding bookmark moves) |
> | `git commit` / branch move in `ws/<ws>/` | Loose objects write locally; ref delta `(ref, old_oid, new_oid)` appends to encrypted local ref journal | Upload objects, acquire `refs/git_lock.sealed`, CAS `ref`: fast-forward if current target equals `old_oid`, else write `refs/heads/space-diverged/<branch>-<node>` |
> | `artifacts/` publish | Stages locally in outbox | Upload chunks; commit canonical path if absent or identical `Blake3Digest`, else rename to `<name>.conflict-<node>` |
> | `shared/` `CREATE3 EXCLUSIVE` or cross-agent `RENAME3` | Fail closed with `NFS3ERR_IO` when S3 CAS is unreachable | Normal atomic S3-backed coordination resumes |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Both macOS and Linux NFSv3 clients honor `NFS3ERR_JUKEBOX` (`10008`) by backing off and retrying without marking the mount dead.
>
> **Decisions**
>
> - *Quarantine over silent discard.* **Preserve fenced split-brain edits under `ws/.quarantine/<ws>@epoch-<E>/`.** Protects uncommitted work when an operator triggers `--takeover` against a partitioned host that subsequently reconnects.
> - *Fail-closed `/shared/` exclusive claims.* **Reject cross-agent task claims while partitioned.** Prevents two isolated agents from claiming the same external side-effect task.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/06-ipc-and-daemon.md` (Add)

> # 06 — Local Spaces IPC, Daemon Lifecycle and CLI Dispatch
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** spaces
>
> **Read first:** [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../07-error-model.md`](../../07-error-model.md).
>
> `kleya-spaced` exposes no human CLI; every operator and agent action runs through `kleya space ...` and communicates with `kleya-spaced` over owner-only `0600` Unix sockets using versioned `SpaceIpcRequest` / `SpaceIpcResponse` frames (`ipc_version = 1`).
>
> ---
>
> ## `kleya space` command mapping
>
> ```text
> kleya space init <space> --bucket <s3-uri> [--endpoint-url <url>] [--region <r>] [--key-store macos-keychain|windows-credential-manager|op|file] [--key-selector <sel>] [--repo <path>] [--vcs jj|git|both]
> kleya space mount <space> <mountpoint> [--ws <ws>] [--lease-mode optimistic|strict] [--cache-max-gib <n>]
> kleya space unmount <space-or-mountpoint> [--force] [--offline]
> kleya space status [<space>] [--json]
> kleya space ws create <space> <ws> [--vcs jj|git|both] [--from <rev>]
> kleya space ws list <space> [--json]
> kleya space ws attach <space> <ws> [--takeover] [--lease-mode optimistic|strict]
> kleya space ws release <space> <ws>
> kleya space attach <space> --node <handle> --ws <ws> [--vcs jj|git|both] [--ttl <seconds>] [--takeover]
> kleya space scratch link <space> <ws> <relpath> [--unencrypted-host-scratch]
> kleya space artifact publish <space> <source-file> <artifact-relpath>
> kleya space creds grant <space> --creds <presets> [--persist-s3]
> kleya space creds revoke <space>
> kleya space verify-commit <space> <rev> [--json]
> kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals> [ssh-keygen-args...]
> kleya space exec --space <space> --ws <ws> -- <program> [arg...]
> kleya space gc <space> [--dry-run] [--yes]
> kleya space daemon [status | stop | restart] [<space>]
> ```
>
> `--bucket s3://<bucket>[/<prefix>]` populates `SpaceConfig.bucket` and `SpaceConfig.prefix`. `--key-store` also accepts shorthands `keychain` and `wincred`, normalizing them to `macos-keychain` and `windows-credential-manager`.
>
> ---
>
> ## Daemon lifecycle and unmounted worker mode
>
> - **Mounted per-Space daemon (`kleya-spaced`):** `kleya space mount` starts one per-Space `kleya-spaced` process (or `kleya-spaced@<space>.service` on Linux Nodes) owning `~/.config/kleya/spaces/<space>/lock`, the encrypted `redb` database, encrypted NVMe cache and upper store, `127.0.0.1` loopback NFSv3 listener, and `<run>/caps/spaces/<space>.sock` (`0600`), then registers `capability = "spaces"`, `instance = <space>`, `alpn = "kleya/space/1"`, `route_key = blake3::derive_key("kleya/space-route/1", space_id.as_bytes())`, and `auth_policy = "capability-e2e"` with local `kleyad`. Initial key and grant delivery completes via `SpaceIpcRequest::EnrollInfo` and `SpaceIpcRequest::AttachGrant` (either locally from `kleya space mount` or forwarded through `kleyad`'s `CoreFrame::CapabilityControl` from `kleya space attach --node`).
> - **Short-lived unmounted S3 worker mode:** When a Space is not currently mounted locally, `kleya space init`, `kleya space gc`, and `kleya space verify-commit` spawn `kleya-spaced` in one-shot stdio/socket worker mode (closing inherited descriptors above stderr) so `kleya` CLI never links `aws-sdk-s3` or `redb`.
> - **Clean unmount and stage-without-kill upgrades:** `kleya space unmount` flushes dirty snapshots and packlets to S3, releases active workspace leases (unless `--offline`), unmounts the OS mountpoint, removes `/var/tmp/kleya-space/<space>/`, deletes `peers/<endpoint_mac>.sealed`, unregisters from `kleyad`, zeroizes in-memory keys, and stops `kleya-spaced`. Upgrading `kleya-spaced` on disk never kills active mounts; `kleya space daemon restart <space>` performs an explicit flush-unmount-remount cycle when the operator chooses to adopt a newly staged binary.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `kleya-spaced` is installed beside `kleya` (or in `capabilities.bin_dir`) once `kleya cap enable spaces` has been run.
>
> **Decisions**
>
> - *Per-Space daemon isolation.* **Run one `kleya-spaced` process per mounted Space.** Isolates memory-only decrypted subkeys, `SealedCredentials` packets, and loopback NFSv3 ports so unmounting or revoking one Space never disturbs another.
> - *One-shot worker mode for unmounted S3 commands.* **Delegate `init`, `gc`, and unmounted `verify-commit` to `kleya-spaced`.** Keeps `aws-sdk-s3` and `redb` strictly out of the `kleya` CLI binary.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/spaces/specs/canonical-types.schema.json` (Add)

Create `.specs/spaces/specs/canonical-types.schema.json` containing the Draft 2020-12 definitions given in `Type changes` below, referencing root `canonical-types.schema.json` for `Blake3Digest`, `IrohEndpointId`, `IpcVersion`, `SessionSources`, `SessionGrant`, and `SessionPacket`.

---

## Type changes

Create `.specs/spaces/specs/canonical-types.schema.json` (after [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and [CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md) fold `Blake3Digest`, `IrohEndpointId`, `IpcVersion`, and `ExitCode` `75` into root [`canonical-types.schema.json`](../../canonical-types.schema.json)):

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://kleya.dev/schemas/spaces-canonical-types.schema.json",
  "title": "kleya-spaced canonical types",
  "description": "Authoritative configuration, S3 object, kleya/space/1 wire-frame, and local IPC definitions for kleya-spaced.",
  "$defs": {
    "SpaceName": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
      "maxLength": 63
    },
    "WorkspaceName": {
      "type": "string",
      "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$",
      "maxLength": 63,
      "not": {
        "enum": ["repo", "artifacts", "shared"]
      }
    },
    "SpaceId": {
      "type": "string",
      "description": "Lowercase hexadecimal encoding of the 32-byte BLAKE3 digest of the canonical root HybridSigningPublicKey.",
      "pattern": "^[0-9a-f]{64}$"
    },
    "HybridSigningPublicKey": {
      "type": "object",
      "additionalProperties": false,
      "required": ["alg", "mldsa65_pub_b64", "ed25519_pub_b64"],
      "properties": {
        "alg": { "const": "mldsa65-ed25519" },
        "mldsa65_pub_b64": { "type": "string", "minLength": 2604, "maxLength": 2604 },
        "ed25519_pub_b64": { "type": "string", "minLength": 44, "maxLength": 44 }
      }
    },
    "HybridSignature": {
      "type": "object",
      "additionalProperties": false,
      "required": ["alg", "mldsa65_sig_b64", "ed25519_sig_b64"],
      "properties": {
        "alg": { "const": "mldsa65-ed25519" },
        "mldsa65_sig_b64": { "type": "string", "minLength": 4412, "maxLength": 4412 },
        "ed25519_sig_b64": { "type": "string", "minLength": 88, "maxLength": 88 }
      }
    },
    "SliceKind": {
      "type": "string",
      "enum": ["union-cas", "coord", "leased-workspace", "local-scratch"]
    },
    "LeaseMode": {
      "type": "string",
      "enum": ["optimistic", "strict"]
    },
    "VcsMode": {
      "type": "string",
      "enum": ["jj", "git", "both"]
    },
    "AuthorIdentity": {
      "type": "object",
      "additionalProperties": false,
      "required": ["author_name", "author_email"],
      "properties": {
        "author_name": {
          "type": "string",
          "minLength": 1,
          "maxLength": 256,
          "not": { "pattern": "[\\u0000-\\u001f\\u007f]" }
        },
        "author_email": {
          "type": "string",
          "minLength": 3,
          "maxLength": 256,
          "not": { "pattern": "[\\u0000-\\u001f\\u007f\\s]" }
        }
      }
    },
    "SpaceConfig": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_name", "space_id", "bucket", "prefix", "key_store"],
      "properties": {
        "space_name": { "$ref": "#/$defs/SpaceName" },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "bucket": { "type": "string", "minLength": 1 },
        "prefix": { "type": "string" },
        "endpoint_url": { "type": ["string", "null"], "format": "uri" },
        "region": { "type": ["string", "null"], "minLength": 1 },
        "key_store": {
          "enum": ["macos-keychain", "windows-credential-manager", "op", "file"]
        },
        "key_selector": { "type": ["string", "null"], "minLength": 1 },
        "cache_max_gib": { "type": "integer", "minimum": 1, "maximum": 16384, "default": 20 },
        "commit_signing": { "type": "boolean", "default": true },
        "credential_sources": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionSources"
        },
        "author_template": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/AuthorIdentity" }]
        }
      },
      "if": {
        "required": ["key_store"],
        "properties": { "key_store": { "const": "op" } }
      },
      "then": {
        "required": ["key_selector"],
        "properties": {
          "key_selector": { "type": "string", "minLength": 1 }
        }
      }
    },
    "KeyEnvelope": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "mldsa65_seed_b64", "ed25519_seed_b64", "master_aead_key_b64"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "mldsa65_seed_b64": {
          "type": "string",
          "description": "Base64 encoding of the 32-byte FIPS 204 ML-DSA-65 seed reconstructed via PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed).",
          "minLength": 44,
          "maxLength": 44
        },
        "ed25519_seed_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
        "master_aead_key_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
        "local_disk_salt_b64": { "type": ["string", "null"], "minLength": 44, "maxLength": 44 }
      }
    },
    "SealedEnvelope": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "salt_b64", "nonce_b64", "ciphertext_b64"],
      "properties": {
        "version": { "const": 1 },
        "salt_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
        "nonce_b64": { "type": "string", "minLength": 16, "maxLength": 16 },
        "ciphertext_b64": { "type": "string", "minLength": 1 }
      }
    },
    "SpaceManifest": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "space_name", "root_public_key", "vcs", "created_at", "key_check_b64", "default_ignore", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "space_name": { "$ref": "#/$defs/SpaceName" },
        "root_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "vcs": { "$ref": "#/$defs/VcsMode" },
        "created_at": { "type": "integer", "minimum": 0 },
        "key_check_b64": { "type": "string", "minLength": 1 },
        "default_ignore": {
          "type": "array",
          "items": { "type": "string", "minLength": 1 }
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "SpaceGrant": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "member", "member_public_key", "role", "workspaces", "issued_at", "expires_at", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "member": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "member_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "role": { "enum": ["writer", "reader"] },
        "workspaces": {
          "type": "array",
          "items": { "$ref": "#/$defs/WorkspaceName" }
        },
        "issued_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "PeerPresence": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "endpoint_id", "member_public_key", "leased_workspaces", "updated_at", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "endpoint_id": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "member_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "relay_url": { "type": ["string", "null"], "format": "uri" },
        "direct_addrs": {
          "type": "array",
          "items": { "type": "string", "minLength": 1 }
        },
        "leased_workspaces": {
          "type": "array",
          "items": { "$ref": "#/$defs/WorkspaceName" }
        },
        "updated_at": { "type": "integer", "minimum": 0 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "WorkspaceLease": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "workspace", "holder", "holder_public_key", "epoch", "mode", "vcs", "root_snapshot", "updated_at", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "holder": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
          ]
        },
        "holder_public_key": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/HybridSigningPublicKey" }]
        },
        "epoch": { "type": "integer", "minimum": 1 },
        "mode": { "$ref": "#/$defs/LeaseMode" },
        "vcs": { "$ref": "#/$defs/VcsMode" },
        "root_snapshot": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "updated_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      },
      "if": {
        "required": ["holder"],
        "properties": { "holder": { "type": "null" } }
      },
      "then": { "properties": { "holder_public_key": { "type": "null" } } },
      "else": { "properties": { "holder_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" } } }
    },
    "SliceRoot": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "slice", "seq", "root_snapshot", "updated_at", "author_endpoint", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "slice": {
          "type": "string",
          "enum": ["union-cas", "coord"]
        },
        "seq": { "type": "integer", "minimum": 1 },
        "root_snapshot": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "updated_at": { "type": "integer", "minimum": 0 },
        "author_endpoint": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "OpHeadRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "op_id", "workspace", "created_at", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "op_id": {
          "type": "string",
          "pattern": "^[0-9a-f]{64,128}$"
        },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "created_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "ChunkRef": {
      "type": "object",
      "additionalProperties": false,
      "required": ["offset", "len", "blake3"],
      "properties": {
        "offset": { "type": "integer", "minimum": 0 },
        "len": { "type": "integer", "minimum": 1, "maximum": 262144 },
        "blake3": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        }
      }
    },
    "InodeEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["name", "mode", "size", "mtime_ns", "payload"],
      "properties": {
        "name": { "type": "string", "minLength": 1, "not": { "pattern": "[/\\u0000]" } },
        "mode": { "type": "integer", "minimum": 0 },
        "size": { "type": "integer", "minimum": 0 },
        "mtime_ns": { "type": "integer", "minimum": 0 },
        "payload": {
          "oneOf": [
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "data_b64"],
              "properties": {
                "kind": { "const": "inline" },
                "data_b64": { "type": "string", "maxLength": 5464 }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "blake3"],
              "properties": {
                "kind": { "const": "single-chunk" },
                "blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "manifest_blake3"],
              "properties": {
                "kind": { "const": "chunked" },
                "manifest_blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "target"],
              "properties": {
                "kind": { "const": "symlink" },
                "target": { "type": "string", "minLength": 1 }
              }
            },
            {
              "type": "object",
              "additionalProperties": false,
              "required": ["kind", "children_blake3"],
              "properties": {
                "kind": { "const": "dir" },
                "children_blake3": {
                  "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
                }
              }
            }
          ]
        }
      }
    },
    "SnapshotHeader": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "slice", "epoch", "seq", "root_tree", "created_at", "author_endpoint", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "slice": {
          "type": "string",
          "enum": ["union-cas", "coord", "leased-workspace"]
        },
        "workspace": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }]
        },
        "epoch": { "type": "integer", "minimum": 0 },
        "seq": { "type": "integer", "minimum": 1 },
        "parent_snapshot": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "root_tree": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "created_at": { "type": "integer", "minimum": 0 },
        "author_endpoint": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      },
      "if": {
        "required": ["slice"],
        "properties": { "slice": { "const": "leased-workspace" } }
      },
      "then": {
        "required": ["workspace"],
        "properties": {
          "workspace": { "$ref": "#/$defs/WorkspaceName" },
          "epoch": { "type": "integer", "minimum": 1 }
        }
      },
      "else": {
        "properties": {
          "workspace": { "type": "null" },
          "epoch": { "const": 0 }
        }
      }
    },
    "PackletIndexEntry": {
      "type": "object",
      "additionalProperties": false,
      "required": ["chunk", "frame_offset", "frame_len", "uncompressed_len"],
      "properties": {
        "chunk": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "frame_offset": { "type": "integer", "minimum": 40 },
        "frame_len": { "type": "integer", "minimum": 17 },
        "uncompressed_len": { "type": "integer", "minimum": 1, "maximum": 262144 }
      }
    },
    "PackletHeader": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "packlet_blake3", "entries"],
      "properties": {
        "version": { "const": 1 },
        "packlet_blake3": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "entries": {
          "type": "array",
          "minItems": 1,
          "items": { "$ref": "#/$defs/PackletIndexEntry" }
        }
      }
    },
    "SealedCredentials": {
      "type": "object",
      "additionalProperties": false,
      "required": ["version", "space_id", "generation", "expires", "salt_b64", "nonce_b64", "ciphertext_b64", "signature"],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "generation": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket/properties/generation"
        },
        "expires": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionGrant/properties/expires"
        },
        "salt_b64": { "type": "string", "minLength": 44, "maxLength": 44 },
        "nonce_b64": { "type": "string", "minLength": 16, "maxLength": 16 },
        "ciphertext_b64": { "type": "string", "minLength": 1 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "CommitSigningCert": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "version",
        "cert_id",
        "space_id",
        "workspace",
        "epoch",
        "holder",
        "author",
        "commit_public_key",
        "issued_at",
        "expires_at",
        "signer_public_key",
        "signature"
      ],
      "properties": {
        "version": { "const": 1 },
        "cert_id": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "epoch": { "type": "integer", "minimum": 1 },
        "holder": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "author": { "$ref": "#/$defs/AuthorIdentity" },
        "commit_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "issued_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "CommitAttestation": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "version",
        "space_id",
        "workspace",
        "epoch",
        "cert_id",
        "vcs",
        "payload_blake3",
        "sshsig_blake3",
        "created_at",
        "signature"
      ],
      "properties": {
        "version": { "const": 1 },
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "epoch": { "type": "integer", "minimum": 1 },
        "cert_id": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "vcs": {
          "type": "string",
          "enum": ["jj", "git"]
        },
        "payload_blake3": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "sshsig_blake3": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "commit_id": {
          "anyOf": [
            { "type": "null" },
            { "type": "string", "pattern": "^[0-9a-f]{40,128}$" }
          ]
        },
        "created_at": { "type": "integer", "minimum": 0 },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "GitRefLock": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "holder", "workspace", "acquired_at", "expires_at", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "holder": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "acquired_at": { "type": "integer", "minimum": 0 },
        "expires_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "QuarantineRecord": {
      "type": "object",
      "additionalProperties": false,
      "required": ["space_id", "workspace", "fenced_epoch", "winning_epoch", "holder", "orphaned_snapshot", "created_at", "signer_public_key", "signature"],
      "properties": {
        "space_id": { "$ref": "#/$defs/SpaceId" },
        "workspace": { "$ref": "#/$defs/WorkspaceName" },
        "fenced_epoch": { "type": "integer", "minimum": 1 },
        "winning_epoch": { "type": "integer", "minimum": 2 },
        "holder": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId"
        },
        "orphaned_snapshot": {
          "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
        },
        "created_at": { "type": "integer", "minimum": 0 },
        "signer_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
        "grant": {
          "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/SpaceGrant" }]
        },
        "signature": { "$ref": "#/$defs/HybridSignature" }
      }
    },
    "ControlFrame": {
      "description": "Encrypted length-prefixed CBOR control message on protocol kleya/space/1.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "slice", "workspace", "epoch", "seq", "snapshot_b3"],
          "properties": {
            "kind": { "const": "announce-snapshot" },
            "slice": {
              "type": "string",
              "enum": ["union-cas", "coord", "leased-workspace"]
            },
            "workspace": {
              "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }]
            },
            "epoch": { "type": "integer", "minimum": 0 },
            "seq": { "type": "integer", "minimum": 1 },
            "snapshot_b3": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
            },
            "inline_small_tree": {
              "type": ["string", "null"],
              "description": "Optional base64-encoded sealed .snap payload when small enough to ride inline."
            }
          },
          "if": {
            "required": ["slice"],
            "properties": { "slice": { "const": "leased-workspace" } }
          },
          "then": {
            "properties": {
              "workspace": { "$ref": "#/$defs/WorkspaceName" },
              "epoch": { "type": "integer", "minimum": 1 }
            }
          },
          "else": {
            "properties": {
              "workspace": { "type": "null" },
              "epoch": { "const": 0 }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "added", "removed"],
          "properties": {
            "kind": { "const": "announce-op-heads" },
            "added": {
              "type": "array",
              "items": { "type": "string", "pattern": "^[0-9a-f]{64,128}$" }
            },
            "removed": {
              "type": "array",
              "items": { "type": "string", "pattern": "^[0-9a-f]{64,128}$" }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "generation", "expires", "sealed_b3"],
          "properties": {
            "kind": { "const": "announce-credentials" },
            "generation": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket/properties/generation"
            },
            "expires": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionGrant/properties/expires"
            },
            "sealed_b3": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest"
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "generation"],
          "properties": {
            "kind": { "const": "revoke-credentials" },
            "generation": {
              "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/SessionPacket/properties/generation"
            }
          }
        }
      ]
    },
    "SpaceIpcRequest": {
      "description": "Local 0600 Unix-socket control requests from kleya CLI (or forwarded via kleyad CoreFrame::CapabilityControl) to kleya-spaced.",
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "enroll-info" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["ipc_version", "kind", "config", "grant", "mlkem768_ciphertext_b64", "sealed_subkeys_b64"],
          "properties": {
            "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
            "kind": { "const": "attach-grant" },
            "config": { "$ref": "#/$defs/SpaceConfig" },
            "grant": { "$ref": "#/$defs/SpaceGrant" },
            "mlkem768_ciphertext_b64": { "type": "string", "minLength": 1452, "maxLength": 1452 },
            "sealed_subkeys_b64": { "type": "string", "minLength": 1 },
            "mountpoint": { "type": ["string", "null"], "minLength": 1 },
            "workspace": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/WorkspaceName" }] },
            "lease_mode": { "anyOf": [{ "type": "null" }, { "$ref": "#/$defs/LeaseMode" }] }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "status" } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "force", "offline"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "unmount" }, "force": { "type": "boolean" }, "offline": { "type": "boolean" } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "workspace", "mode"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "ws-attach" }, "workspace": { "$ref": "#/$defs/WorkspaceName" }, "mode": { "$ref": "#/$defs/LeaseMode" }, "takeover": { "type": "boolean", "default": false } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "workspace"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "ws-release" }, "workspace": { "$ref": "#/$defs/WorkspaceName" } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "workspace"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "exec-env" }, "workspace": { "$ref": "#/$defs/WorkspaceName" } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "workspace", "vcs", "payload_b64"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "sign-commit" }, "workspace": { "$ref": "#/$defs/WorkspaceName" }, "vcs": { "enum": ["jj", "git"] }, "payload_b64": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "rev"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "verify-commit" }, "rev": { "type": "string", "minLength": 1 } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind", "sealed", "persist_s3"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "install-creds" }, "sealed": { "$ref": "#/$defs/SealedCredentials" }, "persist_s3": { "type": "boolean" } } },
        { "type": "object", "additionalProperties": false, "required": ["ipc_version", "kind"], "properties": { "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }, "kind": { "const": "revoke-creds" } } }
      ]
    },
    "SpaceIpcResponse": {
      "description": "Local 0600 Unix-socket control responses from kleya-spaced to kleya CLI.",
      "oneOf": [
        { "type": "object", "additionalProperties": false, "required": ["kind"], "properties": { "kind": { "const": "ok" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "endpoint_id", "member_public_key", "mlkem768_encaps_key_b64"],
          "properties": {
            "kind": { "const": "enroll-info" },
            "endpoint_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "member_public_key": { "$ref": "#/$defs/HybridSigningPublicKey" },
            "mlkem768_encaps_key_b64": { "type": "string", "minLength": 1580, "maxLength": 1580 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "space_name", "space_id", "mounted", "leased_workspaces", "online_peers"],
          "properties": {
            "kind": { "const": "status" },
            "space_name": { "$ref": "#/$defs/SpaceName" },
            "space_id": { "$ref": "#/$defs/SpaceId" },
            "mounted": { "type": "boolean" },
            "mountpoint": { "type": ["string", "null"] },
            "leased_workspaces": { "type": "array", "items": { "$ref": "#/$defs/WorkspaceName" } },
            "online_peers": { "type": "integer", "minimum": 0 }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["kind", "sshsig_pem", "cert_id", "payload_blake3"], "properties": { "kind": { "const": "commit-signed" }, "sshsig_pem": { "type": "string", "minLength": 1 }, "cert_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }, "payload_blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" } } },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "verified", "cert_id", "author"],
          "properties": {
            "kind": { "const": "commit-verified" },
            "verified": { "type": "boolean" },
            "cert_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "author": { "$ref": "#/$defs/AuthorIdentity" }
          }
        },
        { "type": "object", "additionalProperties": false, "required": ["kind", "env"], "properties": { "kind": { "const": "exec-env" }, "env": { "type": "object", "additionalProperties": { "type": "string" } } } },
        { "type": "object", "additionalProperties": false, "required": ["kind", "code", "reason"], "properties": { "kind": { "const": "error" }, "code": { "enum": ["invalid", "fenced", "unauthorized", "not-found", "io"] }, "reason": { "type": "string", "minLength": 1 } } }
      ]
    }
  }
}
```

---

## Implementation notes

1. Share the session provider issuance logic (`kleya-auth-aws`, built-in adapters, and pluggable `kleya-auth-<name>` binaries) in `crates/kleya-core/src/sources.rs:1`, `crates/kleya-cli/src/session/providers.rs:68`, and `crates/kleya-cli/src/session/stores.rs:56` so `kleya space creds grant` reuses the exact two-phase `describe` / `issue` implementation while keeping `dev.kleya.session.*` and `dev.kleya.space.*` store keys disjoint.
2. Build `crates/space-core` first with `blake3` and `aws-lc-rs` (`ChaCha20-Poly1305`, `ML-KEM-768`, `ML-DSA-65 + Ed25519`, zero `ring`, zero `SHA-256`, zero network/cloud/OS-mount dependencies): Gear-table FastCDC chunker, BLAKE3 Merkle snapshots, two-tier `blake3::derive_key` + `blake3::keyed_hash` / `BLAKE3-XOF` key schedule, `.spack` independent-frame AEAD codec, Observed-Remove Set `op_heads` reconciler, `WorkspaceLease` epoch state machine, and deterministic multi-region partition fakes (`SimulatedGeoMesh` + `InMemoryObjectStore` supporting `If-Match` and `If-None-Match`).
3. Implement `crates/space-s3` against `aws-sdk-s3` (isolating `AWS4-HMAC-SHA256` strictly inside the HTTP transport adapter) and test conditional-write fencing (`412 Precondition Failed`), `git_lock.sealed` contention, `blake3::keyed_hash` key-path anonymization, and packlet `Range` hydration against local MinIO/Floci fixtures.
4. Implement `crates/space-nfs` speaking ONC-RPC record marking, `MOUNTv3`, and `NFSv3` over `127.0.0.1` backed by `k_local`-encrypted `64 KiB` local extents, verifying idempotent `CREATE3 EXCLUSIVE` (`createverf3`), `RENAME3` `wcc_data` cache invalidation, `NFS3ERR_JUKEBOX` cold-read delay, and real `jj workspace add` + `git worktree add` concurrent multi-daemon integration suites.
5. Implement `crates/space-daemon` (`kleya-spaced`) wiring `space-core`, `space-nfs`, `space-s3`, and `kleya-ipc` (`RegisterCapability` + `DialPeer` + `kleyad-streams.sock` claim tokens + `caps/spaces/<space>.sock` local IPC + one-shot unmounted S3 worker mode), keeping `iroh` completely out of `space-daemon`.
6. Add `space-daemon` (`kleya-spaced`) to `Cargo.toml` workspace members and `cargo-dist` release targets (`kleya-spaced-<target>.tar.xz` in `blake3.sum`).

---

## Merge plan

1. Merge after [Core (`kleyad`)](2026-12-21-core_daemon_and_capability_bus.md) and [CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md) (and [Nodes (`kleya-noded`)](2026-12-21-pluggable_nodes_service.md) for `--node` and encrypted root EBS integration) have landed, once `crates/space-{core,nfs,s3,daemon}` pass R3 + R1 checks.
2. Apply the `11-credentials-and-sso.md` block and bump its `**Date:**` header.
3. Create `.specs/spaces/README.md`, `.specs/spaces/specs/00-overview.md` through `06-ipc-and-daemon.md`, and `.specs/spaces/specs/canonical-types.schema.json` from the blocks above.
4. Flip this file's `**Status:**` to `Merged · **Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, update relative canonical links from `../` to `../../`, and move its `.specs/README.md` entry under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- S3-compatible providers chosen by operators support `If-Match` and `If-None-Match` conditional `PUT` requests (supported by AWS S3, Cloudflare R2, Tigris, and MinIO).
- Single-writer workspace leases match parallel coding-agent execution (`one agent harness per checkout`), while cross-agent collaboration flows through `repo/` (`jj` / `git`), `artifacts/`, and `shared/`.

**Decisions**

- *Pluggable headless `kleya-spaced` binary over `kleyad`.* **Run Spaces as an independent headless daemon binary (`kleya-spaced`) controlled through `kleya space ...` and sharing `kleyad`'s `iroh` endpoint over `AF_UNIX` `v1` IPC.** Keeps `aws-sdk-s3`, `redb`, and `space-nfs` out of `kleya` and `kleyad`, prevents `kleya-noded` or `kleyad` restarts from dropping live NFSv3 mounts, and removes duplicate `iroh` networking stacks.
- *Both `jj` workspaces and `git` worktrees from initial rollout.* **Support both VCS workflows from initial implementation.** Headless `repo/` hosting `.git/` and `.jj/repo/` lets teams mix `jj`-native agents with `git worktree`-bound tools against one backing object store.
- *Cloud-agnostic at-rest encryption and all-`BLAKE3` key schedule.* **Seal every S3 payload and control record, anonymize S3 object keys with `blake3::keyed_hash`, and encrypt `kleya-spaced`'s local NVMe chunk cache, `redb` values, and workspace upper extents with `ChaCha20-Poly1305` keys derived via `blake3::derive_key` and `BLAKE3-XOF` from local operator stores.** Eliminates `SHA-256`, `HKDF-SHA256`, `HMAC-SHA256`, `ring`, and cloud KMS dependencies while hiding workspace topology and cached plaintext on stopped or unencrypted host volumes.
- *Post-quantum hybrid signatures and end-to-end `ML-KEM-768` peer tunnel.* **Define `SpaceId` as `BLAKE3(root_pubkeys)`, require composite `mldsa65-ed25519` signatures via `aws-lc-rs`, and wrap `kleyad`-bridged `kleya/space/1` streams in an `ML-KEM-768` + `channel_binding` + `k_wire_psk` session.** Keeps Space keys out of `kleyad` and prevents harvest-now-decrypt-later or peer-spoofing attacks even if 256-bit elliptic curves fail.
- *Optimistic offline workspace writes with split-brain quarantine.* **Keep leased workspaces writable during transient disconnects by default, and quarantine orphaned trees to `ws/.quarantine/<ws>@epoch-<E>/` if an explicit `--takeover` occurred.** Preserves local developer and agent productivity across network blips without risking silent remote overwrites or lost edits.
- *Operator-attested per-workspace commit signing.* **Mint memory-only per-(workspace, epoch) `mldsa65-ed25519` commit-signing subkeys (`CommitSigningCert`), sign native OpenSSH `SSHSIG` commit signatures for `git` and `jj` over `caps/spaces/<space>.sock` alongside detached post-quantum `CommitAttestation` records keyed on `payload_blake3`, and zeroize keys on lease release or epoch fencing.** Enables cryptographically verified unattended agent commits when the operator's local `ssh-agent` is offline while binding signing authority strictly to an unfenced workspace lease epoch.

**Open questions**

- (None at this stage.)

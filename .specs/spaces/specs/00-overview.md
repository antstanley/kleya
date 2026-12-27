# Spaces (`kleya-spaced`) — Design Overview

**Status:** Draft · **Date:** 2026-12-27 · **Owner:** Ant Stanley · **Scope:** spaces

**Read first:** [`../../architecture-principles.md`](../../architecture-principles.md), [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md), and [`../../cli/specs/01-command-tree.md`](../../cli/specs/01-command-tree.md).

`kleya-spaced` is the pluggable headless daemon that mounts one logical, geo-distributed sparse project disk across an operator workstation and multiple Kleya Nodes. It serves a pure-Rust loopback NFSv3 mount readable only by the user who mounted it, transfers hot chunks peer-to-peer through local `kleyad` (`ALPN kleya/space/1`), and persists encrypted snapshots, chunk packlets, and lease records in an S3-compatible bucket with zero always-on servers. All human and agent commands enter through the unified `kleya space` CLI.

---

## Problem

Multi-agent workflows span an operator laptop and ephemeral compute Nodes across regions (for example, ARM build Nodes in `eu-west-1` and GPU Nodes in `us-east-1`). Single-host `git worktree` tools cannot cross machine boundaries, while generic distributed POSIX filesystems require permanent metadata clusters and stall version-control and build commands on cross-region `stat()` latency.

Agents also need controlled access to scoped credentials (`GH_TOKEN`, model API keys, cloud role sessions, and VCS author/signing identities) without writing secret files into a mounted working tree where `jj` auto-snapshotting or `git add` can commit them.

---

## Goals

1. Present one logical directory tree (`repo/`, `ws/`, `artifacts/`, `shared/`) across macOS and Linux hosts with sub-millisecond local metadata lookups.
2. Hydrate file contents sparsely at 64 KiB average FastCDC chunk granularity so multi-gigabyte Git packfiles and datasets transfer only read slices.
3. Support concurrent `jj` workspaces and `git` worktrees across geographies with 0 ms WAN write latency inside each machine's leased workspace.
4. Keep build churn and private files (`target/`, `node_modules/`, `.venv/`, `*.local`) strictly local to the active host.
5. Require no cloud infrastructure beyond one S3-compatible bucket supporting `If-Match`, `If-None-Match`, and byte-range `GET`.
6. Encrypt all remote S3 payloads, identifying S3 key tokens, local `redb` metadata values, local chunk caches, and local workspace upper extents at rest using `ChaCha20-Poly1305` and `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) backed by local operator stores, with zero internal `SHA-256` or cloud KMS dependencies. The one exception is a [local copy](08-local-copy.md#plaintext-on-the-disk), whose files are plaintext on the disk of its host.
7. Authenticate root manifests, grants, leases, and peer sessions with hybrid post-quantum `ML-DSA-65 + Ed25519` signatures and an end-to-end `ML-KEM-768` + `k_wire_psk` tunnel inside `kleya/space/1` streams bridged from `kleyad`, keeping Space encryption keys completely out of `kleyad` memory.
8. Attach expiring credentials, per-workspace VCS identities, and operator-attested per-workspace hybrid `mldsa65-ed25519` commit-signing subkeys without exposing secret files inside the mount.
9. Recover deterministically from network partitions, `kleyad` / `kleya-noded` restarts, and spot terminations via S3 epoch fencing, quarantine snapshots, and divergent-ref preservation.
10. Restrict each mount to the operating-system user running `kleya-spaced`, including on hosts shared with other users. A [local copy](08-local-copy.md) is open to root as well.
11. Let the holder of the root key end a member's access before its grant expires, and keep content written afterwards from that member.

## Non-goals

- Shipping a separate human CLI binary (all UX lives in `kleya space ...`).
- Embedding `iroh` or NAT traversal inside `kleya-spaced` (owned by `kleyad`).
- FUSE kernel bindings (`libfuse`, `macFUSE`) or macOS kernel extensions.
- Multi-writer concurrent POSIX edits to the same checked-out workspace directory from two machines simultaneously.
- Cloud-managed KMS, external relational databases, Redis, etcd, or 24/7 coordinator servers.
- Native Windows mounts (Linux under WSL remains compatible with the Windows Credential Manager bridge for operator key and grant lookup via `kleya`).
- Making the mount as fast as a local disk for tools that create tens of thousands of files. pnpm, uv and Cargo keep them [on the host](09-host-files.md), and other tools write them into the mount.
- Automatic background lease theft on transient heartbeat timeouts without explicit `--takeover` or provider-confirmed Node termination.

---

## System shape

```text
┌───────────────────────────────────────────────────────────────────────────┐
│                        kleya (CLI: `kleya space ...`)                     │
│  keyring unlock ─ SpaceGrant minting ─ consent ─ caps/spaces/<s.sock>     │
└──────────────────────────────────────┬────────────────────────────────────┘
                                       │ 0600 Unix socket (Space IPC v1)
                                       ▼
┌───────────────────────────────────────────────────────────────────────────┐
│                     space-daemon (`kleya-spaced`)                         │
│  local IPC server ─ bus client (kleyad.sock) ─ Space e2e crypto ─ leases  │
└──────────────┬───────────────────────┬──────────────────────────┬─────────┘
               │                       │                          │
               ▼                       ▼                          ▼
┌─────────────────────┐ ┌─────────────────────────┐ ┌───────────────────────┐
│      space-nfs      │ │       kleya-ipc         │ │       space-s3        │
│ MOUNTv3 + NFSv3 srv │ │ kleyad.sock +           │ │ S3-compatible store   │
│ for the owner only  │ │ kleyad-streams.sock     │ │ If-Match + Range GET  │
└──────────┬──────────┘ │ (ALPN kleya/space/1)    │ └───────────┬───────────┘
           │            └─────────────────────────┘             │
           └───────────────────────────┬────────────────────────┘
                                       ▼
                        ┌─────────────────────────────┐
                        │         space-core          │
                        │ model/   merkle/   slices/  │
                        │ leases/  packlet/  crypto/  │
                        │ ports/   limits/   fakes/   │
                        └─────────────────────────────┘
```

- **`space-core`** owns validated types, slice routing, FastCDC chunking, BLAKE3 Merkle trees, `.spack` codecs, `ChaCha20-Poly1305` envelope crypto, lease state machines, and deterministic multi-geo partition fakes. It imports only `kleya-core` (for `SessionSources`) and zero S3, `iroh`, or OS mount crates.
- **`space-nfs`** implements an asynchronous pure-Rust ONC-RPC, `MOUNTv3`, and `NFSv3` server on an owner-only local endpoint (`127.0.0.1` on Linux, a Unix socket on macOS) plus platform mount helpers (`mount_nfs` on macOS, `mount.nfs` on Linux).
- **`space-s3`** implements the `ObjectStore` port against any S3-compatible endpoint using conditional `PUT` (`If-Match` / `If-None-Match`) and HTTP `Range` reads.
- **`space-daemon` (`kleya-spaced`)** wires `space-core`, `space-nfs`, `space-s3`, and `kleya-ipc` into the headless per-Space daemon, keeping `iroh`, EC2 provisioning, and interactive CLI UX strictly outside the binary.

---

## Scope summary

| Area | Implementation | Notes |
|---|---|---|
| Platforms | `aarch64-apple-darwin`, `{x86_64,aarch64}-unknown-linux-gnu` | Same target matrix and glibc 2.34 floor as `kleya` |
| OS mount | Loopback `NFSv3` + `MOUNTv3` over `127.0.0.1` (Linux) or a Unix socket (macOS) | Owner-only access, zero FUSE, zero kexts, `unsafe_code = "forbid"` across workspace |
| Hosts without a mount | [Local copy](08-local-copy.md) of the repository and the leased workspaces (Linux) | On request only and for tests so far; plaintext on the disk, Git only, limited grants only |
| Cloud storage | Any S3-compatible bucket (`If-Match`, `If-None-Match`, `Range`) | AWS S3, Cloudflare R2, Tigris, MinIO; direct from `kleya-spaced` |
| Encryption & KDF | `aws-lc-rs` `ChaCha20-Poly1305` + `blake3` (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) | Zero internal `SHA-256`; covers S3 payloads/keys and local NVMe cache, `redb` values, and upper extents |
| Post-quantum auth & KEX | Hybrid `mldsa65-ed25519` signatures + `ML-KEM-768` + `k_wire_psk` inner tunnel | `SpaceId = BLAKE3(root_pubkeys)`; `kleyad` never sees Space keys or plaintext |
| Peer transport | Routed through local `kleyad` (`ALPN = b"kleya/space/1"`) | Dedicated QUIC connection per peer, 1:1 `UnixStream` claim-token bridge |
| VCS support | Jujutsu (`jj workspace`) and Git (`git worktree`) | Headless `repo/` store + leased `ws/<name>/` checkouts + hybrid `mldsa65-ed25519` unattended commit signing |
| Release | `cargo-dist` in `antstanley/kleya` (`space-daemon-<target>.tar.xz`) | Published alongside `kleya`, `kleyad`, `kleya-noded`, and first-party provider plugins under one `blake3.sum` |

---

## Assumptions and open questions

**Assumptions**

- Target Linux Nodes provide `mount.nfs` (`nfs-utils` on Amazon Linux 2023) and passwordless `sudo` for the development user, while macOS hosts provide `/sbin/mount_nfs`.
- The selected S3-compatible bucket enforces strong read-after-write consistency and atomic `If-Match` and `If-None-Match` conditional writes.
- Clocks across participating hosts stay within five minutes for checks made against the present: grant issue, mesh admission and credential expiry. Records in the object store do not depend on host clocks, because writer and reader both use the store's time. Lease order relies on integer epochs, not time.
- The object store is trusted to report the time at which it stored an object, and not to let a writer choose it. The provider can still withhold objects, return old ones or report false times. Encryption and signatures limit it to content that members once wrote.

**Decisions**

- *Headless `kleya-spaced` binary driven by `kleya space` CLI.* **Separate the Spaces daemon binary from the human/agent CLI and from Core networking (`kleyad`).** Prevents `kleya-noded` or `kleyad` restarts from dropping live NFSv3 mounts, keeps `space-nfs`/`redb`/`aws-sdk-s3` out of `kleya`, and lets laptops mount Spaces without installing `kleya-noded`.
- *Skip FUSE.* **Use a single pure-Rust loopback NFSv3 server on both macOS and Linux.** Eliminates `libfuse` C bindings, preserves `unsafe_code = "forbid"` workspace-wide, and avoids macOS Recovery Mode kernel-extension installation.
- *Zero cloud servers.* **Coordinate exclusively through S3 conditional writes and `kleyad`-bridged peer-to-peer streams.** Keeps idle infrastructure cost at zero beyond stored S3 bytes.
- *Copy where nothing can be mounted.* **Ordinary files on the local disk, kept in step by `kleya-spaced`.** It works in every container and keeps the encryption of the bucket. FUSE, or an NFSv4 server, would work on Lambda MicroVMs, but not on Fargate, and each is a second file server to write and maintain. S3 Files encrypts on the server's side only, so AWS could read the content, and it knows neither leases nor epochs. Moving commits alone would lose the edits between them, and intercepting the system calls of programs fails with static ones.

**Open questions**

- (None at this stage.)

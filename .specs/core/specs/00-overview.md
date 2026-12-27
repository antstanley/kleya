# Core (`kleyad`) — Design Overview

**Status:** Draft · **Date:** 2026-12-22 · **Owner:** Ant Stanley · **Scope:** core

**Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../development-guidelines.md`](../../development-guidelines.md).

`kleyad` is the minimal, headless, cloud-SDK-free Core daemon that owns networking, cryptographic host identity, post-quantum peer authentication, ALPN stream routing, and capability lifecycle supervision on every Kleya host — both operator workstations and remote compute Nodes.

---

## Problem

Multi-capability distributed tooling degrades rapidly when each capability embeds its own NAT traversal stack, peer identity, relay connection, and update daemon. Conversely, folding every capability or cloud SDK into one monolithic daemon couples unrelated failure domains: an interactive PTY bug or cloud SDK upgrade would disrupt live loopback NFSv3 mounts, and bare-metal or workstation hosts would carry cloud-specific KMS code.

---

## Goals

1. Own one durable `iroh` 1.7 `Endpoint` and one composite `Ed25519` + `ML-DSA-65` host identity per machine with zero cloud SDKs linked into `kleyad`.
2. Authenticate controller-to-Node bindings (`kleya/core/1`) with ephemeral `ML-KEM-768`, durable `ML-DSA-65` signatures, and two-tier `BLAKE3-XOF` key schedules, delegating optional cloud-native `--enrollment secret` decryption to a one-shot `enroll-provider/v1` stdio JSON-RPC helper (`kleya-enroll-<provider>`).
3. Isolate each capability (`kleya/node/1`, `kleya/space/1`, `kleya/cap/<name>/1`) onto its own QUIC connection over the shared `Endpoint` with zero cross-capability head-of-line blocking and opaque 32-byte `route_key` multi-instance multiplexing inside encrypted 1-RTT streams.
4. Expose a versioned, owner-only `0600` Unix-socket capability bus (`v1`) written in 100% safe Rust (`unsafe_code = "forbid"`) that relays streams at multi-gigabyte-per-second local socket speeds.
5. Support both `1:N` controller-paired links (`paired-controller-only`) and `N:N` peer-to-peer mesh dialing (`capability-e2e`) while keeping capability end-to-end secrets outside `kleyad` memory.
6. Manage capability binary installation, `blake3.sum` verification, independent systemd unit lifecycle, and `kleyad` updates pushed inside an authenticated `kleya/core/1` session, with atomic replacement and two-minute probation rollback.

## Non-goals

- Linking any cloud SDK (AWS, GCP, Azure, Hetzner) into `kleyad`.
- Running shells, PTYs, coding harnesses, or file copy (owned by [`nodes`](../../nodes/README.md)).
- Serving NFSv3 mounts, chunking files, or talking to S3 buckets (owned by [`spaces`](../../spaces/README.md)).
- Provisioning cloud compute instances or unlocking operator keychains (owned by [`cli`](../../cli/README.md) and `kleya-node-<provider>`).
- Shared-memory (`mmap` / `shm_open`) data planes or in-process `.so`/WASM plugin loading.

---

## System shape

```text
                    ┌──────────────────────────────────────┐
                    │           kleya-daemon (kleyad)      │
                    │  fd-close ─ config ─ bus ─ supervisor│
                    └───────┬──────────────────────┬───────┘
                            │                      │
                            ▼                      ▼
               ┌─────────────────────────┐  ┌──────────────────────────┐
               │        kleya-net        │  │        kleya-ipc         │
               │ iroh 1.7 Endpoint       │  │ 0600 UnixSocket v1 bus   │
               │ PQC handshake & trust   │  │ stream-claim token relay │
               │ held-dial DoS fairness  │  │ peer-UID verification    │
               └────────────┬────────────┘  └──────────────────────────┘
                            │ one-shot stdio JSON-RPC (enroll-provider/v1,
                            │ first-boot `--enrollment secret` only)
                            ▼
               ┌─────────────────────────┐
               │  kleya-enroll-<provider>│  (optional standalone helper,
               │  e.g. kleya-enroll-aws  │   zero SDKs inside kleyad)
               └─────────────────────────┘
```

---

## Scope summary

| Area | Implementation | Notes |
|---|---|---|
| Platforms | `{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin` | Identical cloud-SDK-free binary on operator laptops and remote Nodes |
| Transport | `iroh` 1.7 (`presets::N0`), 64 MiB stream / 136 MiB conn / 128 MiB send windows once authenticated; 64 KiB and one stream before | Single UDP binding shared across all registered ALPNs |
| Identity & KEX | `Ed25519` + `ML-DSA-65` + `ML-KEM-768` + `BLAKE3-XOF` (`aws-lc-rs`, `blake3`) | Zero `ring`, zero internal `SHA-256`, zero cloud SDKs |
| Local bus | `AF_UNIX` `SOCK_STREAM` (`0600`, `ipc_version = 1`), `unsafe_code = "forbid"` | `kleyad.sock` (control) + `kleyad-streams.sock` (1:1 stream bridge) |
| Workload enroll | Optional one-shot stdio JSON-RPC (`enroll-provider/v1`) | Invokes `/opt/kleya/bin/kleya-enroll-<provider>` once on first boot if `--enrollment secret` |
| Supervision | Independent systemd units on Linux, or `kleyad supervise` without systemd; on-demand background processes on macOS | `kleyad.service`, `kleya-noded.service`, `kleya-spaced@<space>.service` |

---

## Assumptions and open questions

**Assumptions**

- Operating system Unix domain sockets enforce directory `0700` and socket `0600` permissions and expose peer UID credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS).

**Decisions**

- *Core owns `iroh` and links zero cloud SDKs.* **Place `iroh` exclusively in `kleya-net` (`kleyad`) and move workload secret decryption to an out-of-process `enroll-provider/v1` helper.** Eliminates duplicate NAT hole-punches and keeps `kleyad` small, portable, and identical across every cloud and bare-metal host.
- *Unix domain sockets over shared memory.* **Use `AF_UNIX` `SOCK_STREAM` with per-stream claim tokens (`v1`).** Sustains 3–6 GB/s locally in 100% safe Rust (well above WAN QUIC rates), provides instant kernel EOF cleanup on capability crash, and avoids `unsafe` `mmap` ring recovery.

**Open questions**

- (None at this stage.)

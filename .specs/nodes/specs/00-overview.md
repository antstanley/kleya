# Nodes (`kleya-noded` and `node-provider/v1`) — Design Overview

**Status:** Draft · **Date:** 2026-12-30 · **Owner:** Ant Stanley · **Scope:** nodes

**Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../core/specs/03-capability-bus-ipc.md`](../../core/specs/03-capability-bus-ipc.md).

The Nodes capability spans two cleanly separated roles backed by shared `node-core` types:

1. **`kleya-noded`** — the remote compute-execution Tier 1 capability daemon running on compute Nodes (EC2 instances, Hetzner/GCP VMs, bare-metal Linux servers, containers, and enrolled macOS hosts). It applies `RemoteMachine` settings, runs `RemoteJob` documents, supervises coding harnesses over pipes or PTYs, launches external terminal sessions, and transfers regular files with BLAKE3 verification over streams bridged from local `kleyad` on ALPN `kleya/node/1`.
2. **`kleya-node-<provider>`** — out-of-process Tier 2 compute provider plugins (starting with `kleya-node-aws`) speaking line-delimited stdio JSON-RPC (`node-provider/v1`) to `kleya` on the operator workstation for `launch`, `list`, `describe`, `wait-running`, `terminate`, and optional controller-side secret enrollment sealing.

---

## Goals

1. Decouple `kleya-noded` completely from `iroh`, NAT traversal, and cloud provider SDKs by consuming `kleyad`'s `0600` Unix-socket capability bus (`v1`).
2. Isolate every cloud compute SDK (`aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`, future Hetzner/GCP/Docker SDKs) inside standalone `kleya-node-<provider>` stdio JSON-RPC plugins invisible to `kleyad`, `kleya-noded`, and `kleya-spaced`.
3. Preserve 100% of Kleya's execution guarantees: atomic `.config/` rollback, BLAKE3 payload checks, zstd level-1 pipe streaming, PTY raw-mode/resize handling, 4,096-entry op-ID replay protection, and resumable BLAKE3 file copy.
4. Support heterogeneous compute targets (`aws-ec2`, `aws-fargate`, `aws-microvm`, `bare-metal`, `macos`, `container`) via pluggable `NodeReadinessProbe` checks and provider-neutral `node-provider/v1` schemas.
5. Keep pure-client operator laptops free of remote-execution attack surface by never installing `kleya-noded` unless explicitly enabled.
6. Give every coding harness on every chosen Node the same skills and MCP servers from one definition (see [`06-library.md`](06-library.md)).
7. Run programs, coding agents above all, that go on without the controller and whose output can be read later (see [`07-tasks.md`](07-tasks.md)).

## Non-goals

- Owning an `iroh` endpoint, host keys, or peer enrollment transport (owned by `kleyad`).
- Supporting legacy SSH provisioning, launch templates, or OpenSSH keypair management.
- Providing OCI containers, namespaces, or privilege sandboxing beyond the configured development user's OS trust boundary.
- Managing distributed filesystems or S3 storage (owned by `kleya-spaced`).
- Installing coding harnesses or the runtimes of MCP servers, and managing other settings of a harness than its skills and MCP servers.
- Scheduling and priorities, automatic restarts of tasks, and keeping their output longer than the Node.

---

## System shape

```text
Operator Workstation                                    Remote Compute Node
────────────────────                                    ───────────────────
kleya CLI ── stdio JSON-RPC (node-provider/v1) ──▶      kleyad (0 cloud SDKs)
  │            kleya-node-aws (EC2/SSM/KMS)               │ 0600 AF_UNIX (IPC v1)
  │            kleya-node-hetzner / gcp / docker          ▼
  │                                                     node-daemon (kleya-noded)
  └── 0600 AF_UNIX ──▶ local kleyad ══ kleya/node/1 ══▶   bus_client ─ readiness
                                                          storage ─ process ─ copy
                                                          (links node-core, library-store, kleya-ipc)
```

---

## Assumptions and open questions

**Assumptions**

- The development account, installed software, and submitted jobs share one OS trust boundary on the Node.

**Decisions**

- *Separate pluggable `kleya-noded` binary.* **Isolate the ~4,000+ lines of process, PTY, staging, and file-copy logic in `kleya-noded` behind `kleyad`.** Prevents execution bugs or restarts from dropping `kleyad` or active `kleya-spaced` NFSv3 mounts and removes remote-exec handlers entirely from operator laptops.
- *Out-of-process stdio JSON-RPC compute provider plugins (`node-provider/v1`).* **Move `aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, and `aws-sdk-kms` out of `kleya-cli` into `kleya-node-aws`.** Keeps `kleya` thin, lets Spaces ignore compute providers completely, preserves `unsafe_code = "forbid"`, and lets first-party or third-party providers plug in without recompiling `kleya`.
- *`paired-controller-only` bus auth policy.* **Delegate peer authentication to `kleyad`, which admits a `kleya/node/1` session only from this host's own controller.** Eliminates duplicated cryptographic verification in `kleya-noded`. A Node that this host controls is not a controller and is refused.

**Open questions**

- (None at this stage.)

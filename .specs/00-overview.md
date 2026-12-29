# kleya — Design Overview

**Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** Repo-wide

`kleya` is a modular Rust workspace that provisions and operates post-quantum-authenticated compute Nodes (`kleya-noded` + pluggable `kleya-node-<provider>` plugins) and geo-distributed sparse workspace filesystems (`kleya-spaced`) over one shared, cloud-SDK-free Core networking daemon (`kleyad`) and one unified CLI (`kleya`).

This document is the entry point. Detail pages and per-component package specs are linked below.

---

## Problem

Operators who drive agentic coding sessions across disposable cloud boxes, bare-metal servers, and workstations need a reproducible way to provision compute Nodes, run interactive harnesses and jobs, and share sparse version-controlled workspaces without embedding monolithic cloud SDKs, duplicate `iroh` NAT hole-punches, or fragile SSH shell pipelines. `kleya` separates networking (`kleyad`), interactive CLI UX and auth (`kleya`), remote compute execution (`kleya-noded`), cloud compute provisioning (`kleya-node-<provider>`), workload enrollment (`kleya-enroll-<provider>`), and distributed Spaces (`kleya-spaced`) behind typed, testable contracts so:

- Fixed inputs produce repeatable bootstrap scripts and deterministic protocol framing.
- Every network, cloud-compute, and filesystem dependency stays isolated inside the exact binary that needs it.
- Failures map to typed errors and stable exit codes that operators (and agents) can script against.

---

## Goals

1. Own one durable `iroh` 1.7 `Endpoint` and post-quantum host identity per machine inside a minimal, cloud-SDK-free `kleyad` daemon.
2. Keep `kleya` CLI thin and provider-agnostic: zero `iroh`, zero cloud compute SDKs, and zero storage/NFS daemons linked into the CLI binary.
3. Isolate independent long-running capabilities (`kleya-noded` for Nodes execution, `kleya-spaced` for distributed Spaces) behind an owner-only `0600` Unix-socket capability bus (`v1`) written in 100% safe Rust.
4. Isolate cloud compute provisioning (`kleya-node-<provider>`), workload secret decryption (`kleya-enroll-<provider>`), and custom session auth (`kleya-auth-<provider>`) behind versioned stdio JSON-RPC plugin contracts.
5. Bound network polls, IPC framing, and bootstrap payloads with stable typed errors and documented exit codes.
6. Parse four configuration formats (TOML, YAML, JSON, JSONC) into validated configuration and observe cancellation across every wait.

## Non-goals

- Native Windows execution of the main CLI remains outside scope. The Linux CLI under WSL can use a separately packaged Windows Credential Manager helper.
- Multi-region orchestration in a single command — one region per invocation. `kleya node provider setup` can place the bucket for Spaces in a second region.
- Spot interruption recovery / automatic re-launch.
- Cost reporting.
- Legacy SSH provisioning, EC2 launch templates, local SSH keypair reconciliation, and OpenSSH daemon management (dropped as part of the Nodes clean break).
- WireGuard, general L3 VPN mesh routing, dynamic `.so`/WASM plugin loading, and shared-memory (`mmap`) IPC.
- Region or partition discovery. Region validation checks syntax only.

---

## System shape

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│  kleya (CLI — human & agent UX, auth/consent, cross-capability orchestrator) │
│  Links: kleya-core, kleya-ipc, kleya-auth-aws (SSO+STS), node-core,          │
│         space-core  |  Auth plugins: kleya-auth-<name> (describe / issue)    │
└──────────────┬─────────────────────────────────────────┬─────────────────────┘
               │ 0600 AF_UNIX (kleyad.sock, IPC v1)      │ stdio JSON-RPC (node-provider/v1)
               ▼                                         ▼
┌─────────────────────────────────────────┐   ┌────────────────────────────────┐
│  kleyad (Core daemon — pure net & auth) │   │ Nodes Compute Provider Plugins │
│  single iroh 1.7 Endpoint ─ PQC ─ ALPN  │   │ • kleya-node-aws (EC2/SSM/KMS) │
│  ZERO cloud SDKs (invokes one-shot      │   │ • kleya-node-hetzner / gcp / … │
│  kleya-enroll-<p> helper on first boot) │   └────────────────────────────────┘
└──────────┬──────────────────┬───────────┘
           │ ALPN kleya/node/1│ ALPN kleya/space/1 (UnixStream bridge)
           ▼                  ▼
┌────────────────────┐ ┌──────────────────────┐
│ kleya-noded        │ │ kleya-spaced         │
│ PTY/pipes, jobs,   │ │ NFSv3, FastCDC,      │
│ copy (0 cloud SDK) │ │ redb, S3 (0 compute) │
└────────────────────┘ └──────────────────────┘
```

- **`kleya`** owns all human and agent CLI commands, operator auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), interactive keyring unlock, session credential consent, and cross-capability orchestration. It links zero `iroh`, zero cloud compute SDKs (`ec2`, `ssm`, `iam`, `kms`), zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
- **`kleyad`** owns the single per-host `iroh` 1.7 `Endpoint`, durable `Ed25519` + `ML-DSA-65` host identity, post-quantum peer/controller authentication, ALPN stream routing over `0600` Unix sockets, and capability binary supervision. It links zero cloud SDKs (delegating cloud-specific first-boot secret decryption to a one-shot `enroll-provider/v1` helper such as `kleya-enroll-aws`), zero NFS/S3 crates, and zero PTY/job execution code.
- **`kleya-noded`** and **`kleya-spaced`** are independently installed, enabled, and supervised Tier 1 capability daemons connecting to `kleyad` over the `v1` Unix-socket bus.
- **`kleya-node-<provider>`** (starting with `kleya-node-aws`) are short-lived Tier 2 stdio JSON-RPC compute provider plugins owned by the Nodes contract; Spaces never imports or knows about compute providers.

---

## Detail pages

| Page | Topic |
|---|---|
| [01-domain-model.md](01-domain-model.md) | Newtypes, regexes, entity tables, and pointers to component domain models |
| [02-cli-surface.md](02-cli-surface.md) | Commands, flags, environment variables, output conventions, exit codes |
| [03-configuration.md](03-configuration.md) | Multi-format loader, precedence, canonical schema, validation, round-trip |
| [04-provider-port.md](04-provider-port.md) | *(Deprecated)* Superseded by [`nodes/specs/05-compute-provider-plugins.md`](nodes/specs/05-compute-provider-plugins.md) |
| [05-bootstrap-rendering.md](05-bootstrap-rendering.md) | Node bootstrap rendering, ghostty terminfo, size budgets, override semantics |
| [06-launch-and-connect.md](06-launch-and-connect.md) | Node launch orchestration, `kleya/core/1` enrollment, `kleya/node/1` connect, cancellation |
| [07-error-model.md](07-error-model.md) | `Error` enum, exit-code mapping, plugin/adapter boundary |
| [08-testing.md](08-testing.md) | Fakes, fixtures, capability-bus tests, Floci, snapshots and CI |
| [Design guidelines](design-guidelines.md) | Terminal behavior and acceptance |
| [architecture-principles.md](architecture-principles.md) | Crate layout, hexagonal layering, dependency graph, runtime/process model |
| [development-guidelines.md](development-guidelines.md) | Tiger-style rules, named limits, hooks, CI, release |
| [11-credentials-and-sso.md](11-credentials-and-sso.md) | Session auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), native store namespaces, and provider isolation |
| [12-remote-service.md](12-remote-service.md) | *(Deprecated)* Superseded by [`core/README.md`](core/README.md) and [`nodes/README.md`](nodes/README.md) |
| [canonical-types.schema.json](canonical-types.schema.json) | JSON Schema for shared domain primitives, config, session grants, and error variants |
| [`core/README.md`](core/README.md) | Per-package specification for `kleyad` (`kleya-ipc`, `kleya-net`, `kleya-daemon`, `kleya-enroll-aws`) |
| [`cli/README.md`](cli/README.md) | Per-package specification for `kleya` (`kleya-cli`, `kleya-auth-aws`) |
| [`nodes/README.md`](nodes/README.md) | Per-package specification for `kleya-noded` (`node-core`, `library-store`, `node-daemon`) and `kleya-node-aws` |
| [`spaces/README.md`](spaces/README.md) | Per-package specification for `kleya-spaced` (`space-core`, `space-nfs`, `space-s3`, `space-daemon`) |

---

## Scope summary

| Area | Implementation | Notes |
|---|---|---|
| Cloud provider | Out-of-process `node-provider/v1` stdio JSON-RPC plugins (`kleya-node-aws` first) | AWS EC2/SSM/IAM/KMS isolated inside `kleya-node-aws`; bare-metal/macOS/container Nodes need zero compute plugin |
| Platforms | Unix binaries on Linux (x86_64 and aarch64) and macOS (aarch64) | Windows support is confined to the native credential helper invoked through WSL interoperability |
| Configuration | TOML / YAML / JSON / JSONC | Provider-neutral `Config` (`default_provider`, `default_library`, `capabilities`, `credentials`, opaque `providers`) validated identically across formats |
| Bootstrap | Embedded AL2023 Node script + `kleya-bootstrap-assets` rendered inside `kleya-node-aws` | Installs `/opt/kleya/bin/{kleyad,kleya-noded,kleya}`, optional `kleya-enroll-aws`, optional `kleya-spaced` + `nfs-utils`, Ghostty terminfo, masks OpenSSH |
| Key storage | Durable `Ed25519` + `ML-DSA-65` host keys in `kleyad`; Spaces `KeyEnvelope` in operator native stores | Legacy SSH keypair storage (`FsKeyStore`) and attachment removed |
| Concurrency | `tokio` runtimes per daemon (`current_thread` in `kleya`/`kleyad`, multi-thread in `kleya-spaced`) | SIGINT propagates via `CancellationToken` → `Error::Cancelled` / `NodeWaitCancelled` (exit 130) |
| Capabilities | `kleya-noded` (`kleya/node/1`) and `kleya-spaced` (`kleya/space/1`) over `kleyad` `AF_UNIX` bus (`v1`) | Independent failure domains; restarting `kleyad` or `kleya-noded` leaves active Space NFSv3 mounts alive |
| Telemetry | `tracing` + `tracing-subscriber` | Default text; `--log-format json` switches layers |
| Release | `cargo-dist`, tag-triggered | Packages `kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, and `kleya-enroll-aws` across `{x86_64,aarch64}-unknown-linux-gnu` and `aarch64-apple-darwin` under one `blake3.sum` manifest (Linux glibc 2.34 floor) |

---

## Assumptions and open questions

**Assumptions**

- Operators provisioning cloud Nodes have working provider credentials reachable through the selected `kleya-node-<provider>` plugin's SDK chain (for AWS: env vars, profile, SSO cached token, native `aws login` sessions, `credential_process`, web-identity OIDC, or IMDS). Authentication itself happens outside Kleya; see [11-credentials-and-sso.md](11-credentials-and-sso.md).
- The user's Ghostty client recognises `xterm-ghostty` locally; Node bootstrap installs the terminfo server-side.
- Docker is available for running Floci in CI when the AWS-shaped emulator tier is enabled.
- The operator's local clock is approximately correct (AWS SDK request signing and grant expiry checks depend on it).

**Decisions**

- *Layered component specs.* **Cross-cutting architecture, coding, terminal, credential, and shared-type contracts live at `.specs/`, while per-component specifications live under `.specs/{core,cli,nodes,spaces}/specs/`.** Keeping global rules at the root avoids duplicating policy across `kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, and provider plugins while giving each component its own bounded spec set and schema sidecar.
- *No x86_64 macOS release.* **Releases are not built for `x86_64-apple-darwin`.** `kleya update` on a source build for it refuses with the list of released targets.
- *Provider-neutral core.* **`kleya-core` never depends on `aws-sdk-*` or `iroh`.** Compute provider SDKs live in standalone `node-provider/v1` plugin binaries; see [architecture-principles.md](architecture-principles.md).

**Open questions**

- (None at this stage.)

# Change: Extract minimal Core daemon (`kleyad`) owning `iroh` networking and the Unix-socket capability bus

**Status:** Merged · **Merged:** 2026-12-21 · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Target:** Repo-wide

Extract networking, durable post-quantum host identity, peer authentication, ALPN stream routing, and capability binary supervision out of `kleya-cli` into a minimal, headless, cloud-SDK-free Core daemon binary (`kleyad`). A single `kleyad` process per host (on operator laptops and remote Nodes alike) owns one `iroh` 1.7 `Endpoint` and exposes an owner-only `0600` Unix-socket capability bus (`v1`) so pluggable capability binaries (`kleya-noded`, `kleya-spaced`, and future `kleya-<cap>d` daemons) share one NAT hole-punch, one host identity, and one update/probation pipeline while running in isolated failure and upgrade domains. Cloud-specific workload secret decryption (`--enrollment secret`) delegates to a one-shot stdio JSON-RPC helper (`enroll-provider/v1`, such as `kleya-enroll-aws`) so `kleyad` links zero cloud SDKs.

---

## Motivation

Today `kleya-cli` bundles operator CLI commands, AWS EC2/SSM provisioning, legacy SSH template management, the local `iroh` connection broker (`kleya daemon`), and the remote Linux box execution daemon (`kleya service`) inside one executable. Adding a second distributed capability such as Spaces and supporting heterogeneous compute providers without separating networking from domain execution and cloud SDKs forces either a monolithic binary with shared blast radius or duplicate `iroh` endpoints, duplicate NAT hole-punches, duplicate relay links, and duplicate keypairs on every machine.

Separating a tiny, cloud-agnostic Core daemon (`kleyad`) that owns only `iroh` networking, post-quantum identity, peer routing, and capability supervision establishes a modular pluggable architecture built from one Cargo workspace: long-running capabilities (`kleya-noded`, `kleya-spaced`) connect to `kleyad` over `0600` Unix sockets (`v1`, `unsafe_code = "forbid"`), while short-lived cloud/provider helpers (`kleya-node-<provider>`, `kleya-enroll-<provider>`, `kleya-auth-<provider>`) run out-of-process over versioned stdio JSON-RPC.

This change spec is the foundation of the four-part modular refactor alongside [Unified CLI (`kleya`)](2026-12-21-unified_cli_and_capabilities.md), [Pluggable Nodes service (`kleya-noded`)](2026-12-21-pluggable_nodes_service.md), and [Spaces (`kleya-spaced`)](2026-12-17-kleya_space.md).

---

## Affected spec pages

| Canonical page | Nature of change |
|---|---|
| [`README.md`](../../README.md) | Update workspace crate/binary summary and add a `Component packages` table linking to `core/`, `cli/`, `nodes/`, and `spaces/` |
| [`00-overview.md`](../../00-overview.md) | Update `Goals`, `Non-goals`, `System shape`, `Scope summary`, and `Assumptions and open questions` for the modular zero-SDK Core + pluggable capability/provider architecture and removal of legacy SSH |
| [`architecture-principles.md`](../../architecture-principles.md) | Update `Architecture Principles`, `Workspace layout`, `Dependency graph`, `Hexagonal layering`, `Runtime model`, `Module-level conventions in kleya-core`, `Module-level conventions in kleya-aws`, `Module-level conventions in kleya-cli`, and `Assumptions and open questions` |
| [`development-guidelines.md`](../../development-guidelines.md) | Update opening crate-scope sentence in `Development guidelines` from four crates to all workspace crates |
| [`canonical-types.schema.json`](../../canonical-types.schema.json) | Add shared `Blake3Digest`, `IrohEndpointId`, `CapabilityName`, `PluginName`, `AlpnName`, and `IpcVersion` definitions under `$defs` |
| Adds `.specs/core/README.md` | Package spec index with `Read first` pointer to global `.specs/` guidelines |
| Adds `.specs/core/specs/00-overview.md` | Problem, goals, non-goals, zero-cloud-SDK crate shape, and scope summary for `kleyad` |
| Adds `.specs/core/specs/01-identity-and-enrollment.md` | Durable `Ed25519` + `ML-DSA-65` host identity, composite `BLAKE3` fingerprint, `ML-KEM-768` + `BLAKE3-XOF` `kleya/core/1` enrollment, and `enroll-provider/v1` one-shot workload helper protocol |
| Adds `.specs/core/specs/02-transport-and-alpn-router.md` | Single `iroh` 1.7 `Endpoint`, per-ALPN QUIC connection isolation, opaque `route_key` multiplexing, held-dial fairness and Retry DoS defense, and `N:N` peer dialing |
| Adds `.specs/core/specs/03-capability-bus-ipc.md` | Owner-only `0600` Unix-socket capability bus (`v1`), `RegisterCapability`, `DialPeer`, `SessionOpened`, `StreamReady`, `CoreFrame::CapabilityControl`, and safe-Rust per-stream `UnixStream` claim-token bridging |
| Adds `.specs/core/specs/04-supervision-and-updates.md` | Capability binary installation, `blake3.sum` + TLS 1.3 `X25519MLKEM768` verification, independent systemd unit supervision, and `kleyad` probation rollback |
| Adds `.specs/core/specs/canonical-types.schema.json` | JSON Schema (Draft 2020-12) for `kleyad` configuration, host trust records, `kleya/core/1` control frames, `enroll-provider/v1` helper frames, and capability bus IPC `v1` messages |

---

## Proposed changes

### `.specs/README.md` → Kleya specifications (Modify)

Replace `The four Rust crates ship one CLI.` with `The Cargo workspace ships modular core, CLI, capability, and provider binaries over one shared Unix-socket capability bus and versioned stdio JSON-RPC plugin contracts.`, and add a `## Component packages` table before `## Change specs`:

> ## Component packages
>
> | Package | Binaries / Crates | Scope |
> |---|---|---|
> | [`core`](core/README.md) | `kleyad` (`kleya-ipc`, `kleya-net`, `kleya-daemon`), `kleya-enroll-aws` | Minimal zero-SDK Core daemon: single `iroh` 1.7 `Endpoint`, PQC host identity, ALPN router, Unix-socket capability bus (`v1`), `enroll-provider/v1` workload helper contract, and capability supervision |
> | [`cli`](cli/README.md) | `kleya` (`kleya-cli`, `kleya-auth-aws`) | Unified human and agent CLI, session auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), interactive keyring unlock, and capability/plugin orchestration |
> | [`nodes`](nodes/README.md) | `kleya-noded` (`node-core`, `node-daemon`), `kleya-node-aws` | Pluggable Nodes execution daemon (`RemoteMachine`, `RemoteJob`, PTY/pipe `exec` and `harness`, `copy`) and out-of-process stdio JSON-RPC compute provider plugins (`node-provider/v1`) |
> | [`spaces`](spaces/README.md) | `kleya-spaced` (`space-core`, `space-nfs`, `space-s3`, `space-daemon`) | Pluggable Spaces sparse NFSv3 filesystem, FastCDC + S3 `.spack`, `jj`/`git` workspaces, and unattended commit signing |

### `.specs/00-overview.md` → Goals (Modify)

Replace the SSH-era goal list with the modular capability and pluggable provider goals:

> 1. Own one durable `iroh` 1.7 `Endpoint` and post-quantum host identity per machine inside a minimal, cloud-SDK-free `kleyad` daemon.
> 2. Keep `kleya` CLI thin and provider-agnostic: zero `iroh`, zero cloud compute SDKs, and zero storage/NFS daemons linked into the CLI binary.
> 3. Isolate independent long-running capabilities (`kleya-noded` for Nodes execution, `kleya-spaced` for distributed Spaces) behind an owner-only `0600` Unix-socket capability bus (`v1`) written in 100% safe Rust.
> 4. Isolate cloud compute provisioning (`kleya-node-<provider>`), workload secret decryption (`kleya-enroll-<provider>`), and custom session auth (`kleya-auth-<provider>`) behind versioned stdio JSON-RPC plugin contracts.
> 5. Bound network polls, IPC framing, and bootstrap payloads with stable typed errors and documented exit codes.
> 6. Parse four configuration formats (TOML, YAML, JSON, JSONC) into validated configuration and observe cancellation across every wait.

### `.specs/00-overview.md` → Non-goals (Modify)

Replace `WireGuard and general mesh routing remain outside scope. SSH reachability is required only for the legacy route.` and `Automatic migration or cleanup of existing launch templates. Selecting default leaves differently named templates alone.` with:

> - Legacy SSH provisioning, EC2 launch templates, local SSH keypair reconciliation, and OpenSSH daemon management (dropped as part of the Nodes clean break).
> - WireGuard, general L3 VPN mesh routing, dynamic `.so`/WASM plugin loading, and shared-memory (`mmap`) IPC.

### `.specs/00-overview.md` → System shape (Modify)

Replace the four-crate ASCII diagram and crate bullet list with the two-tier modular architecture showing `kleya` (CLI), `kleyad` (zero-SDK Core daemon), Tier 1 capability daemons (`kleya-noded`, `kleya-spaced`), and Tier 2 stdio JSON-RPC provider plugins (`kleya-node-<provider>`, `kleya-enroll-<provider>`, `kleya-auth-<provider>`):

> ```text
> ┌──────────────────────────────────────────────────────────────────────────────┐
> │  kleya (CLI — human & agent UX, auth/consent, cross-capability orchestrator) │
> │  Links: kleya-core, kleya-ipc, kleya-auth-aws (SSO+STS), node-core,          │
> │         space-core  |  Auth plugins: kleya-auth-<name> (describe / issue)    │
> └──────────────┬─────────────────────────────────────────┬─────────────────────┘
>                │ 0600 AF_UNIX (kleyad.sock, IPC v1)      │ stdio JSON-RPC (node-provider/v1)
>                ▼                                         ▼
> ┌─────────────────────────────────────────┐   ┌────────────────────────────────┐
> │  kleyad (Core daemon — pure net & auth) │   │ Nodes Compute Provider Plugins │
> │  single iroh 1.7 Endpoint ─ PQC ─ ALPN  │   │ • kleya-node-aws (EC2/SSM/KMS) │
> │  ZERO cloud SDKs (invokes one-shot      │   │ • kleya-node-hetzner / gcp / … │
> │  kleya-enroll-<p> helper on first boot) │   └────────────────────────────────┘
> └──────────┬──────────────────┬───────────┘
>            │ ALPN kleya/node/1│ ALPN kleya/space/1 (UnixStream bridge)
>            ▼                  ▼
> ┌────────────────────┐ ┌──────────────────────┐
> │ kleya-noded        │ │ kleya-spaced         │
> │ PTY/pipes, jobs,   │ │ NFSv3, FastCDC,      │
> │ copy (0 cloud SDK) │ │ redb, S3 (0 compute) │
> └────────────────────┘ └──────────────────────┘
> ```
>
> - **`kleya`** owns all human and agent CLI commands, operator auth (`kleya-auth-aws` + `kleya-auth-<name>` plugins), interactive keyring unlock, session credential consent, and cross-capability orchestration. It links zero `iroh`, zero cloud compute SDKs (`ec2`, `ssm`, `iam`, `kms`), zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
> - **`kleyad`** owns the single per-host `iroh` 1.7 `Endpoint`, durable `Ed25519` + `ML-DSA-65` host identity, post-quantum peer/controller authentication, ALPN stream routing over `0600` Unix sockets, and capability binary supervision. It links zero cloud SDKs (delegating cloud-specific first-boot secret decryption to a one-shot `enroll-provider/v1` helper such as `kleya-enroll-aws`), zero NFS/S3 crates, and zero PTY/job execution code.
> - **`kleya-noded`** and **`kleya-spaced`** are independently installed, enabled, and supervised Tier 1 capability daemons connecting to `kleyad` over the `v1` Unix-socket bus.
> - **`kleya-node-<provider>`** (starting with `kleya-node-aws`) are short-lived Tier 2 stdio JSON-RPC compute provider plugins owned by the Nodes contract; Spaces never imports or knows about compute providers.

### `.specs/00-overview.md` → Scope summary (Modify)

Update `Cloud provider`, `Bootstrap`, `Key storage`, `SSH attachment`, and `Release` rows in `Scope summary` to record pluggable `node-provider/v1` compute plugins (`kleya-node-aws` first), removal of SSH key storage and attachment, and `cargo-dist` packaging `kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, and `kleya-enroll-aws` across the three released target triples under one `blake3.sum` manifest.

### `.specs/00-overview.md` → Assumptions and open questions (Modify)

Replace the `*Single-tool repo, single spec layer.*` bullet under `**Decisions**` and remove the obsolete SSH ingress open question under `**Open questions**`:

> - *Layered component specs.* **Cross-cutting architecture, coding, terminal, credential, and shared-type contracts live at `.specs/`, while per-component specifications live under `.specs/{core,cli,nodes,spaces}/specs/`.** Keeping global rules at the root avoids duplicating policy across `kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, and provider plugins while giving each component its own bounded spec set and schema sidecar.

### `.specs/architecture-principles.md` → Architecture Principles (Modify)

Replace the opening paragraph (`four-crate Rust workspace`):

> `kleya` is a multi-crate hexagonal Rust workspace shipping modular core, CLI, capability, and provider binaries (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, and `kleya-enroll-aws`). Shared primitives live in `kleya-core`; the versioned local Unix-socket bus contract lives in `kleya-ipc`; transport and post-quantum peer authentication live in `kleya-net` (`kleyad`); lightweight operator AWS SSO/STS auth lives in `kleya-auth-aws` (`kleya`); Nodes domain and `node-provider/v1` types live in `node-core`; Spaces domain types live in `space-core`; and cloud compute provisioning and workload secret decryption live in out-of-process stdio JSON-RPC plugins (`kleya-node-aws`, `kleya-enroll-aws`) with one-way inward dependencies.

### `.specs/architecture-principles.md` → Workspace layout (Modify)

Replace the `crates/` tree and binary packaging summary to remove `kleya-aws` and add `kleya-ipc`, `kleya-net`, `kleya-daemon` (`kleyad`), `kleya-auth-aws`, `kleya-enroll-aws`, `node-core`, `node-daemon` (`kleya-noded`), `kleya-node-aws`, `space-core`, `space-nfs`, `space-s3`, and `space-daemon` (`kleya-spaced`), plus `.specs/{core,cli,nodes,spaces}/`:

> The workspace builds six executables (`kleya`, `kleyad`, `kleya-noded`, `kleya-spaced`, `kleya-node-aws`, `kleya-enroll-aws`). `cargo-dist` packages each across `{x86_64,aarch64}-unknown-linux-gnu` and `aarch64-apple-darwin` under one `blake3.sum` digest manifest. Remote Linux Nodes install `kleyad` plus only the enabled capability binaries (`kleya-noded`, optional `kleya-spaced`) and optional `kleya-enroll-aws` (on AWS EC2 `--enrollment secret` Nodes only); operator workstations install `kleya`, `kleyad`, any locally enabled capabilities (`kleya-spaced`), and any desired compute provider plugins (`kleya-node-aws`) without installing `kleya-noded` or `kleya-enroll-aws`.

### `.specs/architecture-principles.md` → Dependency graph (Modify)

Replace the crate graph and numbered dependency rules:

> ```text
> kleya-ipc                    -> kleya-core
> kleya-net                    -> kleya-core, kleya-ipc
> kleya-daemon (kleyad)        -> kleya-net, kleya-ipc, kleya-core
> kleya-auth-aws               -> kleya-core                             (aws-config SSO + aws-sdk-sts only)
> kleya-enroll-aws             -> kleya-core                             (IMDSv2 + aws-sdk-kms Decrypt only)
> node-core                    -> kleya-core
> node-daemon (kleya-noded)    -> node-core, kleya-ipc, kleya-core
> kleya-node-aws               -> node-core, kleya-core, kleya-bootstrap-assets  (EC2/SSM/IAM/KMS/STS)
> space-core                   -> kleya-core
> space-nfs                    -> space-core
> space-s3                     -> space-core
> space-daemon (kleya-spaced)  -> space-core, space-nfs, space-s3, kleya-ipc, kleya-core
> kleya-cli (kleya)            -> kleya-core, kleya-ipc, kleya-auth-aws, node-core, space-core
> ```
>
> 1. `kleya-core` has zero workspace dependencies and imports no cloud SDK, `iroh`, or OS mount crate.
> 2. `kleyad` (`kleya-daemon`) and `kleya-net` import zero cloud SDKs; `kleya-net` is the sole workspace crate depending on `iroh`.
> 3. `kleya-cli` links only `kleya-auth-aws` (SSO + STS session auth) and zero compute provisioning SDKs (`aws-sdk-ec2`, `aws-sdk-ssm`, `aws-sdk-iam`, `aws-sdk-kms`), zero `iroh`, zero `space-nfs`, zero `redb`, and zero `aws-sdk-s3`.
> 4. `kleya-node-aws` isolates AWS EC2/SSM/IAM/KMS provisioning and AL2023 bootstrap rendering as an out-of-process `node-provider/v1` plugin; `kleya-enroll-aws` isolates remote EC2 IMDSv2 + KMS decryption as a tiny `enroll-provider/v1` helper.
> 5. `node-core` and `space-core` depend only on `kleya-core` and import zero network, cloud, or OS-mount crates; Spaces never depends on `node-core` or any compute provider plugin.

### `.specs/architecture-principles.md` → Hexagonal layering (Modify)

Update the `Hexagonal layering` prose to record that each binary crate (`kleya-cli`, `kleya-daemon`, `node-daemon`, `space-daemon`, `kleya-node-aws`, `kleya-enroll-aws`) wires only the adapters required by its role, communicating across Tier 1 capability boundaries via `kleya-ipc` (`AF_UNIX`) and across Tier 2 provider/auth/enrollment plugin boundaries via versioned stdio JSON-RPC.

### `.specs/architecture-principles.md` → Runtime model (Modify)

Replace the legacy SSH `exec()` sentence and the service/local-daemon paragraphs (`The Linux executable enters kleya service...` through `A process that closes its endpoint waits at most three seconds...`) with:

> One headless, cloud-SDK-free `kleyad` daemon owns the per-host `iroh` 1.7 `Endpoint` on both operator workstations (auto-started on demand by `kleya`) and remote Nodes (run as `kleyad.service` under systemd). `kleyad` closes inherited descriptors above standard error before building its `current_thread` Tokio runtime, retains no ambient operator credentials, defends held dials with source-fairness and QUIC Retry validation, routes per-ALPN QUIC connections to registered capability daemons (`kleya-noded`, `kleya-spaced`) over owner-only `0600` Unix sockets, invokes an optional one-shot `enroll-provider/v1` helper on first boot when `--enrollment secret` is active, and drains closed endpoints within three seconds. Short-lived Tier 2 plugins (`kleya-node-<provider>`, `kleya-auth-<name>`) run as child processes of `kleya` over stdin/stdout JSON-RPC with bounded timeouts and clean cancellation on SIGINT. See [`core/specs/02-transport-and-alpn-router.md`](core/specs/02-transport-and-alpn-router.md) and [`core/specs/03-capability-bus-ipc.md`](core/specs/03-capability-bus-ipc.md).

### `.specs/architecture-principles.md` → Module-level conventions in `kleya-core` (Modify)

Remove AWS/SSH-specific modules (`credentials`, `forward`, `bootstrap/`, `ports/cloud_compute`, `ports/key_store`, `commands/`) from `kleya-core` (moved to `node-core` and `kleya-node-aws`); retain shared workspace primitives (`error`, `limits`, `config`, `sources`, `parsed_config`, `json_envelope`, `model/` [shared IDs only], `util`).

### `.specs/architecture-principles.md` → Module-level conventions in `kleya-aws` (Modify)

Replace the monolithic `kleya-aws` module table with the three split AWS crates:

> `kleya-aws` is retired and split by responsibility into three focused crates:
> - **`kleya-auth-aws`** (`session.rs` — AWS SSO profile reader + STS `GetCallerIdentity` verification for `kleya` CLI session grants; zero EC2/SSM/IAM/KMS).
> - **`kleya-node-aws`** (standalone `node-provider/v1` binary owning `ec2.rs`, `ec2/service.rs`, `mapping.rs`, `client.rs`, AL2023 bootstrap rendering, controller KMS preflight/seal, and Floci tests; installed on operator workstations only).
> - **`kleya-enroll-aws`** (standalone `enroll-provider/v1` binary owning `WorkloadIdentity` IMDSv2 + KMS `Decrypt`; installed on AWS EC2 `--enrollment secret` Nodes only).

### `.specs/architecture-principles.md` → Module-level conventions in `kleya-cli` (Modify)

Replace the `attachment.rs`, `remote/`, `ssh_probe.rs`, and `key_store_fs.rs` rows with thin `kleya-ipc` and Tier 2 plugin client modules:

> | `bus.rs` | `kleya-ipc` `v1` client connecting to `kleyad.sock`, `kleyad-streams.sock`, and `caps/<cap>/<instance>.sock` (zero `iroh` linked in `kleya-cli`) |
> | `plugin.rs` | Trusted `bin_dir` discovery and stdio JSON-RPC clients for `kleya-node-<provider>` (`node-provider/v1`) and `kleya-auth-<name>` (`describe`/`issue`) |
> | `node.rs`, `space.rs`, `cap.rs` | CLI subcommand orchestration over `kleyad`, compute provider plugins, and local/remote capability sockets |

### `.specs/architecture-principles.md` → Assumptions and open questions (Modify)

Update the third `**Assumptions**` bullet and replace the `*kleya-cli is the only DI site.*` `**Decisions**` bullet:

> - *Per-binary DI sites and two-tier plugins.* **Each executable crate wires only the adapters required by its role; long-running capabilities use `kleya-ipc` (`AF_UNIX`) while short-lived cloud/auth/enrollment providers use stdio JSON-RPC plugins.** Keeps `iroh` isolated in `kleyad`, cloud compute SDKs isolated in `kleya-node-<provider>`, workload decryption isolated in `kleya-enroll-<provider>`, PTY/job execution isolated in `kleya-noded`, and NFSv3/S3 isolated in `kleya-spaced`.

### `.specs/development-guidelines.md` → Development guidelines (Modify)

Replace `These rules apply across the four workspace crates.` with `These rules apply across all workspace crates.`

### `.specs/canonical-types.schema.json` → `$defs` (Add)

Add six shared primitive definitions (`Blake3Digest`, `IrohEndpointId`, `CapabilityName`, `PluginName`, `AlpnName`, and `IpcVersion`) to the global schema so `core`, `cli`, `nodes`, and `spaces` reference one canonical representation.

### `.specs/core/README.md` (Add)

> # Kleya Core (`kleyad`) specifications
>
> **Read first:** Global architecture rules in [`../architecture-principles.md`](../architecture-principles.md), coding and testing discipline in [`../development-guidelines.md`](../development-guidelines.md), and shared types in [`../canonical-types.schema.json`](../canonical-types.schema.json) apply across `kleyad`.
>
> | Page | Topic |
> |---|---|
> | [`specs/00-overview.md`](specs/00-overview.md) | Purpose, goals, non-goals, zero-cloud-SDK crate shape, and scope summary |
> | [`specs/01-identity-and-enrollment.md`](specs/01-identity-and-enrollment.md) | Durable `Ed25519` + `ML-DSA-65` host identity, `kleya/core/1` post-quantum enrollment, `enroll-provider/v1` workload helper, reconnects, and revocation |
> | [`specs/02-transport-and-alpn-router.md`](specs/02-transport-and-alpn-router.md) | Single `iroh` 1.7 `Endpoint`, per-ALPN QUIC connection isolation, opaque `route_key` multiplexing, held-dial DoS fairness, and `N:N` peer dialing |
> | [`specs/03-capability-bus-ipc.md`](specs/03-capability-bus-ipc.md) | Owner-only `0600` Unix-socket capability bus (`v1`), registration, auth policies, `CoreFrame::CapabilityControl`, and safe-Rust `UnixStream` bridging |
> | [`specs/04-supervision-and-updates.md`](specs/04-supervision-and-updates.md) | Capability binary installation, `blake3.sum` verification, independent systemd units, and `kleyad` probation rollback |
> | [`specs/canonical-types.schema.json`](specs/canonical-types.schema.json) | JSON Schema (Draft 2020-12) for `kleyad` state, `kleya/core/1` frames, `enroll-provider/v1` helper frames, and capability bus IPC `v1` |

### `.specs/core/specs/00-overview.md` (Add)

> # Core (`kleyad`) — Design Overview
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core
>
> **Read first:** [`../../architecture-principles.md`](../../architecture-principles.md) and [`../../development-guidelines.md`](../../development-guidelines.md).
>
> `kleyad` is the minimal, headless, cloud-SDK-free Core daemon that owns networking, cryptographic host identity, post-quantum peer authentication, ALPN stream routing, and capability lifecycle supervision on every Kleya host — both operator workstations and remote compute Nodes.
>
> ---
>
> ## Problem
>
> Multi-capability distributed tooling degrades rapidly when each capability embeds its own NAT traversal stack, peer identity, relay connection, and update daemon. Conversely, folding every capability or cloud SDK into one monolithic daemon couples unrelated failure domains: an interactive PTY bug or cloud SDK upgrade would disrupt live loopback NFSv3 mounts, and bare-metal or workstation hosts would carry cloud-specific KMS code.
>
> ---
>
> ## Goals
>
> 1. Own one durable `iroh` 1.7 `Endpoint` and one composite `Ed25519` + `ML-DSA-65` host identity per machine with zero cloud SDKs linked into `kleyad`.
> 2. Authenticate controller-to-Node bindings (`kleya/core/1`) with ephemeral `ML-KEM-768`, durable `ML-DSA-65` signatures, and two-tier `BLAKE3-XOF` key schedules, delegating optional cloud-native `--enrollment secret` decryption to a one-shot `enroll-provider/v1` stdio JSON-RPC helper (`kleya-enroll-<provider>`).
> 3. Isolate each capability (`kleya/node/1`, `kleya/space/1`, `kleya/cap/<name>/1`) onto its own QUIC connection over the shared `Endpoint` with zero cross-capability head-of-line blocking and opaque 32-byte `route_key` multi-instance multiplexing inside encrypted 1-RTT streams.
> 4. Expose a versioned, owner-only `0600` Unix-socket capability bus (`v1`) written in 100% safe Rust (`unsafe_code = "forbid"`) that relays streams at multi-gigabyte-per-second local socket speeds.
> 5. Support both `1:N` controller-paired links (`paired-controller-only`) and `N:N` peer-to-peer mesh dialing (`capability-e2e`) while keeping capability end-to-end secrets outside `kleyad` memory.
> 6. Manage capability binary installation, `blake3.sum` verification, independent systemd unit lifecycle, and atomic `kleyad` self-updates with two-minute probation rollback.
>
> ## Non-goals
>
> - Linking any cloud SDK (AWS, GCP, Azure, Hetzner) into `kleyad`.
> - Running shells, PTYs, coding harnesses, or file copy (owned by [`nodes`](../../nodes/README.md)).
> - Serving NFSv3 mounts, chunking files, or talking to S3 buckets (owned by [`spaces`](../../spaces/README.md)).
> - Provisioning cloud compute instances or unlocking operator keychains (owned by [`cli`](../../cli/README.md) and `kleya-node-<provider>`).
> - Shared-memory (`mmap` / `shm_open`) data planes or in-process `.so`/WASM plugin loading.
>
> ---
>
> ## System shape
>
> ```text
>                     ┌──────────────────────────────────────┐
>                     │           kleya-daemon (kleyad)      │
>                     │  fd-close ─ config ─ bus ─ supervisor│
>                     └───────┬──────────────────────┬───────┘
>                             │                      │
>                             ▼                      ▼
>                ┌─────────────────────────┐  ┌──────────────────────────┐
>                │        kleya-net        │  │        kleya-ipc         │
>                │ iroh 1.7 Endpoint       │  │ 0600 UnixSocket v1 bus   │
>                │ PQC handshake & trust   │  │ stream-claim token relay │
>                │ held-dial DoS fairness  │  │ peer-UID verification    │
>                └────────────┬────────────┘  └──────────────────────────┘
>                             │ one-shot stdio JSON-RPC (enroll-provider/v1,
>                             │ first-boot `--enrollment secret` only)
>                             ▼
>                ┌─────────────────────────┐
>                │  kleya-enroll-<provider>│  (optional standalone helper,
>                │  e.g. kleya-enroll-aws  │   zero SDKs inside kleyad)
>                └─────────────────────────┘
> ```
>
> ---
>
> ## Scope summary
>
> | Area | Implementation | Notes |
> |---|---|---|
> | Platforms | `{x86_64,aarch64}-unknown-linux-gnu`, `aarch64-apple-darwin` | Identical cloud-SDK-free binary on operator laptops and remote Nodes |
> | Transport | `iroh` 1.7 (`presets::N0`), 64 MiB stream / 136 MiB conn / 128 MiB send windows | Single UDP binding shared across all registered ALPNs |
> | Identity & KEX | `Ed25519` + `ML-DSA-65` + `ML-KEM-768` + `BLAKE3-XOF` (`aws-lc-rs`, `blake3`) | Zero `ring`, zero internal `SHA-256`, zero cloud SDKs |
> | Local bus | `AF_UNIX` `SOCK_STREAM` (`0600`, `ipc_version = 1`), `unsafe_code = "forbid"` | `kleyad.sock` (control) + `kleyad-streams.sock` (1:1 stream bridge) |
> | Workload enroll | Optional one-shot stdio JSON-RPC (`enroll-provider/v1`) | Invokes `/opt/kleya/bin/kleya-enroll-<provider>` once on first boot if `--enrollment secret` |
> | Supervision | Independent systemd units on Linux; on-demand background processes on macOS | `kleyad.service`, `kleya-noded.service`, `kleya-spaced@<space>.service` |
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Operating system Unix domain sockets enforce directory `0700` and socket `0600` permissions and expose peer UID credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS).
>
> **Decisions**
>
> - *Core owns `iroh` and links zero cloud SDKs.* **Place `iroh` exclusively in `kleya-net` (`kleyad`) and move workload secret decryption to an out-of-process `enroll-provider/v1` helper.** Eliminates duplicate NAT hole-punches and keeps `kleyad` small, portable, and identical across every cloud and bare-metal host.
> - *Unix domain sockets over shared memory.* **Use `AF_UNIX` `SOCK_STREAM` with per-stream claim tokens (`v1`).** Sustains 3–6 GB/s locally in 100% safe Rust (well above WAN QUIC rates), provides instant kernel EOF cleanup on capability crash, and avoids `unsafe` `mmap` ring recovery.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/core/specs/01-identity-and-enrollment.md` (Add)

> # 01 — Host Identity and Post-Quantum Enrollment
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core
>
> Every machine running `kleyad` maintains one durable composite host identity (`Ed25519` + `ML-DSA-65`) and authenticates controller-to-Node trust relationships over ALPN `kleya/core/1` before routing any `paired-controller-only` capability traffic. See [`canonical-types.schema.json`](canonical-types.schema.json) for `HostBinding`, `NodeKind`, `CoreFrame`, `EnrollOpenRequest`, and `EnrollOpenResponse`.
>
> ---
>
> ## Responsibilities
>
> 1. Persist durable `Ed25519` (`identity`, 32-byte seed) and FIPS 204 `ML-DSA-65` (`pqc_identity`, 32-byte seed reconstructed via `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)`) keys under owner-only `0600`, single-link, non-symlink, owner-UID verification, refusing silent rotation once pinned.
> 2. Derive the 64-character lowercase hex composite host fingerprint via `blake3::Hasher::new_derive_key("kleya 2026-12-21 host fingerprint v3")` over four-byte big-endian length-prefixed `(ed25519_public_32b, mldsa65_public_1952b)`.
> 3. Execute the `Challenge` → `Proof` → `Commit` → `Paired` post-quantum enrollment and reconnect handshake on `kleya/core/1`.
> 4. Delegate optional cloud-native `--enrollment secret` envelope opening on remote Nodes to a trusted one-shot `enroll-provider/v1` helper (`kleya-enroll-<provider>`) without linking any cloud SDK into `kleyad`.
> 5. Enforce revocation, one-active-challenge 60-second monotonic deadlines, and zero secret leakage into user data, tags, argv, config, or tracing.
>
> ---
>
> ## Post-quantum `kleya/core/1` handshake
>
> On every fresh `kleya/core/1` control stream after revision announcements and `CoreFrame::Hello { host_id, nonce, boot }`, the controller generates a fresh single-use FIPS 203 `ML-KEM-768` decapsulation key (`1,184`-byte encapsulation key) and 32-byte random challenge:
>
> 1. **Automatic enrollment (`secret`).** When `HostBinding.state == "pending"` and `enrollment == "secret"`, the controller seals a fresh 32-byte random secret via the active compute provider plugin's `EnrollmentSeal` RPC (for `kleya-node-aws`, KMS encryption context binding purpose, target instance ARN, launch nonce, and both `EndpointId`s) and sends `CoreFrame::Challenge`. On the Node, `kleyad` invokes its configured `enroll-provider/v1` helper (`/opt/kleya/bin/kleya-enroll-<provider>`, verified for owner UID, non-group/world-writable mode, and non-symlink path) once with an `EnrollOpenRequest` on stdin (30-second timeout, `64 KiB` output cap) and reads `EnrollOpenResponse` carrying the 32-byte base64 secret into `Zeroizing` memory. The Node encapsulates `ML-KEM-768` (`1,088`-byte ciphertext, 32-byte `mlkem768_ss`), signs the `4,398`-byte length-prefixed canonical transcript `("kleya/core-enroll/1", nonce, controller_id, node_id, challenge, kem_pub, kem_ct, mldsa65_pub)` with its durable `ML-DSA-65` key (`3,309`-byte signature), derives `(pairing_key, node_proof_key, controller_ack_key)` via `BLAKE3-XOF` under context `"kleya 2026-12-21 core-secret xof v1"` over `0x01 || secret || mlkem768_ss || blake3::hash(transcript)`, and answers `CoreFrame::Proof`.
> 2. **Explicit fingerprint enrollment (`fingerprint`).** Available for any compute type (cloud VM, bare-metal server, container, or macOS Node) with zero cloud SDK or enrollment helper dependency. The operator obtains the 64-hex composite `BLAKE3` fingerprint out-of-band (`kleyad fingerprint` or `kleya daemon fingerprint`). The handshake runs without an envelope under `"kleya 2026-12-21 core-manual xof v1"` over `0x00 || mlkem768_ss || blake3::hash(transcript)`. The controller checks decoded byte lengths before transcript construction, verifies the `ML-DSA-65` signature, compares all 64 hex digits of the composite fingerprint, and checks the `blake3::keyed_hash` tag in constant time.
> 3. **Commit and paired reconnect.** Before sending `CoreFrame::Commit`, the controller atomically persists `HostBinding` (`state = "paired"`, `node_endpoint`, `node_pqc`, `pairing_key`) and sends `blake3::keyed_hash(controller_ack_key, transcript)`. The Node verifies the tag, persists its matching binding, and replies `CoreFrame::Paired`. Every subsequent reconnect derives fresh session keys under `"kleya 2026-12-21 core-rekey xof v1"` over `0x01 || pairing_key || mlkem768_ss || blake3::hash(transcript)`, verifying `node_pqc`, the fresh `ML-DSA-65` transcript signature, and mutual tags without invoking any enrollment helper or rewriting `HostBinding`.
> 4. **Lost commit recovery and revocation.** If `CoreFrame::Commit` is lost during enrollment, the controller accepts `CoreFrame::Proof` with `mode = "pending"` under `"kleya 2026-12-21 core-manual xof v1"` only when both `node_endpoint` and `node_pqc` match its pinned record, rotating and committing `pairing_key`. `CoreFrame::Revoke` persists `state = "revoked"` on the Node before acknowledging and closes all sessions for that controller.
>
> ---
>
> ## One-shot workload enrollment helper (`enroll-provider/v1`)
>
> - **Invocation:** `kleyad` spawns `/opt/kleya/bin/kleya-enroll-<provider>` with no secret argv or environment variables, writes one UTF-8 JSON line (`EnrollOpenRequest { protocol: "enroll-provider/v1", delivery_key, host_id, nonce, controller, node_endpoint, envelope_b64 }`) to stdin, closes stdin, and reads one UTF-8 JSON line (`EnrollOpenResponse`) from stdout within 30 seconds (`<= 64 KiB`).
> - **AWS reference helper (`kleya-enroll-aws`):** Links only `aws-config` (IMDSv2) and `aws-sdk-kms` (`Decrypt`), reconstructs the instance ARN exclusively from local IMDSv2 metadata (`WorkloadIdentity`), verifies `WorkloadIdentity.instance == host_id`, verifies `response.key_id == delivery_key`, and zeroes plaintext buffers before exiting.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Host state directories (`/var/lib/kleya` on Linux Nodes, `~/.config/kleya/daemon` on workstations) reside on local filesystems supporting atomic `rename` and POSIX `0600`/`0700` permissions.
>
> **Decisions**
>
> - *Out-of-process `enroll-provider/v1` helper.* **Run cloud workload secret decryption in a tiny standalone helper (`kleya-enroll-aws`) invoked once by `kleyad` on first boot.** Removes all AWS SDK dependencies from `kleyad` while keeping AWS IMDSv2 + KMS decrypt isolated from `kleya-node-aws`'s workstation-only EC2 SDKs.
> - *Provider-neutral `HostBinding`.* **Generalize `RemoteBinding` into `HostBinding` carrying `node_kind` (`NodeKind`: `aws-ec2`, `bare-metal`, `macos`, `container`) and optional provider coordinates.** Allows bare-metal Linux servers, Mac Studios, and non-AWS cloud VMs to enroll into `kleyad` using identical post-quantum trust semantics.
> - *Zero legacy `ProofMode::Upgrade` in `kleya/core/1`.* **Require `node_pqc` and `pairing_key` on every paired `HostBinding` under `kleya/core/1`.** Early-stage development imposes no obligation to preserve bare-`Ed25519` upgrade paths.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/core/specs/02-transport-and-alpn-router.md` (Add)

> # 02 — Transport, Per-ALPN Isolation and Peer Routing
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core
>
> `kleya-net` binds a single `iroh` 1.7 `Endpoint` per host and multiplexes multiple capability ALPNs over that UDP binding without cross-capability flow-control interference.
>
> ---
>
> ## Responsibilities
>
> 1. Bind one `iroh` 1.7 `Endpoint` (`presets::N0` relay-only discovery) with `64 MiB` stream receive window, `136 MiB` connection receive window, `128 MiB` send window, and a three-second endpoint close drain bound.
> 2. Accept all registered capability ALPNs (`kleya/core/1`, `kleya/node/1`, `kleya/space/1`, `kleya/cap/<name>/1`), refusing unregistered ALPNs in the QUIC handshake before any stream opens.
> 3. Maintain separate QUIC connections per `(peer, alpn)` pair so bulk Space chunk transfers never starve interactive Node PTYs or Core heartbeats.
> 4. Defend incoming dials with source-fairness queuing and QUIC Retry validation, and maintain up to 16 parked controller sessions with 10-second heartbeats and 30-second silence timeouts.
>
> ---
>
> ## Inbound dial fairness and connection parking
>
> - **Held-dial admission and DoS fairness.** While no session waiter claims incoming dials, `kleyad` retains up to 256 unanswered dials (none past the 6-second dial bound) classified by unauthenticated source (relay-vouched `EndpointId`, direct IPv4 address after QUIC Retry validation, or direct IPv6 `/48` after QUIC Retry validation), evicting the oldest dial from the source holding the most when full. Greeting concurrency caps at 64 simultaneous greetings (10-second hello bound, 256 initial burst then one per 16 ms), prioritizing paired relayed dials and non-stalled sources with fewer than 16 active greetings.
> - **Session parking (`kleya/core/1` and `paired-controller-only` capabilities).** `kleyad` caches up to 16 idle authenticated sessions and exits after 15 minutes of inactivity on workstations when no capability holds an active mount or registered daemon (remaining resident while any capability such as `kleya-spaced` is registered, or permanently under `kleyad.service` on Nodes). Before handing a parked session to a caller, `kleyad` probes with `Park` / `Parked` (3-second bound), answering silent sessions with local `Stale` and draining closed connections within 3 seconds.
> - **Peer-to-peer `N:N` dialing (`capability-e2e`) and multi-instance `route_key` multiplexing.** Any registered capability with `CapabilityAuthPolicy` `"capability-e2e"` (such as `kleya-spaced`) may instruct `kleyad` to dial arbitrary peers via `DialPeer { peer, alpn, route_key, relay_url, direct_addrs }`. `kleyad` applies the explicit relay and direct-address hints to `EndpointAddr` to avoid pkarr lookup delays and opens a dedicated QUIC connection on `alpn`. Single-instance capabilities (`kleya-noded`) register `route_key = null` (at most one registrant per ALPN, zero extra wire bytes). Multi-instance capabilities (such as multiple mounted `kleya-spaced@<space>` daemons sharing ALPN `kleya/space/1`) register an opaque 32-byte `route_key` (`Blake3Digest`), which `kleyad` writes/reads as a 32-byte prefix inside the encrypted QUIC 1-RTT control stream to route incoming sessions to the exact registrant without exposing instance identity in plaintext ALPN or parsing capability payloads.
> - **Controller-only policy enforcement (`paired-controller-only`).** For capabilities registered with `CapabilityAuthPolicy` `"paired-controller-only"` (such as `kleya-noded`), `kleyad` rejects any incoming peer whose `EndpointId` does not have an active, post-quantum-authenticated `kleya/core/1` session for a `paired` `HostBinding` before notifying the capability.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - `iroh` 1.7 supports opening concurrent QUIC connections with distinct ALPNs between the same pair of `EndpointId`s over one UDP socket.
>
> **Decisions**
>
> - *Per-ALPN QUIC connections over shared connection multiplexing.* **Give each `(peer, alpn)` pair its own QUIC connection on the single `iroh::Endpoint`.** Prevents bulk Spaces chunk streams from exhausting the `136 MiB` connection receive window needed by interactive Nodes PTYs while keeping one UDP port and NAT mapping.
> - *Dual auth policy (`paired-controller-only` vs `capability-e2e`).* **Enforce Core `HostBinding` authentication ahead of controller-bound capabilities while delegating `N:N` mesh auth to Space-layer `ML-KEM-768` + `k_wire_psk` + `SpaceGrant`.** Keeps `kleyad` zero-knowledge with respect to Space master subkeys and grants while guaranteeing Nodes execution accepts only paired controllers.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/core/specs/03-capability-bus-ipc.md` (Add)

> # 03 — Unix-Socket Capability Bus (`v1`)
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core
>
> `kleya-ipc` defines the versioned local Unix-socket bus (`ipc_version = 1`) connecting `kleya` (CLI), `kleyad` (Core), and pluggable capability daemons (`kleya-noded`, `kleya-spaced`, and future `kleya-<cap>d`). All framing and stream relaying uses 100% safe Rust (`unsafe_code = "forbid"`).
>
> ---
>
> ## Socket layout and peer security
>
> - **Runtime directory resolution:** `$XDG_RUNTIME_DIR/kleya/` when set and owner-only (`0700`), otherwise `~/.config/kleya/run/` (or `/run/kleya/` on Linux Nodes running `kleyad.service`). If the resolved socket path exceeds the platform `SUN_LEN` bound (103 bytes on macOS, 107 bytes on Linux), fall back automatically to `/tmp/kleya-<uid>/` created with mode `0700` and verified owner UID (never following symlinks).
> - **Socket endpoints (all mode `0600`):**
>   - `<run>/kleyad.sock` — control RPC socket for CLI commands and capability daemon registration.
>   - `<run>/kleyad-streams.sock` — raw data-plane stream bridge socket claimed by single-use 32-byte `StreamClaimToken`s.
>   - `<run>/caps/<capability>/<instance>.sock` — capability-owned control socket (for example `caps/nodes/default.sock` or `caps/spaces/<space>.sock`) discovered via `kleyad`'s `ListCapabilities` RPC.
> - **Peer credential enforcement:** On every `accept()`, `kleyad` and every capability daemon verify same-UID peer credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS) and close inherited file descriptors above standard error at startup.
>
> ---
>
> ## Control framing and stream-claim protocol
>
> Control connections on `kleyad.sock` exchange four-byte big-endian length-prefixed UTF-8 JSON frames (`FRAME_MAX = 65_536` bytes). Every connection opens with `BusHello { ipc_version: 1, client_kind, revision }`. Unlike `kleya/core/1` over WAN, `kleyad` accepts any peer speaking a supported `ipc_version` (starting at `1`), allowing `kleya` CLI upgrades without dropping already-mounted `kleya-spaced` daemons.
>
> ```text
> Capability (kleya-spaced)               kleyad                          Remote Peer (iroh)
> ─────────────────────────               ──────                          ──────────────────
> RegisterCapability(descriptor:          Stores CapabilityDescriptor;
>   spaces, kleya/space/1, route_key) ───▶ adds ALPN to Endpoint
>                                                                         ◀── QUIC connect(kleya/space/1)
> ◀─── SessionOpened(session_id, peer,    ◄── accepts QUIC conn & routes
>        channel_binding)                     via encrypted 32B route_key
> ◀─── StreamReady(session_id,            ◄── accepts QUIC stream
>        stream_id, uni/bi, claim_token)
> Connect kleyad-streams.sock ───────────▶ Validates claim_token (10s TTL)
> Send 32-byte claim_token ──────────────▶ Bridges UnixStream ◀═════════▶ QUIC Send/RecvStream
> ```
>
> - **Core control RPCs (`BusRequest` / `BusResponse` in [`canonical-types.schema.json`](canonical-types.schema.json)):**
>   - `RegisterCapability` / `UnregisterCapability` — registers a `CapabilityDescriptor` carrying capability name, instance ID, ALPN, optional `route_key`, `CapabilityAuthPolicy`, control socket path, revision, and `ipc_version`; kernel EOF on the registration socket unregisters the capability immediately on crash.
>   - `ListCapabilities` — returns active `CapabilityDescriptor` records (capability name, instance, ALPN, `route_key`, `auth_policy`, control socket, and revision) for `kleya cap list` and CLI command dispatch.
>   - `HostInfo` — returns local `EndpointId`, `mldsa65` public key digest, composite `BLAKE3` fingerprint, and `kleyad` revision.
>   - `DialPeer` / `CloseSession` — opens or closes a per-ALPN QUIC connection to a remote `EndpointId` (with optional `route_key`, `relay_url`, and `direct_addrs` hints), delivering `BusResponse::SessionOpened` carrying a 32-byte `channel_binding` derived from the QUIC TLS 1.3 exporter (`EXPORTER-kleya-cap-v1`) so `capability-e2e` capabilities bind their inner handshakes to the outer QUIC channel without importing `iroh`.
>   - `OpenStream` — requests a new bidirectional or unidirectional QUIC stream on an active session and receives `BusResponse::StreamReady` carrying a single-use 32-byte hex `claim_token` (`StreamClaimToken`, 10-second expiry, single claim, rejected on replay).
>   - `RemoteCoreRequest` — lets `kleya` CLI invoke Core control operations (`CoreFrame`) against a remote `kleyad` over a paired `kleya/core/1` session and receive `BusResponse::RemoteCoreReply` (`CoreFrame::Ok`, `Capabilities`, `CapabilityControlReply`, or `Error`). In particular, `CoreFrame::CapabilityControl { capability, instance, payload_b64 }` instructs the remote `kleyad` to forward an opaque payload (capped at `FRAME_MAX`) verbatim to the registered capability's `0600` control socket (`<run>/caps/<capability>/<instance>.sock`) and return the raw reply in `CoreFrame::CapabilityControlReply` without parsing or decrypting capability data.
> - **Per-stream bridging invariants:** Each QUIC stream bridges 1:1 to a dedicated `UnixStream` on `kleyad-streams.sock` using 256 KiB copy buffers with natural Tokio backpressure. Closing either side propagates FIN/RESET immediately without disturbing sibling streams or the control connection.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Single-machine `UnixStream` throughput (3–6 GB/s) provides ample headroom over cross-region and intra-AZ `iroh` QUIC streams.
>
> **Decisions**
>
> - *Versioned `ipc_version` negotiation on local sockets.* **Decouple local IPC compatibility from exact Git revision matching.** Upgrading `kleya` CLI or `kleyad` on disk never breaks communication with running `kleya-spaced` mounts; new mounts adopt the updated binary cleanly.
> - *Stream-claim token over `SCM_RIGHTS` FD passing.* **Bridge each QUIC stream to a fresh `UnixStream` claimed by a 32-byte random token.** Preserves `unsafe_code = "forbid"` cleanly across macOS and Linux while leaving `SCM_RIGHTS` / `memfd` negotiable under a future `ipc_version` if a multi-GB/s local-only capability ever requires it.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/core/specs/04-supervision-and-updates.md` (Add)

> # 04 — Capability Supervision and Atomic Updates
>
> **Status:** Draft · **Date:** 2026-12-21 · **Owner:** Ant Stanley · **Scope:** core
>
> `kleyad` owns binary verification, atomic replacement, probation rollback for itself, and lifecycle supervision for pluggable capability binaries installed alongside it in `/opt/kleya/bin/` (Linux Nodes) or `~/.local/bin/` / beside `kleya` (workstations).
>
> ---
>
> ## Independent unit topology
>
> On Linux Nodes, each component runs as its own unprivileged systemd unit owned by the development user (`ec2-user` on AL2023 or the configured service user on bare-metal Linux):
>
> | Unit | Binary | Restart / failure behavior |
> |---|---|---|
> | `kleyad.service` | `/opt/kleya/bin/kleyad` | Always enabled; `ExecStartPre=/usr/local/libexec/kleyad-restore`, `ExecStopPost=/usr/local/libexec/kleyad-unconfirmed` |
> | `kleya-noded.service` | `/opt/kleya/bin/kleya-noded` | Enabled when `nodes` capability is active; restarts independently and re-registers `kleya/node/1` on `kleyad.sock` |
> | `kleya-spaced@<space>.service` | `/opt/kleya/bin/kleya-spaced` | Per-Space template unit enabled per mounted Space; survives `kleyad` and `kleya-noded` restarts and upgrades without dropping its `127.0.0.1` NFSv3 mount |
>
> ---
>
> ## Atomic updates and capability push (`kleya/core/1`)
>
> - **Frozen `kleyad` self-update exchange (`FF 4B 55 01`).** Preserves Kleya's frozen prefix exchange on `kleya/core/1` before frame parsing: controller sends `FF 4B 55 01`, `kleyad` replies with its target triple, controller streams `(size <= 256 MiB, BLAKE3, revision, binary)`, `kleyad` verifies digest and `kleyad revision`, hard-links `kleyad.previous`, writes `kleyad.pending`, atomically renames `/opt/kleya/bin/kleyad`, and `exec`s in place. A two-minute probation window clears only upon a post-restart paired handshake; failure or early exit restores `kleyad.previous` via `kleyad-restore` and `kleyad-unconfirmed`.
> - **Pushing and updating capabilities (`CoreFrame::InstallCapability` / `EnableCapability` / `DisableCapability`).** Over an authenticated `kleya/core/1` session, `kleya` CLI may push a `blake3.sum`-verified capability binary (for example `kleya-noded` or `kleya-spaced`, streaming the binary bytes on a dedicated unidirectional stream following `CoreFrame::InstallCapability` so `FRAME_MAX = 65_536` is never exceeded) or instruct `kleyad` to enable, disable, or stage an update for `/opt/kleya/bin/kleya-<cap>d`:
>   - For stateless/reconnectable capabilities (`kleya-noded`), `kleyad` atomically swaps the binary and restarts `kleya-noded.service` (keeping `kleya-noded.previous` and rolling back if it fails to register on `kleyad.sock` within 15 seconds).
>   - For stateful mount-holding capabilities (`kleya-spaced`), `kleyad` atomically swaps `/opt/kleya/bin/kleya-spaced` on disk without killing active `kleya-spaced@<space>.service` units; active mounts stay on the running inode until unmounted or explicitly restarted, while new mounts start on the updated binary.
> - **Release verification:** All release archive downloads (`kleya-cli-<target>.tar.xz`, `kleyad-<target>.tar.xz`, `kleya-noded-<target>.tar.xz`, `kleya-spaced-<target>.tar.xz`, `kleya-node-<provider>-<target>.tar.xz`, `kleya-enroll-<provider>-<target>.tar.xz`) verify length and `BLAKE3` digest against `blake3.sum` over HTTPS enforcing TLS 1.3 minimum with `X25519MLKEM768` preferred first on `aws-lc-rs`.
>
> ---
>
> ## Assumptions and open questions
>
> **Assumptions**
>
> - Unlinking or atomically renaming an executable on Linux and macOS leaves already-running processes executing cleanly from their mapped inode until they exit.
>
> **Decisions**
>
> - *Stage-without-kill upgrades for mount-holding capabilities.* **Swap `kleya-spaced` on disk without restarting active Space units.** Prevents `kleya update` or `kleya node update` from returning `EIO` to agents holding open file descriptors on active NFSv3 mounts.
> - *15-second registration probation for restarted capabilities.* **Roll back `kleya-<cap>d` to `.previous` if it fails to register on `kleyad.sock`.** Mirrors `kleyad`'s own rollback guarantee without requiring manual SSH recovery.
>
> **Open questions**
>
> - (None at this stage.)

### `.specs/core/specs/canonical-types.schema.json` (Add)

Create `.specs/core/specs/canonical-types.schema.json` containing the Draft 2020-12 definitions given in item 2 of `Type changes` below, referencing root `canonical-types.schema.json` for `Blake3Digest`, `IrohEndpointId`, `CapabilityName`, `PluginName`, `AlpnName`, and `IpcVersion`.

---

## Type changes

1. Fold shared primitives into root [`canonical-types.schema.json`](../../canonical-types.schema.json):

```json
{
  "$comment": "Fragment for 2026-12-21-core_daemon_and_capability_bus. Folds into .specs/canonical-types.schema.json on merge.",
  "$defs": {
    "Blake3Digest": {
      "type": "string",
      "description": "Lowercase hexadecimal encoding of a 32-byte BLAKE3 digest.",
      "pattern": "^[0-9a-f]{64}$"
    },
    "IrohEndpointId": {
      "type": "string",
      "description": "Lowercase hexadecimal encoding of a 32-byte iroh EndpointId.",
      "pattern": "^[0-9a-f]{64}$"
    },
    "CapabilityName": {
      "type": "string",
      "description": "Validated pluggable Tier 1 capability identifier (e.g. nodes, spaces).",
      "pattern": "^[a-z][a-z0-9-]{0,31}$",
      "maxLength": 32
    },
    "PluginName": {
      "type": "string",
      "description": "Validated Tier 2 provider/auth/enrollment plugin identifier (e.g. aws, hetzner, gcp).",
      "pattern": "^[a-z][a-z0-9-]{0,31}$",
      "maxLength": 32
    },
    "AlpnName": {
      "type": "string",
      "description": "Kleya QUIC ALPN protocol identifier.",
      "pattern": "^kleya/(core|node|space|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$"
    },
    "IpcVersion": {
      "type": "integer",
      "description": "Local Unix-socket capability bus protocol version.",
      "minimum": 1
    }
  }
}
```

2. Create `.specs/core/specs/canonical-types.schema.json`:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "https://kleya.dev/schemas/core-canonical-types.schema.json",
  "title": "kleyad core canonical types",
  "description": "Host bindings, kleya/core/1 wire frames, enroll-provider/v1 helper frames, and Unix-socket capability bus IPC v1 definitions for kleyad.",
  "$defs": {
    "NodeKind": {
      "type": "string",
      "enum": ["aws-ec2", "bare-metal", "macos", "container"]
    },
    "CapabilityAuthPolicy": {
      "type": "string",
      "enum": ["paired-controller-only", "capability-e2e"]
    },
    "HostBinding": {
      "type": "object",
      "additionalProperties": false,
      "required": [
        "node_kind",
        "provider",
        "scope",
        "host_id",
        "nonce",
        "controller",
        "node_endpoint",
        "enrollment",
        "state"
      ],
      "properties": {
        "node_kind": { "$ref": "#/$defs/NodeKind" },
        "provider": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/PluginName" },
        "scope": { "type": "string", "minLength": 1, "description": "Provider account/region or operator scope identifier." },
        "host_id": { "type": "string", "minLength": 1 },
        "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "delivery_key": { "type": "string", "minLength": 1 },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "node_endpoint": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
          ]
        },
        "node_pqc": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "pairing_key": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "enrollment": { "enum": ["secret", "fingerprint"] },
        "state": { "enum": ["pending", "paired", "revoked"] }
      },
      "dependentRequired": {
        "node_pqc": ["pairing_key"],
        "pairing_key": ["node_pqc"]
      },
      "allOf": [
        {
          "if": {
            "required": ["state"],
            "properties": { "state": { "const": "pending" } }
          },
          "then": {
            "properties": { "node_endpoint": { "type": "null" } },
            "not": {
              "anyOf": [
                { "required": ["node_pqc"] },
                { "required": ["pairing_key"] }
              ]
            }
          },
          "else": {
            "required": ["node_pqc", "pairing_key"],
            "properties": {
              "node_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" }
            }
          }
        },
        {
          "if": {
            "required": ["state", "enrollment"],
            "properties": {
              "state": { "const": "pending" },
              "enrollment": { "const": "secret" }
            }
          },
          "then": { "required": ["delivery_key"] }
        }
      ]
    },
    "EnrollOpenRequest": {
      "type": "object",
      "description": "One-shot stdin JSON-RPC request from kleyad to kleya-enroll-<provider> on first boot.",
      "additionalProperties": false,
      "required": ["protocol", "delivery_key", "host_id", "nonce", "controller", "node_endpoint", "envelope_b64"],
      "properties": {
        "protocol": { "const": "enroll-provider/v1" },
        "delivery_key": { "type": "string", "minLength": 1 },
        "host_id": { "type": "string", "minLength": 1 },
        "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
        "controller": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "node_endpoint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
        "envelope_b64": { "type": "string", "minLength": 1 }
      }
    },
    "EnrollOpenResponse": {
      "description": "One-shot stdout JSON-RPC reply from kleya-enroll-<provider> to kleyad.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "secret_b64"],
          "properties": {
            "kind": { "const": "secret" },
            "secret_b64": { "type": "string", "minLength": 44, "maxLength": 44 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "reason"],
          "properties": {
            "kind": { "const": "error" },
            "reason": { "type": "string", "minLength": 1 }
          }
        }
      ]
    },
    "CapabilityDescriptor": {
      "type": "object",
      "additionalProperties": false,
      "required": ["capability", "instance", "alpn", "auth_policy", "control_socket", "revision", "ipc_version"],
      "properties": {
        "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
        "instance": { "type": "string", "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$" },
        "alpn": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/AlpnName" },
        "route_key": {
          "anyOf": [
            { "type": "null" },
            { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          ]
        },
        "auth_policy": { "$ref": "#/$defs/CapabilityAuthPolicy" },
        "control_socket": { "type": "string", "minLength": 1 },
        "revision": { "type": "string", "minLength": 1, "maxLength": 64 },
        "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" }
      }
    },
    "StreamClaimToken": {
      "type": "string",
      "description": "Single-use 32-byte random hex token claiming one bridged QUIC stream on kleyad-streams.sock.",
      "pattern": "^[0-9a-f]{64}$"
    },
    "BusHello": {
      "type": "object",
      "additionalProperties": false,
      "required": ["ipc_version", "client_kind", "revision"],
      "properties": {
        "ipc_version": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IpcVersion" },
        "client_kind": { "enum": ["cli", "capability"] },
        "revision": { "type": "string", "minLength": 1, "maxLength": 64 }
      }
    },
    "BusRequest": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "descriptor"],
          "properties": {
            "kind": { "const": "register-capability" },
            "descriptor": { "$ref": "#/$defs/CapabilityDescriptor" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "instance"],
          "properties": {
            "kind": { "const": "unregister-capability" },
            "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
            "instance": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "list-capabilities" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "host-info" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "peer", "alpn"],
          "properties": {
            "kind": { "const": "dial-peer" },
            "peer": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "alpn": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/AlpnName" },
            "route_key": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            },
            "relay_url": { "type": ["string", "null"], "format": "uri" },
            "direct_addrs": {
              "type": "array",
              "items": { "type": "string", "minLength": 1 }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "session_id"],
          "properties": {
            "kind": { "const": "close-session" },
            "session_id": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "session_id", "direction"],
          "properties": {
            "kind": { "const": "open-stream" },
            "session_id": { "type": "string", "minLength": 1 },
            "direction": { "enum": ["bi", "uni"] },
            "role": { "type": ["integer", "null"], "minimum": 0, "maximum": 255 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "binding", "frame"],
          "properties": {
            "kind": { "const": "remote-core-request" },
            "binding": { "$ref": "#/$defs/HostBinding" },
            "frame": { "$ref": "#/$defs/CoreFrame" }
          }
        }
      ]
    },
    "BusResponse": {
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "ok" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capabilities"],
          "properties": {
            "kind": { "const": "capabilities" },
            "capabilities": {
              "type": "array",
              "items": { "$ref": "#/$defs/CapabilityDescriptor" }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "endpoint_id", "pqc_digest", "fingerprint", "revision"],
          "properties": {
            "kind": { "const": "host-info" },
            "endpoint_id": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "pqc_digest": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "fingerprint": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "revision": { "type": "string", "minLength": 1, "maxLength": 64 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "session_id", "peer", "channel_binding"],
          "properties": {
            "kind": { "const": "session-opened" },
            "session_id": { "type": "string", "minLength": 1 },
            "peer": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/IrohEndpointId" },
            "channel_binding": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "verified_peer_pqc": {
              "anyOf": [
                { "type": "null" },
                { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
              ]
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "session_id", "stream_id", "direction", "claim_token"],
          "properties": {
            "kind": { "const": "stream-ready" },
            "session_id": { "type": "string", "minLength": 1 },
            "stream_id": { "type": "integer", "minimum": 0 },
            "direction": { "enum": ["bi", "uni"] },
            "role": { "type": ["integer", "null"], "minimum": 0, "maximum": 255 },
            "claim_token": { "$ref": "#/$defs/StreamClaimToken" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "frame"],
          "properties": {
            "kind": { "const": "remote-core-reply" },
            "frame": { "$ref": "#/$defs/CoreFrame" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "code", "reason"],
          "properties": {
            "kind": { "const": "error" },
            "code": { "enum": ["invalid", "busy", "unauthorized", "not-found", "stale", "io"] },
            "reason": { "type": "string", "minLength": 1 }
          }
        }
      ]
    },
    "CoreFrame": {
      "description": "Control frames exchanged over ALPN kleya/core/1 between a controller kleyad and a Node kleyad.",
      "oneOf": [
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "host_id", "nonce", "boot"],
          "properties": {
            "kind": { "const": "hello" },
            "host_id": { "type": "string", "minLength": 1 },
            "nonce": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "boot": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "kem_pub", "challenge"],
          "properties": {
            "kind": { "const": "challenge" },
            "kem_pub": { "type": "string", "minLength": 1 },
            "envelope": { "type": ["string", "null"] },
            "challenge": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "kem_ct", "pqc_pub", "pqc_sig", "mode", "tag"],
          "properties": {
            "kind": { "const": "proof" },
            "kem_ct": { "type": "string", "minLength": 1 },
            "pqc_pub": { "type": "string", "minLength": 1 },
            "pqc_sig": { "type": "string", "minLength": 1 },
            "mode": { "enum": ["pending", "paired"] },
            "tag": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "method", "tag"],
          "properties": {
            "kind": { "const": "commit" },
            "method": { "enum": ["secret", "fingerprint"] },
            "tag": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "paired" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "list-capabilities" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capabilities"],
          "properties": {
            "kind": { "const": "capabilities" },
            "capabilities": {
              "type": "array",
              "items": { "$ref": "#/$defs/CapabilityDescriptor" }
            }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "instance", "payload_b64"],
          "properties": {
            "kind": { "const": "capability-control" },
            "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
            "instance": { "type": "string", "pattern": "^[a-z0-9][a-z0-9_-]{0,62}$" },
            "payload_b64": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "payload_b64"],
          "properties": {
            "kind": { "const": "capability-control-reply" },
            "payload_b64": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "ok" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "code", "reason"],
          "properties": {
            "kind": { "const": "error" },
            "code": { "enum": ["invalid", "unauthorized", "not-found", "io"] },
            "reason": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "size", "blake3", "revision", "restart_mode"],
          "properties": {
            "kind": { "const": "install-capability" },
            "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
            "size": { "type": "integer", "minimum": 1, "maximum": 268435456 },
            "blake3": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/Blake3Digest" },
            "revision": { "type": "string", "minLength": 1, "maxLength": 64 },
            "restart_mode": { "enum": ["restart-unit", "stage-only"] }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "instance"],
          "properties": {
            "kind": { "const": "enable-capability" },
            "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
            "instance": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind", "capability", "instance"],
          "properties": {
            "kind": { "const": "disable-capability" },
            "capability": { "$ref": "https://kleya.dev/schemas/canonical-types.schema.json#/$defs/CapabilityName" },
            "instance": { "type": "string", "minLength": 1 }
          }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "park" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "parked" } }
        },
        {
          "type": "object",
          "additionalProperties": false,
          "required": ["kind"],
          "properties": { "kind": { "const": "revoke" } }
        }
      ]
    }
  }
}
```

---

## Implementation notes

1. Create `crates/kleya-ipc` defining `BusHello`, `BusRequest`, `BusResponse`, `StreamClaimToken`, `EnrollOpenRequest`, `EnrollOpenResponse`, peer-UID socket checks, trusted `bin_dir` executable verification, and `0700`/`0600` runtime-dir fallback (mirroring `crates/kleya-cli/src/remote/broker.rs:1` and `crates/kleya-cli/tests/daemon_descriptors.rs:1`).
2. Extract `crates/kleya-net` from `crates/kleya-cli/src/remote/{wire,trust,pairing,revision,broker,broker/dials}.rs`, generalizing `Binding` to `HostBinding` (`NodeKind`), adding multi-ALPN registration + `route_key` 1-RTT multiplexing on one `iroh::Endpoint`, adding `DialPeer` + `kleyad-streams.sock` claim-token bridging, invoking `enroll-provider/v1` helpers out-of-process, and removing `ProofMode::Upgrade`.
3. Split the workload-only IMDSv2 + KMS decryptor from `crates/kleya-aws/src/enrollment.rs:95` into a standalone binary crate `crates/kleya-enroll-aws` implementing `enroll-provider/v1` so `crates/kleya-daemon` (`kleyad`) links zero cloud SDKs.
4. Build `crates/kleya-daemon` (`kleyad`) with `main.rs` closing inherited descriptors above stderr before constructing the `current_thread` Tokio runtime, wiring `kleya-net`, `kleya-ipc`, `FF 4B 55 01` self-update, and systemd/local capability supervision.
5. Add `kleya-daemon` (`kleyad`) and `kleya-enroll-aws` to `Cargo.toml` workspace members and `cargo-dist` release targets in `blake3.sum`.

---

## Merge plan

1. Merge this Core spec **first** in the four-spec sequence (`Core` → [`CLI`](2026-12-21-unified_cli_and_capabilities.md) → [`Nodes`](2026-12-21-pluggable_nodes_service.md) → [`Spaces`](2026-12-17-kleya_space.md)) once `kleya-ipc`, `kleya-net`, `kleya-daemon` (`kleyad`), and `kleya-enroll-aws` ship and pass R3 + R1 checks.
2. Apply the `README.md`, `00-overview.md`, `architecture-principles.md`, and `development-guidelines.md` blocks and bump each page's `**Date:**`.
3. Fold `Blake3Digest`, `IrohEndpointId`, `CapabilityName`, `PluginName`, `AlpnName`, and `IpcVersion` into `.specs/canonical-types.schema.json`.
4. Create `.specs/core/README.md`, `.specs/core/specs/00-overview.md` through `04-supervision-and-updates.md`, and `.specs/core/specs/canonical-types.schema.json` from the blocks above.
5. Flip this file's `**Status:**` to `Merged · **Merged:** YYYY-MM-DD`, move it to `.specs/changes/merged/`, update relative canonical links from `../` to `../../`, and move its `.specs/README.md` entry under `### Merged`.

---

## Assumptions and open questions

**Assumptions**

- Both Linux and macOS workstations and Linux Nodes support `AF_UNIX` `SOCK_STREAM` with same-UID peer credential checks and `0600` file permissions.
- Early-stage development imposes no obligation to preserve `kleya/remote/2`, legacy SSH/template commands, or single-binary backward compatibility once `kleyad` (`kleya/core/1`) ships.

**Decisions**

- *Separate zero-SDK `kleyad` binary.* **Keep Core networking, post-quantum identity, and ALPN routing in a dedicated `kleyad` binary with zero linked cloud SDKs.** Isolates `iroh` to one crate (`kleya-net`), eliminates duplicate NAT hole-punches across capabilities, and delegates first-boot cloud secret decryption to a one-shot `enroll-provider/v1` helper (`kleya-enroll-aws`).
- *Safe-Rust `AF_UNIX` capability bus (`v1`).* **Route capability control RPCs over `kleyad.sock` and 1:1 QUIC streams over `kleyad-streams.sock` using 32-byte claim tokens.** Delivers multi-GB/s local throughput under `unsafe_code = "forbid"`, gives instant kernel EOF cleanup on capability crash, and leaves optional `SCM_RIGHTS` / `memfd` negotiation open for a future `ipc_version` if ever benchmarked as needed.
- *Per-ALPN QUIC connections with encrypted `route_key` multiplexing.* **Give each `(peer, alpn)` its own QUIC connection on the single `iroh::Endpoint` and multiplex multi-instance capabilities (`kleya-spaced@<space>`) via an opaque 32-byte `route_key` inside the encrypted 1-RTT control stream.** Prevents bulk Spaces traffic from starving interactive Nodes PTYs while hiding instance identity from passive network observers.

**Open questions**

- (None at this stage.)
